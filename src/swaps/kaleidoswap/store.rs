//! Where swap records are kept.

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use std::fmt;

use super::errors::SwapError;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use super::errors::SwapErrorCode;
use super::record::SwapRecord;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use super::swap::is_plain_id;

/// Where the SDK keeps everything a swap needs to finish or unwind after a
/// restart. Every write lands before the irreversible step it precedes.
#[macros::async_trait]
pub trait SwapStore: Send + Sync {
    async fn get(&self, id: &str) -> Result<Option<SwapRecord>, SwapError>;
    /// Stores a new record exactly once. Returns `false` without changing the
    /// existing record when its id is already present. The check and write
    /// must be one atomic operation for every caller sharing the store.
    async fn create(&self, record: &SwapRecord) -> Result<bool, SwapError>;
    async fn put(&self, record: &SwapRecord) -> Result<(), SwapError>;
    async fn list(&self) -> Result<Vec<SwapRecord>, SwapError>;
    /// Hands out the next BIP85 child index, exactly once. An index reused is
    /// claim and refund material reused, so this has to be atomic for the store.
    async fn next_index(&self) -> Result<u64, SwapError>;
}

/// In-memory store — tests and throwaway scripts. Nothing survives the process.
#[derive(Default)]
pub struct MemoryStore {
    inner: std::sync::Mutex<(std::collections::BTreeMap<String, SwapRecord>, u64)>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[macros::async_trait]
impl SwapStore for MemoryStore {
    async fn get(&self, id: &str) -> Result<Option<SwapRecord>, SwapError> {
        Ok(self.inner.lock().unwrap().0.get(id).cloned())
    }
    async fn create(&self, record: &SwapRecord) -> Result<bool, SwapError> {
        use std::collections::btree_map::Entry;

        match self.inner.lock().unwrap().0.entry(record.id.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(record.clone());
                Ok(true)
            }
            Entry::Occupied(_) => Ok(false),
        }
    }
    async fn put(&self, record: &SwapRecord) -> Result<(), SwapError> {
        self.inner
            .lock()
            .unwrap()
            .0
            .insert(record.id.clone(), record.clone());
        Ok(())
    }
    async fn list(&self) -> Result<Vec<SwapRecord>, SwapError> {
        Ok(self.inner.lock().unwrap().0.values().cloned().collect())
    }
    async fn next_index(&self) -> Result<u64, SwapError> {
        let mut guard = self.inner.lock().unwrap();
        let index = guard.1;
        guard.1 += 1;
        Ok(index)
    }
}

/// A [`SwapStore`] over a directory: one JSON file per swap plus `index`
/// for the BIP85 counter, and a `taken-<n>` marker per index handed out.
/// A new record links a complete staged file only if its name is absent;
/// updates go through a rename so a crash mid-write leaves the previous file,
/// never a torn one. Files are owner-readable only because records carry
/// `swap_auth`. An index is handed out by creating its marker exclusively, so
/// instances and processes sharing the directory never get the same one.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub struct FileStore {
    dir: std::path::PathBuf,
    index_lock: std::sync::Mutex<()>,
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
static STORE_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
impl FileStore {
    pub fn new(dir: impl Into<std::path::PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            index_lock: std::sync::Mutex::new(()),
        }
    }

    fn store_err(e: impl fmt::Display) -> SwapError {
        SwapError::new(SwapErrorCode::StoreFailed, e.to_string())
    }

    fn file(&self, name: &str) -> Result<std::path::PathBuf, SwapError> {
        if !is_plain_id(name.trim_end_matches(".json")) {
            return Err(Self::store_err(format!(
                "refusing to use {name} as a file name"
            )));
        }
        Ok(self.dir.join(name))
    }

    pub(super) fn write(&self, name: &str, body: &str) -> Result<(), SwapError> {
        use std::io::Write;
        std::fs::create_dir_all(&self.dir).map_err(Self::store_err)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        }
        let target = self.file(name)?;
        // Unique per call and created exclusively, so two writes of one record
        // never share a temporary file.
        let seq = STORE_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = self
            .dir
            .join(format!("{name}.{}.{seq}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut f = options.open(&tmp).map_err(Self::store_err)?;
        f.write_all(body.as_bytes()).map_err(Self::store_err)?;
        f.sync_all().map_err(Self::store_err)?;
        std::fs::rename(&tmp, &target).map_err(Self::store_err)
    }

    /// Links a complete staged file into place only when `name` is absent.
    fn write_new(&self, name: &str, body: &str) -> Result<bool, SwapError> {
        use std::io::Write;

        std::fs::create_dir_all(&self.dir).map_err(Self::store_err)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        }
        let target = self.file(name)?;
        let seq = STORE_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = self
            .dir
            .join(format!("{name}.{}.{seq}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).map_err(Self::store_err)?;
        if let Err(error) = file
            .write_all(body.as_bytes())
            .and_then(|_| file.sync_all())
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(Self::store_err(error));
        }
        drop(file);

        let result = match std::fs::hard_link(&tmp, &target) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(Self::store_err(error)),
        };
        // The target, when created, is the same fully synced inode. Failure to
        // remove its staging name does not change the create result.
        let _ = std::fs::remove_file(&tmp);
        result
    }

    fn read(&self, name: &str) -> Result<Option<String>, SwapError> {
        match std::fs::read_to_string(self.file(name)?) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Self::store_err(e)),
        }
    }

    /// Creates `index` marker exclusively: `false` when it already exists.
    fn take(&self, index: u64) -> Result<bool, SwapError> {
        std::fs::create_dir_all(&self.dir).map_err(Self::store_err)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(self.file(&format!("taken-{index}"))?) {
            Ok(f) => {
                f.sync_all().map_err(Self::store_err)?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(Self::store_err(e)),
        }
    }
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[macros::async_trait]
impl SwapStore for FileStore {
    async fn get(&self, id: &str) -> Result<Option<SwapRecord>, SwapError> {
        match self.read(&format!("{id}.json"))? {
            Some(body) => serde_json::from_str(&body)
                .map(Some)
                .map_err(Self::store_err),
            None => Ok(None),
        }
    }
    async fn create(&self, record: &SwapRecord) -> Result<bool, SwapError> {
        let body = serde_json::to_string_pretty(record).map_err(Self::store_err)?;
        self.write_new(&format!("{}.json", record.id), &body)
    }
    async fn put(&self, record: &SwapRecord) -> Result<(), SwapError> {
        let body = serde_json::to_string_pretty(record).map_err(Self::store_err)?;
        self.write(&format!("{}.json", record.id), &body)
    }
    async fn list(&self) -> Result<Vec<SwapRecord>, SwapError> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(Self::store_err(e)),
        };
        let mut records = vec![];
        for entry in entries {
            let path = entry.map_err(Self::store_err)?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let body = std::fs::read_to_string(&path).map_err(Self::store_err)?;
            records.push(serde_json::from_str(&body).map_err(Self::store_err)?);
        }
        Ok(records)
    }
    async fn next_index(&self) -> Result<u64, SwapError> {
        let _guard = self.index_lock.lock().unwrap();
        let mut next: u64 = match self.read("index")? {
            Some(s) => s.trim().parse().map_err(Self::store_err)?,
            None => 0,
        };
        // An index is taken by creating its marker exclusively, which only
        // one caller can do, whichever instance or process it runs in. The
        // counter is only where the search starts.
        while !self.take(next)? {
            next = next
                .checked_add(1)
                .ok_or_else(|| Self::store_err("index space exhausted"))?;
        }
        self.write("index", &(next + 1).to_string())?;
        Ok(next)
    }
}
