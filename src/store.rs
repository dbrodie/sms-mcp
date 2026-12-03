//! A file-backed `SecureStore`: one `0600` file per key under a `0700` state directory.
//!
//! Ported from the upstream CLI's `engine/src/bin/phonelink/store.rs` (nnnlog/phone-link @ 0601e83,
//! MIT, Copyright (c) 2026 Chansol Park (nlog); see `NOTICE`). Changes: sub-directories are created
//! `0700` too, the temporary file name appends `.tmp` instead of replacing the key's extension
//! (keys such as `app/phone/<id>.<env>` contain dots), and `has` / `load_json` helpers.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use phonelink_engine::edge::{EdgeError, SecureStore};

const TMP_SUFFIX: &str = ".sms-mcp-tmp";

pub struct FileStore {
    root: PathBuf,
}

impl FileStore {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, EdgeError> {
        let root = root.into();
        fs::create_dir_all(&root).map_err(|e| store_err(&root, e))?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .map_err(|e| store_err(&root, e))?;
        Ok(Self { root })
    }

    /// Maps a `/`-separated key to a path under the root; keys that would escape it are refused.
    fn path(&self, key: &str) -> Result<PathBuf, EdgeError> {
        let rel = Path::new(key);
        if key.is_empty()
            || key.ends_with(TMP_SUFFIX)
            || rel.components().any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(EdgeError::Store {
                message: format!("invalid store key {key:?}"),
            });
        }
        Ok(self.root.join(rel))
    }

    /// Every key currently stored, sorted (dot-files such as the process lock are not keys).
    pub fn keys(&self) -> Vec<String> {
        fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for e in entries.flatten() {
                let p = e.path();
                if e.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                if p.is_dir() {
                    walk(&p, base, out);
                } else if let Ok(rel) = p.strip_prefix(base) {
                    let rel = rel.to_string_lossy();
                    if !rel.ends_with(TMP_SUFFIX) {
                        out.push(rel.into_owned());
                    }
                }
            }
        }

        let mut out = Vec::new();
        walk(&self.root, &self.root, &mut out);
        out.sort();
        out
    }

    pub fn has(&self, key: &str) -> bool {
        self.path(key).is_ok_and(|p| p.is_file())
    }

    /// A stored JSON value, or `None` when missing or not JSON.
    pub fn load_json(&self, key: &str) -> Option<serde_json::Value> {
        let bytes = self.load(key.to_string()).ok()??;
        serde_json::from_slice(&bytes).ok()
    }

    fn make_parents(&self, path: &Path) -> Result<(), EdgeError> {
        let Some(parent) = path.parent() else {
            return Ok(());
        };
        if parent.is_dir() {
            return Ok(());
        }
        fs::create_dir_all(parent).map_err(|e| store_err(parent, e))?;
        // Tighten every directory created between the root and the parent.
        let mut dir = parent;
        while dir != self.root {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| store_err(dir, e))?;
            match dir.parent() {
                Some(p) => dir = p,
                None => break,
            }
        }
        Ok(())
    }
}

fn store_err(path: &Path, e: std::io::Error) -> EdgeError {
    EdgeError::Store {
        message: format!("{}: {e}", path.display()),
    }
}

impl SecureStore for FileStore {
    fn load(&self, key: String) -> Result<Option<Vec<u8>>, EdgeError> {
        let path = self.path(&key)?;
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(store_err(&path, e)),
        }
    }

    fn store(&self, key: String, value: Vec<u8>) -> Result<(), EdgeError> {
        let path = self.path(&key)?;
        self.make_parents(&path)?;

        let mut tmp = path.clone().into_os_string();
        tmp.push(TMP_SUFFIX);
        let tmp = PathBuf::from(tmp);
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| store_err(&tmp, e))?;
        // An existing temp file keeps its mode on open: force 0600.
        f.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| store_err(&tmp, e))?;
        f.write_all(&value).map_err(|e| store_err(&tmp, e))?;
        f.sync_all().map_err(|e| store_err(&tmp, e))?;
        fs::rename(&tmp, &path).map_err(|e| store_err(&path, e))
    }

    fn delete(&self, key: String) -> Result<(), EdgeError> {
        let path = self.path(&key)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(store_err(&path, e)),
        }
    }

    fn keys_with_prefix(&self, prefix: String) -> Result<Vec<String>, EdgeError> {
        Ok(self
            .keys()
            .into_iter()
            .filter(|k| k.starts_with(&prefix))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn round_trip_with_private_modes() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("state");
        let s = FileStore::open(&root).unwrap();
        s.store("app/phone/abc.Prod".into(), b"x".to_vec()).unwrap();
        s.store("app/phone/abc.Beta".into(), b"y".to_vec()).unwrap();
        assert_eq!(s.load("app/phone/abc.Prod".into()).unwrap().unwrap(), b"x");
        assert_eq!(s.load("app/phone/abc.Beta".into()).unwrap().unwrap(), b"y");
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&root.join("app")), 0o700);
        assert_eq!(mode(&root.join("app/phone")), 0o700);
        assert_eq!(mode(&root.join("app/phone/abc.Prod")), 0o600);
        assert_eq!(
            s.keys_with_prefix("app/".into()).unwrap(),
            vec!["app/phone/abc.Beta", "app/phone/abc.Prod"]
        );
        s.delete("app/phone/abc.Prod".into()).unwrap();
        assert!(!s.has("app/phone/abc.Prod"));
        s.delete("missing".into()).unwrap();
    }

    #[test]
    fn refuses_escaping_keys() {
        let t = tempfile::tempdir().unwrap();
        let s = FileStore::open(t.path()).unwrap();
        for k in ["", "../x", "/etc/passwd", "a/../../b", "x.sms-mcp-tmp"] {
            assert!(s.store(k.into(), vec![]).is_err(), "{k}");
        }
    }

    #[test]
    fn dot_files_are_not_keys() {
        let t = tempfile::tempdir().unwrap();
        let s = FileStore::open(t.path()).unwrap();
        fs::write(t.path().join(".sms-mcp.lock"), b"").unwrap();
        s.store("k".into(), b"v".to_vec()).unwrap();
        assert_eq!(s.keys(), vec!["k"]);
    }
}
