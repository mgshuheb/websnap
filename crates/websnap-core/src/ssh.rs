//! SSH transport: runs `websnap serve` on the remote host through the
//! system `ssh` client, inheriting its authentication, configuration and
//! host-key verification. No daemon is required on the remote side, only a
//! compatible `websnap` executable.

use std::io::{BufReader, BufWriter, Read};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

use crate::protocol::Conn;
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    /// Release root on the remote host.
    pub path: String,
}

impl SshTarget {
    /// Parses `ssh://[user@]host[:port]/path` or `[user@]host:path`. A path
    /// starting with `/~/` in URL form, or `~/` in short form, is relative to
    /// the remote home directory.
    pub fn parse(s: &str) -> Result<SshTarget> {
        let bad = |why: &str| Error::InvalidArgument(format!("invalid SSH destination {s:?}: {why}"));
        let (authority, path) = if let Some(rest) = s.strip_prefix("ssh://") {
            let slash = rest.find('/').ok_or_else(|| bad("missing path"))?;
            let path = &rest[slash..];
            let path = path.strip_prefix("/~/").map(|p| format!("~/{p}")).unwrap_or_else(|| path.to_string());
            (&rest[..slash], path)
        } else {
            let colon = s.find(':').ok_or_else(|| bad("expected [user@]host:path"))?;
            (&s[..colon], s[colon + 1..].to_string())
        };
        let (user, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u.to_string()), h),
            None => (None, authority),
        };
        let (host, port) = if s.starts_with("ssh://") {
            // [v6-address] or [v6-address]:port, otherwise host or host:port.
            let (h, p) = match hostport.strip_prefix('[') {
                Some(r) => {
                    let (h, after) = r.split_once(']').ok_or_else(|| bad("unterminated [ in host"))?;
                    match after {
                        "" => (h, None),
                        _ => (h, Some(after.strip_prefix(':').ok_or_else(|| bad("invalid port"))?)),
                    }
                }
                None => match hostport.split_once(':') {
                    Some((h, p)) => (h, Some(p)),
                    None => (hostport, None),
                },
            };
            let port = p.map(|p| p.parse::<u16>().map_err(|_| bad("invalid port"))).transpose()?;
            (h.to_string(), port)
        } else {
            (hostport.to_string(), None)
        };
        let ok_host = !host.is_empty()
            && !host.starts_with('-')
            && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'));
        if !ok_host {
            return Err(bad("host contains unsupported characters"));
        }
        if let Some(u) = &user
            && (u.is_empty()
                || u.starts_with('-')
                || !u.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')))
        {
            return Err(bad("user contains unsupported characters"));
        }
        validate_remote_word(&path).map_err(|_| bad("path may contain only letters, digits and . _ - / ~ + = , @"))?;
        if path.is_empty() {
            return Err(bad("missing path"));
        }
        Ok(SshTarget { user, host, port, path })
    }

    fn destination(&self) -> String {
        match &self.user {
            Some(u) => format!("{u}@{}", self.host),
            None => self.host.clone(),
        }
    }
}

/// Remote command words are restricted to a character set that needs no
/// shell quoting, which rules out command injection through paths.
fn validate_remote_word(s: &str) -> Result<()> {
    let ok = !s.starts_with('-')
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b'~' | b'+' | b'=' | b',' | b'@')
        });
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidArgument(format!("{s:?} contains characters not allowed in a remote command")))
    }
}

pub struct SshOptions {
    /// SSH client program and leading arguments (`WEBSNAP_SSH`, default `ssh`).
    pub ssh: Vec<String>,
    /// Remote executable (`WEBSNAP_REMOTE_COMMAND`, default `websnap`).
    pub remote_command: String,
    /// Extra arguments for `websnap serve` on the remote side.
    pub serve_args: Vec<String>,
}

impl Default for SshOptions {
    fn default() -> Self {
        let ssh = std::env::var("WEBSNAP_SSH")
            .ok()
            .map(|s| s.split_whitespace().map(String::from).collect::<Vec<_>>())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec!["ssh".to_string()]);
        SshOptions {
            ssh,
            remote_command: std::env::var("WEBSNAP_REMOTE_COMMAND").unwrap_or_else(|_| "websnap".into()),
            serve_args: Vec::new(),
        }
    }
}

pub struct SshSession {
    child: Child,
    stderr: Arc<Mutex<Vec<u8>>>,
}

pub type SshConn = Conn<BufReader<ChildStdout>, BufWriter<ChildStdin>>;

