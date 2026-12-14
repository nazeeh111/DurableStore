//! A single-writer embedded byte store with synchronized append-only records.
//!
//! A successful mutation has been synchronized to the filesystem. Recovery may
//! also retain complete unacknowledged records. Batches are atomic log records.
#![forbid(unsafe_code)]
#[cfg(not(unix))]
compile_error!("DurableStore currently supports local Unix filesystems (Linux/macOS) only");
mod format;
pub use format::{MAX_BATCH_BYTES, MAX_BATCH_OPERATIONS, MAX_KEY, MAX_VALUE};
use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

pub type Result<T> = std::result::Result<T, Error>;

/// A byte operation in an ordered, atomic write batch.
#[derive(Debug, Clone, Copy)]
pub enum Operation<'a> {
    Put(&'a [u8], &'a [u8]),
    Delete(&'a [u8]),
}

impl<'a> Operation<'a> {
    fn parts(self) -> (&'a [u8], Option<&'a [u8]>) {
        match self {
            Self::Put(key, value) => (key, Some(value)),
            Self::Delete(key) => (key, None),
        }
    }
}

// Replay and acknowledged writes must apply the same ordered mutations.
fn apply(entries: &mut BTreeMap<Vec<u8>, Vec<u8>>, operations: &[Operation<'_>]) {
    for &operation in operations {
        match operation {
            Operation::Put(key, value) => {
                entries.insert(key.to_vec(), value.to_vec());
            }
            Operation::Delete(key) => {
                entries.remove(key);
            }
        }
    }
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Locked,
    InvalidInput(&'static str),
    Corruption { offset: u64, reason: &'static str },
    Poisoned,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Locked => write!(f, "store is locked by another handle"),
            Self::InvalidInput(e) => write!(f, "invalid input: {e}"),
            Self::Corruption { offset, reason } => {
                write!(f, "corruption at byte {offset}: {reason}")
            }
            Self::Poisoned => write!(
                f,
                "handle requires reopening after a failed persistence operation"
            ),
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if let Self::Io(e) = self {
            Some(e)
        } else {
            None
        }
    }
}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stats {
    pub live_keys: usize,
    pub live_bytes: u64,
    pub records: u64,
    pub log_bytes: u64,
    /// Bytes discarded on this handle's open, or found incomplete by inspect.
    pub tail_bytes: u64,
}

/// Owns the exclusive lock. Dropping closes the handle and releases the lock.
pub struct Store {
    dir: PathBuf,
    _lock: LockGuard,
    log: File,
    entries: BTreeMap<Vec<u8>, Vec<u8>>,
    records: u64,
    bytes: u64,
    recovered_tail: u64,
    poisoned: bool,
}

struct LockGuard(File);
impl Drop for LockGuard {
    fn drop(&mut self) {
        // A concurrent process spawn can briefly duplicate this open-file
        // description. Closing only our descriptor would leave its lock held
        // until that child execs. Release ownership explicitly before closing.
        let _ = self.0.unlock();
    }
}

fn lock(dir: &Path, create: bool) -> Result<LockGuard> {
    if !dir.is_dir() {
        return Err(Error::InvalidInput("store directory must already exist"));
    }
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .open(dir.join("LOCK"))?;
    match f.try_lock() {
        Ok(()) => Ok(LockGuard(f)),
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::Locked),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}
fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

// The default build has no environment-controlled failure behavior.
fn fault(point: &str) -> Result<()> {
    #[cfg(feature = "fault-injection")]
    if std::env::var("DURABLESTORE_FAIL_AT").as_deref() == Ok(point) {
        if std::env::var("DURABLESTORE_FAIL_MODE").as_deref() == Ok("error") {
            return Err(io::Error::other(format!("injected failure at {point}")).into());
        }
        std::process::exit(86); // No Drop handlers, deliberately like abrupt termination.
    }
    let _ = point;
    Ok(())
}
impl Store {
    /// Open or initialize a store in an existing directory, recovering only an incomplete tail.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        // Anchor future compactions even if the caller later changes process cwd.
        let dir = fs::canonicalize(dir.as_ref())?;
        let guard = lock(&dir, true)?;
        let log_path = dir.join("data.wal");
        if !log_path.exists() {
            let temp = dir.join("compact.tmp");
            let mut f = File::create(&temp)?;
            f.write_all(&format::file_header())?;
            fault("init_header")?;
            f.sync_all()?;
            fault("init_sync")?;
            fs::rename(&temp, &log_path)?;
            fault("init_rename")?;
            sync_dir(&dir)?;
            fault("init_dirsync")?;
        }
        let mut log = OpenOptions::new().read(true).write(true).open(log_path)?;
        let scan = format::scan(&mut log)?;
        if scan.tail_bytes > 0 {
            log.set_len(scan.valid_bytes)?;
            fault("recovery_truncate")?;
            log.sync_all()?;
            fault("recovery_sync")?;
        }
        // Also makes a preceding rename that survived a process crash durable before acknowledging new writes.
        sync_dir(&dir)?;
        log.seek(SeekFrom::End(0))?;
        Ok(Self {
            dir,
            _lock: guard,
            log,
            entries: scan.entries,
            records: scan.records,
            bytes: scan.valid_bytes,
            recovered_tail: scan.tail_bytes,
            poisoned: false,
        })
    }
    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.entries.get(key).map(Vec::as_slice)
    }
    pub fn entries(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.entries
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
    }
    /// Borrow live entries in byte order whose keys start with `prefix`.
    /// `after` is an exclusive key cursor; it need not exist in the store.
    /// An empty prefix matches every key. The range seeks directly to its start.
    /// Separate calls observe current state, not a snapshot across writes.
    pub fn scan_prefix<'a>(
        &'a self,
        prefix: &'a [u8],
        after: Option<&[u8]>,
    ) -> impl Iterator<Item = (&'a [u8], &'a [u8])> + 'a {
        use std::ops::Bound::{Excluded, Included, Unbounded};
        let start = match after {
            Some(cursor) if cursor >= prefix => Excluded(cursor),
            _ => Included(prefix),
        };
        self.entries
            .range::<[u8], _>((start, Unbounded))
            .take_while(move |(key, _)| key.starts_with(prefix))
            .map(|(key, value)| (key.as_slice(), value.as_slice()))
    }
    pub fn stats(&self) -> Stats {
        Stats {
            live_keys: self.entries.len(),
            live_bytes: self
                .entries
                .iter()
                .map(|(k, v)| (k.len() + v.len()) as u64)
                .sum(),
            records: self.records,
            log_bytes: self.bytes,
            tail_bytes: self.recovered_tail,
        }
    }
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.mutate(Operation::Put(key, value))
    }
    /// Appends a durable tombstone even when the key is absent.
    pub fn delete(&mut self, key: &[u8]) -> Result<()> {
        self.mutate(Operation::Delete(key))
    }
    /// Append and synchronize all operations as one log record before updating memory.
    /// Repeated keys take their last operation in slice order. An empty batch is a no-op.
    pub fn write_batch(&mut self, operations: &[Operation<'_>]) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        if operations.is_empty() {
            return Ok(());
        }
        let record = format::encode_batch(self.next_sequence()?, operations)?;
        self.append_record(&record, operations)
    }
    fn mutate(&mut self, operation: Operation<'_>) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let (key, value) = operation.parts();
        let record = format::encode(self.next_sequence()?, key, value)?;
        self.append_record(&record, &[operation])
    }
    fn next_sequence(&self) -> Result<u64> {
        self.records
            .checked_add(1)
            .ok_or(Error::InvalidInput("sequence exhausted; compact first"))
    }
    fn append_record(&mut self, record: &[u8], operations: &[Operation<'_>]) -> Result<()> {
        // From the first I/O until acknowledgement, any failure requires reopen.
        self.poisoned = true;
        self.log.write_all(&record[..format::RECORD_HEADER])?;
        fault("append_header")?;
        self.log.write_all(&record[format::RECORD_HEADER..])?;
        fault("append_payload")?;
        self.log.sync_all()?;
        fault("append_sync")?;
        apply(&mut self.entries, operations);
        self.records += 1;
        self.bytes += record.len() as u64;
        self.poisoned = false;
        Ok(())
    }
    /// Rewrite current live keys atomically, keeping the separate lock inode stable.
    pub fn compact(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        self.poisoned = true;
        let temp_path = self.dir.join("compact.tmp");
        let mut temp = File::create(&temp_path)?;
        temp.write_all(&format::file_header())?;
        fault("compact_header")?;
        let mut bytes = format::FILE_HEADER as u64;
        for (i, (k, v)) in self.entries.iter().enumerate() {
            let record = format::encode(i as u64 + 1, k, Some(v))?;
            temp.write_all(&record)?;
            bytes += record.len() as u64;
            fault("compact_record")?;
        }
        temp.sync_all()?;
        fault("compact_sync")?;
        fs::rename(&temp_path, self.dir.join("data.wal"))?;
        fault("compact_rename")?;
        sync_dir(&self.dir)?;
        fault("compact_dirsync")?;
        self.log = temp;
        self.records = self.entries.len() as u64;
        self.bytes = bytes;
        self.poisoned = false;
        Ok(())
    }
}
/// Inspect a pre-existing store without truncating a tail or creating files.
pub fn inspect(dir: impl AsRef<Path>) -> Result<Stats> {
    let dir = dir.as_ref();
    let _guard = lock(dir, false)?;
    let mut file = File::open(dir.join("data.wal"))?;
    let scan = format::scan(&mut file)?;
    Ok(Stats {
        live_keys: scan.entries.len(),
        live_bytes: scan
            .entries
            .iter()
            .map(|(k, v)| (k.len() + v.len()) as u64)
            .sum(),
        records: scan.records,
        log_bytes: scan.valid_bytes + scan.tail_bytes,
        tail_bytes: scan.tail_bytes,
    })
}

