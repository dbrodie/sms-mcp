//! The state and data directories: where they are, and their permissions (`0700` directories,
//! `0600` files), plus a process lock so two `sms-mcp` processes never drive one identity at once.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// The two directories every command uses.
#[derive(Debug, Clone)]
pub struct Dirs {
    /// Secrets and identity (the engine's `SecureStore`, one file per key).
    pub state: PathBuf,
    /// The engine's feature stores (SQLite: messages, contacts, ...).
    pub data: PathBuf,
}

impl Dirs {
    pub fn new(state: PathBuf, data: PathBuf) -> Self {
        Self { state, data }
    }

    /// Creates both directories (`0700`) when missing and tightens their mode.
    pub fn ensure(&self) -> Result<()> {
        ensure_private_dir(&self.state)?;
        ensure_private_dir(&self.data)?;
        Ok(())
    }
}

/// `$XDG_DATA_HOME/sms-mcp/<leaf>` or `~/.local/share/sms-mcp/<leaf>`; `./sms-mcp-<leaf>` if no home.
pub fn default_dir(leaf: &str) -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    match base {
        Some(b) => b.join("sms-mcp").join(leaf),
        None => PathBuf::from(format!("sms-mcp-{leaf}")),
    }
}

/// Creates `dir` (and parents) and sets it to `0700`.
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("setting mode 0700 on {}", dir.display()))?;
    Ok(())
}

/// An exclusive advisory lock on `<state>/.sms-mcp.lock`, held for the life of the value.
///
/// The engine's identity (keys, tokens, sync anchors) must have one writer: running `login` or
/// `pair` while `serve` uses the same state directory would race on it.
pub struct ProcessLock {
    _file: fs::File,
}

impl ProcessLock {
    pub fn acquire(state_dir: &Path, what: &str) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = state_dir.join(".sms-mcp.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        // SAFETY: flock on a valid, owned file descriptor.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            bail!(
                "another sms-mcp process is using the state directory {} ({what} needs it alone). \
                 Stop the running `sms-mcp serve` (or other command) first.",
                state_dir.display()
            );
        }
        Ok(Self { _file: file })
    }

    /// Whether another process holds the lock now (the probe releases it at once).
    pub fn acquire_probe(state_dir: &Path) -> bool {
        state_dir.is_dir() && Self::acquire(state_dir, "status").is_err()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirs_are_private() {
        let t = tempfile::tempdir().unwrap();
        let d = Dirs::new(t.path().join("s/state"), t.path().join("d"));
        d.ensure().unwrap();
        for p in [&d.state, &d.data] {
            let mode = fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", p.display());
        }
    }

    #[test]
    fn second_lock_is_refused_until_the_first_is_dropped() {
        let t = tempfile::tempdir().unwrap();
        let first = ProcessLock::acquire(t.path(), "test").unwrap();
        let err = ProcessLock::acquire(t.path(), "test")
            .err()
            .expect("second lock refused");
        assert!(err.to_string().contains("another sms-mcp process"));
        drop(first);
        ProcessLock::acquire(t.path(), "test").expect("free again");
    }
}