impl SshSession {
    pub fn connect(target: &SshTarget, opts: &SshOptions) -> Result<(SshSession, SshConn)> {
        validate_remote_word(&opts.remote_command)?;
        for a in &opts.serve_args {
            validate_remote_word(a)?;
        }
        let mut remote = vec![opts.remote_command.clone(), "serve".into(), "--root".into(), target.path.clone()];
        remote.extend(opts.serve_args.iter().cloned());
        let mut cmd = Command::new(&opts.ssh[0]);
        cmd.args(&opts.ssh[1..]).args(["-o", "BatchMode=yes", "-T", "-e", "none"]);
        if let Some(p) = target.port {
            cmd.args(["-p", &p.to_string()]);
        }
        cmd.arg(target.destination()).arg(remote.join(" "));
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| Error::Transport(format!("starting {}: {e}", opts.ssh[0])))?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let mut err_pipe = child.stderr.take().expect("piped");
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let sink = stderr.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = err_pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut s = sink.lock().unwrap();
                if s.len() < 16 * 1024 {
                    s.extend_from_slice(&buf[..n]);
                }
            }
        });
        let conn = Conn::new(BufReader::with_capacity(1 << 20, stdout), BufWriter::with_capacity(1 << 20, stdin));
        Ok((SshSession { child, stderr }, conn))
    }

    /// Waits for the SSH process and turns a failure into a descriptive
    /// error. Call after the protocol exchange, with its result.
    pub fn finish<T>(mut self, conn: SshConn, result: Result<T>) -> Result<T> {
        drop(conn);
        let status = self.child.wait().map_err(|e| Error::Transport(format!("waiting for ssh: {e}")))?;
        // Give the stderr reader a moment to drain after the process exits.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let stderr = String::from_utf8_lossy(&self.stderr.lock().unwrap()).trim().to_string();
        match result {
            Ok(v) => Ok(v),
            Err(e) if matches!(e, Error::Transport(_)) && !status.success() => Err(classify(status.code(), &stderr)),
            Err(e) => Err(e),
        }
    }
}

fn classify(code: Option<i32>, stderr: &str) -> Error {
    let detail = if stderr.is_empty() { String::new() } else { format!(": {}", last_lines(stderr)) };
    match code {
        Some(127) => Error::Unsupported(format!(
            "websnap is not installed or not on PATH on the remote host (set WEBSNAP_REMOTE_COMMAND){detail}"
        )),
        Some(255) if stderr.contains("Permission denied") || stderr.contains("Host key verification failed") => {
            Error::Authentication(format!("SSH refused the login or the host key{detail}"))
        }
        Some(255) => Error::Transport(format!("SSH connection failed{detail}")),
        c => Error::Transport(format!(
            "remote command exited with status {}{detail}",
            c.map_or("signal".into(), |c| c.to_string())
        )),
    }
}

fn last_lines(s: &str) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(3)..].join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorKind;

    #[test]
    fn classifies_ssh_failures() {
        let e = classify(Some(255), "deploy@shop: Permission denied (publickey).");
        assert_eq!(e.kind(), ErrorKind::Authentication);
        assert_eq!(
            e.to_string(),
            "authentication failed: SSH refused the login or the host key: deploy@shop: Permission denied (publickey)."
        );
        let e = classify(Some(255), "Host key verification failed.");
        assert_eq!(e.kind(), ErrorKind::Authentication);
        assert_eq!(classify(Some(255), "Connection refused").kind(), ErrorKind::Transport);
        assert_eq!(classify(Some(127), "").kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn parses_destinations() {
        let t = SshTarget::parse("ssh://deploy@example.com:2222/srv/app").unwrap();
        assert_eq!(
            (t.user.as_deref(), t.host.as_str(), t.port, t.path.as_str()),
            (Some("deploy"), "example.com", Some(2222), "/srv/app")
        );
        let t = SshTarget::parse("ssh://example.com/~/app").unwrap();
        assert_eq!(t.path, "~/app");
        let t = SshTarget::parse("host:releases/app").unwrap();
        assert_eq!((t.host.as_str(), t.path.as_str()), ("host", "releases/app"));
        for (s, host, port) in
            [("ssh://[::1]/srv/app", "::1", None), ("ssh://deploy@[fe80::1]:2200/srv/app", "fe80::1", Some(2200))]
        {
            let t = SshTarget::parse(s).unwrap();
            assert_eq!((t.host.as_str(), t.port, t.path.as_str()), (host, port, "/srv/app"), "{s}");
        }
        for s in ["ssh://[::1/srv", "ssh://[::1]x/srv", "ssh://host:x/srv"] {
            assert!(SshTarget::parse(s).is_err(), "{s}");
        }
    }

    #[test]
    fn rejects_injection() {
        for s in [
            "ssh://host/srv/app;rm -rf ~",
            "ssh://host/srv/$(id)",
            "ssh://-oProxyCommand=x/srv",
            "host:/a b",
            "host:`id`",
            "-x@host:/a",
            "host:-rf",
            "ssh://host",
        ] {
            assert!(SshTarget::parse(s).is_err(), "{s}");
        }
        assert!(validate_remote_word("websnap;id").is_err());
    }
}