/// One key in the validated prefix of the current log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInspection {
    /// An empty value is present. A deletion or missing key returns `None`.
    pub value: Option<Vec<u8>>,
    /// Last put or deletion for this key, if any. Compaction resets the numbering.
    pub last_record: Option<u64>,
    /// Number of complete, validated records in this log.
    pub records: u64,
    /// Bytes of an incomplete final record left untouched on disk.
    pub tail_bytes: u64,
}

/// Check one key without opening the store for writes or repairing an incomplete tail.
///
/// Takes the exclusive store lock and validates the whole log, including records
/// after the last match. A corrupt record fails the lookup. Working memory scales
/// with a single record plus the last matching value, independent of live key count.
pub fn peek(dir: impl AsRef<Path>, key: &[u8]) -> Result<KeyInspection> {
    format::validate(key, &[])?;
    let dir = dir.as_ref();
    let _guard = lock(dir, false)?;
    let mut file = File::open(dir.join("data.wal"))?;
    let mut summary = format::ScanSummary::default();
    let mut value = None;
    let mut last_record = None;
    format::scan_records(&mut file, &mut summary, |seq, operations| {
        // The final mutation within a batch wins. Never materialize earlier values.
        for operation in operations.iter().rev() {
            let (k, v) = operation.parts();
            if k == key {
                value = v.map(<[u8]>::to_vec);
                last_record = Some(seq);
                break;
            }
        }
    })?;
    Ok(KeyInspection {
        value,
        last_record,
        records: summary.records,
        tail_bytes: summary.tail_bytes,
    })
}

