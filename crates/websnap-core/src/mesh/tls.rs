//! Mutual TLS for mesh connections, with rustls.
//!
//! A distribution group is a certificate authority: every node of the group
//! holds a certificate issued by the group's CA, and a node accepts
//! connections only from certificates that chain to it. Separate groups
//! (fleets, projects, organizations) use separate CAs, so a credential for
//! one group is worthless in another. Expiry is the certificate's validity
//! period, so short-lived certificates give short-lived credentials;
//! revocation is a certificate revocation list. Servers are checked against
//! the node name the client expects (a DNS name in the certificate), so a
//! node cannot pose as another node of the same group.
//!
//! A credentials directory holds:
//!
//! ```text
//! ca.pem     the group CA certificate (the only trust anchor)
//! node.pem   this node's certificate, then any intermediates
//! node.key   this node's private key (PKCS#8, PKCS#1 or SEC1 PEM)
//! crl.pem    optional: revocation lists issued by the CA
//! ```
//!
//! The files are read again when they change, so certificates can be
//! renewed and revocations take effect without a restart: connections made
//! under the earlier files are not used for further requests, so a revoked
//! peer is refused when it next connects. A revocation list stops being
//! accepted when it expires, refusing every peer until a later one is
//! installed (`websnap mesh crl` writes one), and once a node has a
//! revocation list, removing the file does not remove the revocations: the
//! last list loaded stays in use until another replaces it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};

use crate::{Error, Result};

/// How often the files are checked for changes.
const RECHECK: Duration = Duration::from_secs(5);

pub(crate) fn provider() -> Arc<CryptoProvider> {
    // As for HTTPS (crate::http): ring builds everywhere without a C++
    // toolchain.
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The file names in a credentials directory.
pub const CA_FILE: &str = "ca.pem";
pub const CERT_FILE: &str = "node.pem";
pub const KEY_FILE: &str = "node.key";
pub const CRL_FILE: &str = "crl.pem";

struct Loaded {
    stamp: Vec<Option<(SystemTime, u64)>>,
    has_crl: bool,
    server: Arc<ServerConfig>,
    client: Arc<ClientConfig>,
}

/// A node's credentials, reloaded when the files change.
pub struct Credentials {
    dir: PathBuf,
    current: Mutex<(Arc<Loaded>, Instant)>,
    /// Why the files, changed since, were not taken into use.
    reload_error: Mutex<Option<String>>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials").field("dir", &self.dir).finish_non_exhaustive()
    }
}

fn bad(path: &Path, what: impl std::fmt::Display) -> Error {
    Error::InvalidArgument(format!("{}: {what}", path.display()))
}

fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(Error::io("read", path))
}

fn stamp(dir: &Path) -> Vec<Option<(SystemTime, u64)>> {
    [CA_FILE, CERT_FILE, KEY_FILE, CRL_FILE]
        .iter()
        .map(|f| std::fs::metadata(dir.join(f)).ok().and_then(|m| Some((m.modified().ok()?, m.len()))))
        .collect()
}

fn certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let pem = read(path)?;
    let certs = CertificateDer::pem_slice_iter(&pem)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| bad(path, format!("not a PEM certificate file ({e})")))?;
    if certs.is_empty() {
        return Err(bad(path, "no certificate"));
    }
    Ok(certs)
}

fn load(dir: &Path) -> Result<Loaded> {
    let stamp = stamp(dir);
    let ca_path = dir.join(CA_FILE);
    let mut roots = RootCertStore::empty();
    for c in certs(&ca_path)? {
        roots.add(c).map_err(|e| bad(&ca_path, format!("not a usable CA certificate ({e})")))?;
    }
    let roots = Arc::new(roots);
    let chain = certs(&dir.join(CERT_FILE))?;
    let key_path = dir.join(KEY_FILE);
    let key = PrivateKeyDer::from_pem_slice(&read(&key_path)?)
        .map_err(|e| bad(&key_path, format!("not a PEM private key ({e})")))?;
    let crl_path = dir.join(CRL_FILE);
    let crls = if crl_path.exists() {
        CertificateRevocationListDer::pem_slice_iter(&read(&crl_path)?)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| bad(&crl_path, format!("not a PEM revocation list ({e})")))?
    } else {
        Vec::new()
    };
    let provider = provider();

    let has_crl = !crls.is_empty();
    let client_verifier = WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone())
        .with_crls(crls.clone())
        .enforce_revocation_expiration()
        .build()
        .map_err(|e| bad(&ca_path, e))?;
    let server = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| Error::Transport(e.to_string()))?
        .with_client_cert_verifier(client_verifier)
        .with_single_cert(chain.clone(), key.clone_key())
        .map_err(|e| bad(&key_path, format!("does not match {CERT_FILE} ({e})")))?;

    let server_verifier = WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
        .with_crls(crls)
        .enforce_revocation_expiration()
        .build()
        .map_err(|e| bad(&ca_path, e))?;
    let client = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| Error::Transport(e.to_string()))?
        .with_webpki_verifier(server_verifier)
        .with_client_auth_cert(chain, key)
        .map_err(|e| bad(&key_path, format!("does not match {CERT_FILE} ({e})")))?;
    Ok(Loaded { stamp, has_crl, server: Arc::new(server), client: Arc::new(client) })
}

impl Credentials {
    /// Loads the credentials in `dir`.
    pub fn load(dir: impl Into<PathBuf>) -> Result<Credentials> {
        let dir = dir.into();
        let loaded = load(&dir)?;
        Ok(Credentials { dir, current: Mutex::new((Arc::new(loaded), Instant::now())), reload_error: Mutex::new(None) })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The current configuration. Files that changed are read again; if
    /// they no longer load (a renewal half written, say), or no longer hold
    /// the revocation list the previous files had, the previous
    /// configuration stays in use until they do.
    fn current(&self) -> Arc<Loaded> {
        let (cur, due) = {
            let mut c = self.current.lock().unwrap_or_else(|e| e.into_inner());
            let due = c.1.elapsed() >= RECHECK;
            if due {
                c.1 = Instant::now();
            }
            (c.0.clone(), due)
        };
        // Files are read without holding the lock, so other connections
        // keep using the current configuration meanwhile.
        if !due {
            return cur;
        }
        if stamp(&self.dir) == cur.stamp {
            *self.reload_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return cur;
        }
        let outcome = match load(&self.dir) {
            Ok(l) if l.has_crl || !cur.has_crl => Ok(l),
            Ok(_) => Err(format!("{CRL_FILE} is missing; keeping the previous revocation list")),
            Err(e) => Err(e.to_string()),
        };
        let mut err = self.reload_error.lock().unwrap_or_else(|e| e.into_inner());
        match outcome {
            Ok(l) => {
                *err = None;
                let l = Arc::new(l);
                self.current.lock().unwrap_or_else(|e| e.into_inner()).0 = l.clone();
                l
            }
            Err(e) => {
                *err = Some(e);
                cur
            }
        }
    }

    /// Why changed credential files are not in use, if they are not: the
    /// previous ones stay in use until the files load again.
    pub fn reload_error(&self) -> Option<String> {
        self.reload_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn server(&self) -> Arc<ServerConfig> {
        self.current().server.clone()
    }

    pub(crate) fn client(&self) -> Arc<ClientConfig> {
        self.current().client.clone()
    }
}
