use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

use ccusage_core::{
    Diagnostics,
    cli::{environment::Environment, home::home_dir},
};
use rustc_hash::FxHasher;
use sqlite::{Connection, OpenFlags, State};

const ENABLE_ENV: &str = "CCUSAGE_USAGE_CACHE";
const FLUSH_UNITS: usize = 64;
const FLUSH_BYTES: usize = 4 << 20;
const BUSY_TIMEOUT_MS: usize = 5000;
const ANCHOR_BYTES: u64 = 4096;
const SWEEP_UNITS: i64 = 256;
const SWEEP_HEAD_BYTES: i64 = 8192;

/// Persistent store of what a source parsed from each of its files.
///
/// Every failure reads as a miss: the source files stay authoritative and a report never depends on the cache.
pub struct UnitCache {
    path: PathBuf,
    connections: Mutex<Vec<Connection>>,
    pending: Mutex<Pending>,
    wrote: Mutex<bool>,
}

#[derive(Default)]
struct Pending {
    units: Vec<(i64, Vec<u8>)>,
    bytes: usize,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn cache_dir() -> Option<PathBuf> {
    Environment::current()
        .var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            home_dir()
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".cache"))
        })
        .map(|base| base.join("ccusage"))
}

fn connect(path: &Path) -> sqlite::Result<Connection> {
    let mut connection =
        Connection::open_with_flags(path, OpenFlags::new().with_create().with_read_write())?;
    connection.set_busy_timeout(BUSY_TIMEOUT_MS)?;
    // NOTE(2026-12-24): Losing recent units to a power cut only costs a re-read, so skip the fsync per commit.
    connection.execute("PRAGMA journal_mode = WAL; PRAGMA synchronous = OFF")?;
    Ok(connection)
}

// NOTE(2026-12-24): Another release may parse the same bytes differently, so a store only ever serves the release that wrote it.
fn create(path: &Path, version: &str) -> sqlite::Result<Connection> {
    let connection = connect(path)?;
    // NOTE(2026-12-24): Units can hold raw log lines, and SQLite gives its side files the mode of the database.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    connection.execute(
        "CREATE TABLE IF NOT EXISTS units (id INTEGER PRIMARY KEY, data BLOB NOT NULL);
         CREATE TABLE IF NOT EXISTS store (id INTEGER PRIMARY KEY, version TEXT NOT NULL, swept INTEGER NOT NULL)",
    )?;
    if stored_version(&connection)?.as_deref() != Some(version) {
        connection.execute("BEGIN IMMEDIATE; DELETE FROM units")?;
        let mut statement = connection
            .prepare("INSERT OR REPLACE INTO store (id, version, swept) VALUES (1, ?1, ?2)")?;
        statement.bind((1, version))?;
        statement.bind((2, i64::MIN))?;
        statement.next()?;
        drop(statement);
        connection.execute("COMMIT")?;
    }
    Ok(connection)
}

fn stored_version(connection: &Connection) -> sqlite::Result<Option<String>> {
    let mut statement = connection.prepare("SELECT version FROM store WHERE id = 1")?;
    match statement.next()? {
        State::Row => statement.read::<String, _>(0).map(Some),
        State::Done => Ok(None),
    }
}

/// Removes the units of deleted files among the next few units, continuing where the last sweep stopped.
fn sweep(connection: &Connection) -> sqlite::Result<()> {
    let mut statement = connection.prepare(
        "SELECT id, substr(data, 1, ?1) FROM units WHERE id > (SELECT swept FROM store WHERE id = 1) ORDER BY id LIMIT ?2",
    )?;
    statement.bind((1, SWEEP_HEAD_BYTES))?;
    statement.bind((2, SWEEP_UNITS))?;
    let mut last = i64::MIN;
    let mut seen = 0;
    let mut gone = Vec::new();
    while let State::Row = statement.next()? {
        last = statement.read::<i64, _>(0)?;
        seen += 1;
        let head = statement.read::<Vec<u8>, _>(1)?;
        let is_gone = unit_path(&head).is_some_and(|path| {
            fs::metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        });
        if is_gone {
            gone.push(last);
        }
    }
    drop(statement);
    let mut statement = connection.prepare("DELETE FROM units WHERE id = ?1")?;
    for id in gone {
        statement.reset()?;
        statement.bind((1, id))?;
        statement.next()?;
    }
    let mut statement = connection.prepare("UPDATE store SET swept = ?1 WHERE id = 1")?;
    statement.bind((1, if seen < SWEEP_UNITS { i64::MIN } else { last }))?;
    statement.next()?;
    Ok(())
}

