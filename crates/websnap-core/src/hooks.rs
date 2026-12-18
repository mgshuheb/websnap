//! Commands a server runs around release activation.
//!
//! Hooks are configured by whoever runs the receiving side, in a file named
//! on its command line (`--hooks /etc/websnap/hooks.toml`). They are never
//! read from a snapshot, a store or a release root, so pushing a snapshot
//! cannot add or change a command: snapshots stay data.
//!
//! ```toml
//! # Checked before the switch: a failure leaves the current release active.
//! [[before_activate]]
//! command = ["/usr/sbin/nginx", "-t"]
//!
//! # Run after the switch, in order.
//! [[after_activate]]
//! command = ["/usr/bin/systemctl", "reload", "nginx"]
//! timeout = 30
//! on_failure = "rollback"
//! ```
//!
//! Each command is an argument vector executed directly, without a shell,
//! so nothing in it is expanded or interpreted. The variables
//! `WEBSNAP_EVENT`, `WEBSNAP_ROOT`, `WEBSNAP_SNAPSHOT`, `WEBSNAP_PREVIOUS`
//! and `WEBSNAP_RELEASE` describe the activation; `WEBSNAP_ROLLBACK_FROM`
//! is set when after-activation hooks run again for an automatic rollback.
//! Standard input is empty, the working directory (and `PWD`) is the
//! release root, and standard output and error both go to websnap's standard
//! error (for `serve`, the pushing client's terminal). Hooks run one at a
//! time while the root's activation lock is held.

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::{Error, ObjectId, Result};

/// Time a hook may run unless its `timeout` says otherwise.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest `timeout` a hook may set.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(3600);
/// Largest hooks file accepted.
const MAX_FILE: u64 = 64 * 1024;
/// Time between asking a timed-out hook to stop and killing it.
#[cfg(unix)]
const KILL_GRACE: Duration = Duration::from_secs(5);

/// What happens when an after-activation hook fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnFailure {
    /// The command fails; the new release stays active and later hooks do
    /// not run.
    #[default]
    Fail,
    /// The previous release is activated again, after-activation hooks run
    /// for it, and the command fails.
    Rollback,
    /// A warning is printed and the remaining hooks run.
    Ignore,
}

#[derive(Debug, Clone)]
pub struct Hook {
    pub command: Vec<String>,
    pub timeout: Duration,
    pub on_failure: OnFailure,
}

/// Hooks loaded from a hooks file.
#[derive(Debug, Clone, Default)]
pub struct Hooks {
    pub before_activate: Vec<Hook>,
    pub after_activate: Vec<Hook>,
    /// Paths linked into every release from `<root>/shared/`, so that what
    /// the application writes there outlives the release.
    pub shared: Vec<Shared>,
}

/// A path in each release that is a symbolic link to the same path under
/// `<root>/shared/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shared {
    /// Relative, `/`-separated, without `.` or `..` components.
    pub path: String,
    /// A directory, created under `shared/` when missing; otherwise a file,
    /// which must exist there before activation.
    pub dir: bool,
}

/// Shared paths a hooks file may name.
const MAX_SHARED: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileHooks {
    #[serde(default)]
    before_activate: Vec<FileHook>,
    #[serde(default)]
    after_activate: Vec<FileHook>,
    #[serde(default)]
    shared_dirs: Vec<String>,
    #[serde(default)]
    shared_files: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileHook {
    command: Vec<String>,
    timeout: Option<u64>,
    on_failure: Option<OnFailure>,
}

/// The activation a hook runs for.
pub(crate) struct Event<'a> {
    pub name: &'static str,
    pub root: &'a Path,
    pub snapshot: &'a ObjectId,
    pub previous: Option<&'a ObjectId>,
    pub release: &'a Path,
    pub rollback_from: Option<&'a ObjectId>,
}