/// Structural status of the log under the cooperative exclusive store lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthStatus {
    Good,
    Truncated,
    Corrupt,
    SequenceError,
}

/// Only the validated prefix is counted. This does not reconstruct live keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogHealth {
    pub status: HealthStatus,
    pub records: u64,
    pub valid_bytes: u64,
    pub log_bytes: u64,
    /// Bytes after the validated prefix; for corruption these have not been checked.
    pub remaining_bytes: u64,
    pub error_offset: Option<u64>,
    pub reason: Option<&'static str>,
}

/// Read-only structural verification; takes the same exclusive lock as recovery.
/// Working memory is bounded by the largest permitted record, not live data size.
pub fn log_health(dir: impl AsRef<Path>) -> Result<LogHealth> {
    let dir = dir.as_ref();
    let _guard = lock(dir, false)?;
    let mut file = File::open(dir.join("data.wal"))?;
    let mut summary = format::ScanSummary::default();
    let scan = format::scan_records(&mut file, &mut summary, |_, _| {});
    let (status, error_offset, reason) = match scan {
        Ok(()) if summary.tail_bytes > 0 => (
            HealthStatus::Truncated,
            Some(summary.valid_bytes),
            Some("incomplete terminal record"),
        ),
        Ok(()) => (HealthStatus::Good, None, None),
        Err(Error::Corruption { offset, reason }) => {
            let status = if reason == format::SEQUENCE_ERROR {
                HealthStatus::SequenceError
            } else {
                HealthStatus::Corrupt
            };
            (status, Some(offset), Some(reason))
        }
        Err(error) => return Err(error),
    };
    Ok(LogHealth {
        status,
        records: summary.records,
        valid_bytes: summary.valid_bytes,
        log_bytes: summary.log_bytes,
        remaining_bytes: summary.log_bytes - summary.valid_bytes,
        error_offset,
        reason,
    })
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeExamples;

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[test]
    fn owner_drop_releases_lock_even_with_duplicate_descriptor() {
        let dir =
            std::env::temp_dir().join(format!("durablestore-lock-drop-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        // Models the shared open-file description held briefly by fork before exec.
        let duplicate = store._lock.0.try_clone().unwrap();
        assert!(matches!(Store::open(&dir), Err(Error::Locked)));
        drop(store);
        let reopened = Store::open(&dir);
        drop(duplicate);
        assert!(
            reopened.is_ok(),
            "owner drop must explicitly release its lock"
        );
        drop(reopened);
        fs::remove_dir_all(dir).unwrap();
    }
}