fn unit_path(head: &[u8]) -> Option<PathBuf> {
    let mut decoder = Decoder(head);
    decoder.number()?;
    let path = decoder.bytes()?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(path)))
    }
    #[cfg(not(unix))]
    std::str::from_utf8(path).ok().map(PathBuf::from)
}

impl UnitCache {
    /// Opens the store of `source`, or returns `None` when caching is off or the store is unusable.
    pub fn open(source: &str) -> Option<Self> {
        if Environment::current().var(ENABLE_ENV).ok()? != "1" {
            return None;
        }
        let dir = cache_dir()?;
        fs::create_dir_all(&dir).ok()?;
        let path = dir.join(format!("{source}-usage.db"));
        crate::sqlite::initialize();
        let connection = create(&path, ccusage_core::app_version()).ok()?;
        Some(Self {
            path,
            connections: Mutex::new(vec![connection]),
            pending: Mutex::new(Pending::default()),
            wrote: Mutex::new(false),
        })
    }

    fn with_connection<T>(&self, run: impl FnOnce(&Connection) -> sqlite::Result<T>) -> Option<T> {
        let idle = lock(&self.connections).pop();
        let connection = match idle {
            Some(connection) => connection,
            None => connect(&self.path).ok()?,
        };
        let result = run(&connection).ok();
        lock(&self.connections).push(connection);
        result
    }

    fn get(&self, id: i64) -> Option<Vec<u8>> {
        self.with_connection(|connection| {
            let mut statement = connection.prepare("SELECT data FROM units WHERE id = ?1")?;
            statement.bind((1, id))?;
            match statement.next()? {
                State::Row => statement.read::<Vec<u8>, _>(0).map(Some),
                State::Done => Ok(None),
            }
        })
        .flatten()
    }

    /// Returns what `seal` stored for `path`.
    pub fn get_file(&self, path: &Path) -> Option<Vec<u8>> {
        self.get(unit_id(path))
    }

    pub fn put_file(&self, path: &Path, unit: Vec<u8>) {
        self.put(unit_id(path), unit);
    }

    fn put(&self, id: i64, data: Vec<u8>) {
        let mut pending = lock(&self.pending);
        pending.bytes += data.len();
        pending.units.push((id, data));
        if pending.units.len() >= FLUSH_UNITS || pending.bytes >= FLUSH_BYTES {
            let full = std::mem::take(&mut *pending);
            drop(pending);
            self.write(&full.units);
        }
    }

    fn write(&self, units: &[(i64, Vec<u8>)]) {
        if units.is_empty() {
            return;
        }
        *lock(&self.wrote) = true;
        let _ = self.with_connection(|connection| {
            connection.execute("BEGIN IMMEDIATE")?;
            let written = (|| {
                let mut statement = connection
                    .prepare("INSERT OR REPLACE INTO units (id, data) VALUES (?1, ?2)")?;
                for (id, data) in units {
                    statement.reset()?;
                    statement.bind((1, *id))?;
                    statement.bind((2, data.as_slice()))?;
                    statement.next()?;
                }
                Ok(())
            })();
            connection.execute(if written.is_ok() {
                "COMMIT"
            } else {
                "ROLLBACK"
            })?;
            written
        });
    }
}

impl Drop for UnitCache {
    fn drop(&mut self) {
        let pending = std::mem::take(&mut *lock(&self.pending));
        self.write(&pending.units);
        if *lock(&self.wrote) {
            let _ = self.with_connection(sweep);
        }
    }
}

/// How to read one file: where to report problems, and the cache to go through when it is on.
#[derive(Clone, Copy)]
pub struct Reading<'a> {
    pub diagnostics: &'a Diagnostics,
    pub cache: Option<&'a UnitCache>,
}

impl<'a> From<&'a Diagnostics> for Reading<'a> {
    fn from(diagnostics: &'a Diagnostics) -> Self {
        Self {
            diagnostics,
            cache: None,
        }
    }
}

impl Deref for Reading<'_> {
    type Target = Diagnostics;

    fn deref(&self) -> &Diagnostics {
        self.diagnostics
    }
}

fn hash(bytes: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut hasher = FxHasher::default();
    hasher.write(bytes);
    hasher.finish()
}

fn unit_id(path: &Path) -> i64 {
    hash(path.as_os_str().as_encoded_bytes()).cast_signed()
}