impl Hooks {
    /// Reads a hooks file. On Unix the file must be a regular file owned by
    /// the user running websnap or by root, that neither its group nor other
    /// users can write.
    pub fn load(path: &Path) -> Result<Hooks> {
        use std::io::Read;
        let invalid = |reason: String| Error::InvalidArgument(format!("hooks file {}: {reason}", path.display()));
        // Check the file that is read, not whatever the path named earlier.
        let mut open = fs::OpenOptions::new();
        open.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // O_NONBLOCK keeps a FIFO in place of the file from blocking.
            open.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        }
        let file = open.open(path).map_err(Error::io("read hooks file", path))?;
        let meta = file.metadata().map_err(Error::io("read hooks file", path))?;
        if !meta.is_file() {
            return Err(invalid("not a regular file".into()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let me = rustix::process::geteuid().as_raw();
            if meta.uid() != me && meta.uid() != 0 {
                return Err(invalid(format!("owned by user {}, not by this user ({me}) or root", meta.uid())));
            }
            if meta.mode() & 0o022 != 0 {
                return Err(invalid("writable by its group or other users; run chmod go-w on it".into()));
            }
        }
        if meta.len() > MAX_FILE {
            return Err(invalid(format!("larger than {MAX_FILE} bytes")));
        }
        let mut text = String::new();
        file.take(MAX_FILE + 1).read_to_string(&mut text).map_err(Error::io("read hooks file", path))?;
        if text.len() as u64 > MAX_FILE {
            return Err(invalid(format!("larger than {MAX_FILE} bytes")));
        }
        Hooks::parse(&text).map_err(|e| invalid(e.to_string()))
    }

    /// Parses the contents of a hooks file.
    pub fn parse(text: &str) -> Result<Hooks> {
        let f: FileHooks = toml::from_str(text).map_err(|e| {
            let msg = e.message().trim_end();
            Error::InvalidArgument(match e.span() {
                Some(r) => format!("line {}: {msg}", text[..r.start.min(text.len())].matches('\n').count() + 1),
                None => msg.to_string(),
            })
        })?;
        let convert = |h: FileHook, event: &str, i: usize| -> Result<Hook> {
            let at = format!("{event} hook {}", i + 1);
            match h.command.first() {
                None => return Err(Error::InvalidArgument(format!("{at}: command is empty"))),
                Some(p) if p.is_empty() => {
                    return Err(Error::InvalidArgument(format!("{at}: the program name is empty")));
                }
                // A relative path would depend on the working directory.
                Some(p)
                    if !Path::new(p).is_absolute() && !p.starts_with('/') && (p.contains('/') || p.contains('\\')) =>
                {
                    return Err(Error::InvalidArgument(format!(
                        "{at}: {p:?} is a relative path; give an absolute path or a program name"
                    )));
                }
                Some(_) => {}
            }
            if h.command.iter().any(|a| a.contains('\0')) {
                return Err(Error::InvalidArgument(format!("{at}: an argument contains a NUL byte")));
            }
            let timeout = match h.timeout {
                None => DEFAULT_TIMEOUT,
                Some(s) if s == 0 || Duration::from_secs(s) > MAX_TIMEOUT => {
                    return Err(Error::InvalidArgument(format!(
                        "{at}: timeout must be between 1 and {} seconds",
                        MAX_TIMEOUT.as_secs()
                    )));
                }
                Some(s) => Duration::from_secs(s),
            };
            if event == "before_activate" && h.on_failure.is_some() {
                return Err(Error::InvalidArgument(format!(
                    "{at}: on_failure applies to after_activate hooks; a failed before_activate hook always stops \
                     the activation"
                )));
            }
            Ok(Hook { command: h.command, timeout, on_failure: h.on_failure.unwrap_or_default() })
        };
        let all = |v: Vec<FileHook>, event: &str| -> Result<Vec<Hook>> {
            v.into_iter().enumerate().map(|(i, h)| convert(h, event, i)).collect()
        };
        let shared = f
            .shared_dirs
            .into_iter()
            .map(|path| (path, true))
            .chain(f.shared_files.into_iter().map(|path| (path, false)))
            .map(|(path, dir)| shared_path(&path).map(|()| Shared { path, dir }))
            .collect::<Result<Vec<_>>>()?;
        if shared.len() > MAX_SHARED {
            return Err(Error::InvalidArgument(format!("at most {MAX_SHARED} shared paths")));
        }
        for (i, a) in shared.iter().enumerate() {
            let inside = |b: &Shared| b.path == a.path || b.path.starts_with(&format!("{}/", a.path));
            if let Some(b) = shared.iter().enumerate().find(|(j, b)| *j != i && inside(b)).map(|(_, b)| b) {
                return Err(Error::InvalidArgument(format!(
                    "shared path {:?} overlaps {:?}; name each path once and none inside another",
                    a.path, b.path
                )));
            }
        }
        Ok(Hooks {
            before_activate: all(f.before_activate, "before_activate")?,
            after_activate: all(f.after_activate, "after_activate")?,
            shared,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.before_activate.is_empty() && self.after_activate.is_empty() && self.shared.is_empty()
    }

    /// Runs the before-activation hooks; the first failure is returned.
    pub(crate) fn before(&self, ev: &Event) -> Result<()> {
        for h in &self.before_activate {
            h.run(ev)?;
        }
        Ok(())
    }

    /// Runs the after-activation hooks. Returns the first failure whose
    /// policy is not `ignore`, with that policy.
    pub(crate) fn after(&self, ev: &Event) -> Option<(Error, OnFailure)> {
        for h in &self.after_activate {
            if let Err(e) = h.run(ev) {
                if h.on_failure == OnFailure::Ignore {
                    eprintln!("websnap: warning: {e}; continuing (on_failure = \"ignore\")");
                    continue;
                }
                return Some((e, h.on_failure));
            }
        }
        None
    }
}

impl Hook {
    fn name(&self) -> String {
        self.command.join(" ")
    }

    fn run(&self, ev: &Event) -> Result<()> {
        let fail = |reason: String| Error::Hook(format!("{} hook `{}` {reason}", ev.name, self.name()));
        // Hooks run in the root, so a relative root would name the wrong place.
        let root = std::path::absolute(ev.root).map_err(Error::io("resolve", ev.root))?;
        let release = std::path::absolute(ev.release).map_err(Error::io("resolve", ev.release))?;
        let mut cmd = Command::new(&self.command[0]);
        cmd.args(&self.command[1..])
            .current_dir(&root)
            // Shells trust an inherited PWD that names the working directory,
            // so hooks see the root as given rather than with links resolved.
            .env("PWD", &root)
            .env("WEBSNAP_EVENT", ev.name)
            .env("WEBSNAP_ROOT", &root)
            .env("WEBSNAP_SNAPSHOT", ev.snapshot.to_string())
            .env("WEBSNAP_PREVIOUS", ev.previous.map(|p| p.to_string()).unwrap_or_default())
            .env("WEBSNAP_RELEASE", &release)
            .stdin(Stdio::null())
            .stdout(stderr_stdio()?)
            .stderr(Stdio::inherit());
        match ev.rollback_from {
            Some(id) => cmd.env("WEBSNAP_ROLLBACK_FROM", id.to_string()),
            None => cmd.env_remove("WEBSNAP_ROLLBACK_FROM"),
        };
        // Its own process group, so a timeout stops everything it started.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd.spawn().map_err(|e| fail(format!("could not start: {e}")))?;
        match wait(&mut child, self.timeout).map_err(|e| fail(format!("could not be waited for: {e}")))? {
            Some(status) if status.success() => Ok(()),
            Some(status) => Err(fail(format!("failed ({status})"))),
            None => Err(fail(format!("timed out after {} s and was stopped", self.timeout.as_secs()))),
        }
    }
}

/// Checks a shared path: relative, `/`-separated, plain components only.
fn shared_path(p: &str) -> Result<()> {
    let bad = |reason: &str| Err(Error::InvalidArgument(format!("shared path {p:?}: {reason}")));
    if p.is_empty() || p.len() > 1024 {
        return bad("must be between 1 and 1024 bytes");
    }
    if p.starts_with('/') || p.contains('\\') || p.contains('\0') || p.contains(':') {
        return bad("must be a relative path with / separators");
    }
    if p.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
        return bad("must not contain empty, . or .. components");
    }
    Ok(())
}

/// Waits for `child` up to `timeout`. On timeout the hook's process group is
/// asked to stop, then killed; returns `None`.
fn wait(child: &mut Child, timeout: Duration) -> std::io::Result<Option<std::process::ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(s) = child.try_wait()? {
            return Ok(Some(s));
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process_group};
        if let Some(pid) = Pid::from_raw(child.id() as i32) {
            let _ = kill_process_group(pid, Signal::TERM);
            let grace = Instant::now() + KILL_GRACE;
            while Instant::now() < grace {
                if child.try_wait()?.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
    let _ = child.kill();
    child.wait()?;
    Ok(None)
}

/// A handle to this process's standard error, for a hook's standard output:
/// a receiver's standard output may carry the transfer protocol.
fn stderr_stdio() -> Result<Stdio> {
    let dup = |e: std::io::Error| Error::Hook(format!("cannot pass standard error to a hook: {e}"));
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        Ok(Stdio::from(std::io::stderr().as_fd().try_clone_to_owned().map_err(dup)?))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        Ok(Stdio::from(std::io::stderr().as_handle().try_clone_to_owned().map_err(dup)?))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dup;
        Ok(Stdio::null())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_validates() {
        let h = Hooks::parse(
            r#"
            [[before_activate]]
            command = ["/usr/sbin/nginx", "-t"]
            [[after_activate]]
            command = ["systemctl", "reload", "nginx"]
            timeout = 5
            on_failure = "rollback"
            "#,
        )
        .unwrap();
        assert_eq!(h.before_activate[0].timeout, DEFAULT_TIMEOUT);
        assert_eq!(h.after_activate[0].on_failure, OnFailure::Rollback);
        assert_eq!(h.after_activate[0].timeout, Duration::from_secs(5));
        assert!(Hooks::parse("").unwrap().is_empty());
        let e = Hooks::parse("[[after_activate]]\ncommand = [\"x\"]\ntimeout = \"10s\"\n").unwrap_err();
        assert!(e.to_string().contains("line 3"), "{e}");

        for bad in [
            "[[after_activate]]\ncommand = []",
            "[[after_activate]]\ncommand = [\"bin/reload\"]",
            "[[after_activate]]\ncommand = [\"x\"]\ntimeout = 0",
            "[[after_activate]]\ncommand = [\"x\"]\ntimeout = 999999",
            "[[after_activate]]\ncommand = [\"x\"]\non_failure = \"retry\"",
            "[[after_activate]]\ncommand = [\"x\"]\nshell = true",
            "[[before_activate]]\ncommand = [\"x\"]\non_failure = \"ignore\"",
            "[[on_push]]\ncommand = [\"x\"]",
            "command = \"x\"",
            "shared_dirs = [\"\"]",
            "shared_dirs = [\"/var/log\"]",
            "shared_dirs = [\"../log\"]",
            "shared_dirs = [\"a//b\"]",
            "shared_dirs = [\"a/./b\"]",
            "shared_dirs = [\"C:x\"]",
            "shared_dirs = [\"log\"]\nshared_files = [\"log/x\"]",
            "shared_dirs = [\"log\", \"log\"]",
            "shared_files = \"config/master.key\"",
        ] {
            assert!(matches!(Hooks::parse(bad), Err(Error::InvalidArgument(_))), "{bad}");
        }
        let h =
            Hooks::parse("shared_dirs = [\"log\", \"public/system\"]\nshared_files = [\"config/master.key\"]").unwrap();
        assert!(!h.is_empty());
        assert_eq!(h.shared.len(), 3);
        assert!(h.shared[1].dir && !h.shared[2].dir && h.shared[2].path == "config/master.key");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_files_others_can_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("websnap-hooks-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("hooks.toml");
        fs::write(&p, "[[after_activate]]\ncommand = [\"true\"]\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o664)).unwrap();
        assert!(Hooks::load(&p).unwrap_err().to_string().contains("chmod go-w"));
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(Hooks::load(&p).unwrap().after_activate.len(), 1);
        // Owned by someone else: only root can arrange that here.
        if std::os::unix::fs::chown(&p, Some(54321), None).is_ok() {
            assert!(Hooks::load(&p).unwrap_err().to_string().contains("owned by user 54321"));
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn runs_without_a_shell_and_times_out() {
        let id = ObjectId::default();
        let root = std::env::temp_dir();
        let ev = Event {
            name: "after_activate",
            root: &root,
            snapshot: &id,
            previous: None,
            release: &root,
            rollback_from: None,
        };
        let hook = |cmd: &[&str], secs| Hook {
            command: cmd.iter().map(|s| s.to_string()).collect(),
            timeout: Duration::from_secs(secs),
            on_failure: OnFailure::Fail,
        };
        hook(&["sh", "-c", "test \"$WEBSNAP_SNAPSHOT\" = \"$1\"", "sh", &id.to_string()], 10).run(&ev).unwrap();
        // The argument reaches the program as one word, unexpanded.
        hook(&["test", "$(false); *", "=", "$(false); *"], 10).run(&ev).unwrap();
        let e = hook(&["false"], 10).run(&ev).unwrap_err();
        assert!(matches!(e, Error::Hook(_)) && e.to_string().contains("failed"), "{e}");
        let start = Instant::now();
        let e = hook(&["sh", "-c", "sleep 30 & sleep 30"], 1).run(&ev).unwrap_err();
        assert!(e.to_string().contains("timed out"), "{e}");
        assert!(start.elapsed() < Duration::from_secs(10));
        let e = hook(&["/nonexistent/websnap-hook"], 10).run(&ev).unwrap_err();
        assert!(e.to_string().contains("could not start"), "{e}");
    }
}
