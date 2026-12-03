use std::cell::RefCell;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::glib;
use serde::{Deserialize, Serialize};

use crate::persist::{read_limited_regular, write_atomic};

const MAX_LAUNCHER_BYTES: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 256;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TrustEntry {
    hash: String,
    dev: u64,
    ino: u64,
    trusted_at: i64,
}

#[derive(Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    entries: HashMap<String, TrustEntry>,
}

pub struct TrustStore {
    path: PathBuf,
    entries: RefCell<HashMap<String, TrustEntry>>,
}

impl TrustStore {
    pub fn new() -> Rc<Self> {
        Self::from_path(glib::user_data_dir().join("hypr-desk/trusted-launchers.json"))
    }

    fn from_path(path: PathBuf) -> Rc<Self> {
        let entries = match load_entries(&path) {
            Ok(entries) => entries,
            Err(err) => {
                eprintln!(
                    "hypr-desk: cannot read trust store {}: {err}",
                    path.display()
                );
                HashMap::new()
            }
        };
        Rc::new(Self {
            path,
            entries: RefCell::new(entries),
        })
    }

    /// Returns true only for the exact file identity and content that the user
    /// approved. A changed Exec line, replaced file, or renamed path is
    /// untrusted again.
    pub fn is_trusted(&self, path: &Path) -> Result<bool, String> {
        let (canonical, metadata, hash) = inspect(path)?;
        let key = canonical.to_string_lossy().into_owned();
        let entries = self.entries.borrow();
        let Some(entry) = entries.get(&key) else {
            return Ok(false);
        };
        Ok(entry.hash == hash && entry.dev == metadata.dev() && entry.ino == metadata.ino())
    }

    pub fn trust(&self, path: &Path) -> Result<(), String> {
        let (canonical, metadata, hash) = inspect(path)?;
        let key = canonical.to_string_lossy().into_owned();
        let entry = TrustEntry {
            hash,
            dev: metadata.dev(),
            ino: metadata.ino(),
            trusted_at: glib::DateTime::now_local()
                .map(|time| time.to_unix())
                .unwrap_or(0),
        };
        self.entries.borrow_mut().insert(key, entry);
        self.prune();
        self.save()
    }

    fn prune(&self) {
        let mut entries = self.entries.borrow_mut();
        if entries.len() <= MAX_ENTRIES {
            return;
        }
        let mut oldest: Vec<(String, i64)> = entries
            .iter()
            .map(|(path, entry)| (path.clone(), entry.trusted_at))
            .collect();
        oldest.sort_by_key(|(_, trusted_at)| *trusted_at);
        for (path, _) in oldest.into_iter().take(entries.len() - MAX_ENTRIES) {
            entries.remove(&path);
        }
    }

    fn save(&self) -> Result<(), String> {
        let file = TrustFile {
            version: 1,
            entries: self.entries.borrow().clone(),
        };
        let data = serde_json::to_vec_pretty(&file).map_err(|err| err.to_string())?;
        write_atomic(&self.path, &data, 0o600).map_err(|err| err.to_string())
    }
}

fn inspect(path: &Path) -> Result<(PathBuf, std::fs::Metadata, String), String> {
    let canonical =
        std::fs::canonicalize(path).map_err(|err| format!("cannot resolve launcher: {err}"))?;
    let metadata =
        std::fs::metadata(&canonical).map_err(|err| format!("cannot inspect launcher: {err}"))?;
    if !metadata.is_file() {
        return Err("launcher is not a regular file".to_string());
    }
    let data = read_limited_regular(&canonical, MAX_LAUNCHER_BYTES)
        .map_err(|err| format!("cannot read launcher: {err}"))?
        .ok_or_else(|| "launcher disappeared".to_string())?;
    let mut checksum = glib::Checksum::new(glib::ChecksumType::Sha256)
        .ok_or_else(|| "cannot create launcher checksum".to_string())?;
    checksum.update(&data);
    let hash = checksum
        .string()
        .ok_or_else(|| "cannot finish launcher checksum".to_string())?;
    Ok((canonical, metadata, hash))
}

fn load_entries(path: &Path) -> std::io::Result<HashMap<String, TrustEntry>> {
    let Some(data) = read_limited_regular(path, 4 * 1024 * 1024)? else {
        return Ok(HashMap::new());
    };
    let file: TrustFile = serde_json::from_slice(&data).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid trust store: {err}"),
        )
    })?;
    Ok(file.entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hypr-desk-trust-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn trust_is_bound_to_path_and_content() {
        let dir = temp_dir("content");
        let launcher = dir.join("test.desktop");
        let store = TrustStore::from_path(dir.join("trust.json"));
        std::fs::write(
            &launcher,
            b"[Desktop Entry]\nType=Application\nName=Test\nExec=true\n",
        )
        .unwrap();
        assert!(!store.is_trusted(&launcher).unwrap());
        store.trust(&launcher).unwrap();
        assert!(store.is_trusted(&launcher).unwrap());

        std::fs::write(
            &launcher,
            b"[Desktop Entry]\nType=Application\nName=Test\nExec=false\n",
        )
        .unwrap();
        assert!(!store.is_trusted(&launcher).unwrap());

        let renamed = dir.join("renamed.desktop");
        store.trust(&launcher).unwrap();
        std::fs::rename(&launcher, &renamed).unwrap();
        assert!(!store.is_trusted(&renamed).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trust_store_round_trips() {
        let dir = temp_dir("roundtrip");
        let launcher = dir.join("test.desktop");
        std::fs::write(&launcher, b"[Desktop Entry]\nExec=true\n").unwrap();
        let path = dir.join("trust.json");
        {
            let store = TrustStore::from_path(path.clone());
            store.trust(&launcher).unwrap();
        }
        let store = TrustStore::from_path(path);
        assert!(store.is_trusted(&launcher).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