/// Identifies one version of a file without reading it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileVersion {
    device: u64,
    inode: u64,
    len: u64,
    modified: u64,
    changed: u64,
}

impl FileVersion {
    pub fn of(path: &Path) -> Option<Self> {
        fs::metadata(path)
            .ok()
            .map(|metadata| Self::from_metadata(&metadata))
    }

    #[cfg(unix)]
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        let nanos = |seconds: i64, nanos: i64| {
            seconds
                .wrapping_mul(1_000_000_000)
                .wrapping_add(nanos)
                .cast_unsigned()
        };
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            len: metadata.len(),
            modified: nanos(metadata.mtime(), metadata.mtime_nsec()),
            changed: nanos(metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    #[cfg(not(unix))]
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|age| u64::try_from(age.as_nanos()).ok())
            .unwrap_or_default();
        Self {
            device: 0,
            inode: 0,
            len: metadata.len(),
            modified,
            changed: 0,
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Hashes the bytes just before `end`, so a resumed read can tell an append from a rewrite.
fn anchor(path: &Path, end: u64) -> io::Result<u64> {
    let start = end.saturating_sub(ANCHOR_BYTES);
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(end - start).read_to_end(&mut bytes)?;
    Ok(hash(&bytes))
}

/// Wraps `body`, parsed from the first `end` bytes of `version` of the file, for `put_file`.
pub fn seal(
    format: u64,
    path: &Path,
    version: FileVersion,
    end: u64,
    body: &[u8],
) -> Option<Vec<u8>> {
    let anchor = anchor(path, end).ok()?;
    let mut unit = Vec::with_capacity(body.len() + 256);
    put_number(&mut unit, format);
    put_bytes(&mut unit, path.as_os_str().as_encoded_bytes());
    for value in [
        version.device,
        version.inode,
        version.len,
        version.modified,
        version.changed,
        end,
        anchor,
    ] {
        put_number(&mut unit, value);
    }
    unit.extend_from_slice(body);
    let checksum = hash(&unit);
    unit.extend_from_slice(&checksum.to_le_bytes());
    Some(unit)
}

/// A stored body that still describes the start of its file.
pub struct Unsealed<'a> {
    pub body: &'a [u8],
    /// Bytes of the file the body covers. The file has more when this is below its length.
    pub end: u64,
    /// Whether the file is the very version that was stored.
    pub unchanged: bool,
}

/// Opens a stored unit when `now` is the stored version of the file or an append to it.
pub fn unseal<'a>(
    unit: &'a [u8],
    format: u64,
    path: &Path,
    now: FileVersion,
) -> Option<Unsealed<'a>> {
    let (contents, checksum) = unit.split_last_chunk::<8>()?;
    if hash(contents) != u64::from_le_bytes(*checksum) {
        return None;
    }
    let mut decoder = Decoder(contents);
    if decoder.number()? != format || decoder.bytes()? != path.as_os_str().as_encoded_bytes() {
        return None;
    }
    let version = FileVersion {
        device: decoder.number()?,
        inode: decoder.number()?,
        len: decoder.number()?,
        modified: decoder.number()?,
        changed: decoder.number()?,
    };
    let end = decoder.number()?;
    let stored_anchor = decoder.number()?;
    let unchanged = version == now;
    let appended = || {
        version.device == now.device
            && version.inode == now.inode
            && end <= now.len
            && anchor(path, end).is_ok_and(|anchor| anchor == stored_anchor)
    };
    (unchanged || appended()).then_some(Unsealed {
        body: decoder.0,
        end,
        unchanged,
    })
}

pub fn put_number(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value.to_le_bytes()[0] | 0x80);
        value >>= 7;
    }
    out.push(value.to_le_bytes()[0]);
}

pub fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_number(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// Reads back what `put_number` and `put_bytes` wrote.
pub struct Decoder<'a>(pub &'a [u8]);

impl<'a> Decoder<'a> {
    pub fn number(&mut self) -> Option<u64> {
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = self.0.split_first()?;
            self.0 = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Some(value);
            }
        }
        None
    }

    pub fn word(&mut self) -> Option<[u8; 8]> {
        let (word, rest) = self.0.split_first_chunk::<8>()?;
        self.0 = rest;
        Some(*word)
    }

    pub fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = usize::try_from(self.number()?).ok()?;
        let (bytes, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(bytes)
    }

    pub fn str(&mut self) -> Option<&'a str> {
        std::str::from_utf8(self.bytes()?).ok()
    }
}

#[cfg(test)]
mod tests;
