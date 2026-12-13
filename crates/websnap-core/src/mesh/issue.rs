//! Issuing group credentials, for deployments without a certificate
//! authority of their own. Larger deployments can issue the same files with
//! any X.509 tooling (step-ca, Vault, cfssl, OpenSSL): the mesh only needs a
//! CA certificate per group and, per node, a certificate with the node's
//! name as a DNS name, valid for both client and server authentication.
//!
//! Certificates and revocation lists are made with rcgen; nothing here is
//! custom cryptography.

use rcgen::{
    BasicConstraints, CertificateParams, CertificateRevocationListParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyIdMethod, KeyPair, KeyUsagePurpose, RevokedCertParams, SerialNumber,
};
use time::{Duration, OffsetDateTime};

use crate::{Error, Result};

fn err(e: impl std::fmt::Display) -> Error {
    Error::InvalidArgument(format!("credentials: {e}"))
}

/// A certificate and its private key, PEM encoded.
#[derive(Debug, Clone)]
pub struct Issued {
    pub cert_pem: String,
    pub key_pem: String,
    /// The certificate's serial number, hex: what a revocation names.
    pub serial: String,
}

fn random_serial() -> Result<SerialNumber> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(err)?;
    b[0] &= 0x7f; // positive
    Ok(SerialNumber::from_slice(&b))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Creates a certificate authority for `group`, valid for `days`.
pub fn new_ca(group: &str, days: u32) -> Result<Issued> {
    super::validate_group(group)?;
    let key = KeyPair::generate().map_err(err)?;
    let mut p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, format!("websnap mesh {group}"));
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.not_before = OffsetDateTime::now_utc() - Duration::minutes(5);
    p.not_after = OffsetDateTime::now_utc() + Duration::days(i64::from(days.max(1)));
    let serial = random_serial()?;
    p.serial_number = Some(serial.clone());
    let cert = p.self_signed(&key).map_err(err)?;
    Ok(Issued { cert_pem: cert.pem(), key_pem: key.serialize_pem(), serial: hex(serial.as_ref()) })
}

/// Issues a certificate for node `name`, valid for `valid`, signed by the
/// CA given as PEM. Short validity periods make credentials short-lived:
/// renew by issuing again and replacing the node's files.
pub fn issue_node(ca_cert_pem: &str, ca_key_pem: &str, name: &str, valid: std::time::Duration) -> Result<Issued> {
    let ca_key = KeyPair::from_pem(ca_key_pem).map_err(err)?;
    let issuer = Issuer::from_ca_cert_pem(ca_cert_pem, ca_key).map_err(err)?;
    let key = KeyPair::generate().map_err(err)?;
    let mut p = CertificateParams::new(vec![name.to_string()]).map_err(err)?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, name);
    p.distinguished_name = dn;
    p.is_ca = IsCa::ExplicitNoCa;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth];
    p.use_authority_key_identifier_extension = true;
    p.not_before = OffsetDateTime::now_utc() - Duration::minutes(5);
    p.not_after = OffsetDateTime::now_utc() + Duration::seconds(valid.as_secs().min(i64::MAX as u64) as i64);
    let serial = random_serial()?;
    p.serial_number = Some(serial.clone());
    let cert = p.signed_by(&key, &issuer).map_err(err)?;
    Ok(Issued { cert_pem: cert.pem(), key_pem: key.serialize_pem(), serial: hex(serial.as_ref()) })
}

/// A revocation list from the CA revoking `serials` (hex), valid for
/// `days`, numbered `number` (increase it with each new list).
pub fn revocation_list(
    ca_cert_pem: &str,
    ca_key_pem: &str,
    serials: &[String],
    number: u64,
    days: u32,
) -> Result<String> {
    let ca_key = KeyPair::from_pem(ca_key_pem).map_err(err)?;
    let issuer = Issuer::from_ca_cert_pem(ca_cert_pem, ca_key).map_err(err)?;
    let now = OffsetDateTime::now_utc();
    let revoked = serials
        .iter()
        .map(|s| {
            let bytes = (0..s.len())
                .step_by(2)
                .map(|i| s.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok()))
                .collect::<Option<Vec<u8>>>()
                .filter(|b| !b.is_empty() && s.len().is_multiple_of(2))
                .ok_or_else(|| err(format!("{s:?} is not a hex serial number")))?;
            Ok(RevokedCertParams {
                serial_number: SerialNumber::from_slice(&bytes),
                revocation_time: now - Duration::minutes(1),
                reason_code: None,
                invalidity_date: None,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let crl = CertificateRevocationListParams {
        this_update: now - Duration::minutes(5),
        next_update: now + Duration::days(i64::from(days.max(1))),
        crl_number: SerialNumber::from(number),
        issuing_distribution_point: None,
        revoked_certs: revoked,
        key_identifier_method: KeyIdMethod::Sha256,
    }
    .signed_by(&issuer)
    .map_err(err)?;
    crl.pem().map_err(err)
}

/// Writes a node's credentials directory (see [`super::tls`]): the CA
/// certificate, the node certificate and its key (readable by the owner
/// only on Unix).
pub fn write_node_dir(dir: &std::path::Path, ca_cert_pem: &str, node: &Issued) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(Error::io("create directory", dir))?;
    let write = |name: &str, data: &str, private: bool| -> Result<()> {
        let p = dir.join(name);
        let tmp = dir.join(format!(".{name}.tmp"));
        let _ = std::fs::remove_file(&tmp);
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut f = o.open(&tmp).map_err(Error::io("create", &tmp))?;
        std::io::Write::write_all(&mut f, data.as_bytes()).map_err(Error::io("write", &tmp))?;
        f.sync_all().map_err(Error::io("sync", &tmp))?;
        std::fs::rename(&tmp, &p).map_err(Error::io("rename", &p))
    };
    // The key first, then the certificate: a reload never pairs a new
    // certificate with the old key for long.
    write(super::tls::CA_FILE, ca_cert_pem, false)?;
    write(super::tls::KEY_FILE, &node.key_pem, true)?;
    write(super::tls::CERT_FILE, &node.cert_pem, false)
}
