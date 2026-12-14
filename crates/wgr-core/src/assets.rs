use crate::security::{rooted_file, safe_relative};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicI64, AtomicU64, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub const MAX_EXPANDED: u64 = 4 * 1024 * 1024 * 1024;
static CACHE_ACCESS_CLOCK: AtomicI64 = AtomicI64::new(0);

// Previous cache files recorded seconds since epoch; this monotonic
// microsecond-scale timestamp is compatible with the same SQLite INTEGER
// column, while ensuring two hot objects touched in one second have an
// unambiguous order. Legacy seconds naturally rank as older than new reads.
fn next_cache_access_stamp() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let mut previous = CACHE_ACCESS_CLOCK.load(Ordering::Relaxed);
    loop {
        let next = now.max(previous.saturating_add(1));
        match CACHE_ACCESS_CLOCK.compare_exchange_weak(
            previous,
            next,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(latest) => previous = latest,
        }
    }
}
pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
// Verify content without allocating and formatting a 64-character String
// for each hot streaming read. The full SHA-256 comparison is unchanged.
fn sha256_matches(bytes: &[u8], expected: &str) -> bool {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let expected = expected.as_bytes();
    if expected.len() != 64 {
        return false;
    }
    Sha256::digest(bytes)
        .iter()
        .zip(expected.as_chunks::<2>().0)
        .all(|(&byte, pair)| {
            pair[0] == HEX[(byte >> 4) as usize] && pair[1] == HEX[(byte & 15) as usize]
        })
}
fn file_hash(path: &Path) -> Result<String> {
    sha256_file(path, u64::MAX)
}

/// Calcula o SHA-256 em blocos e rejeita arquivos que cresçam além do limite durante a leitura.
pub fn sha256_file(path: &Path, limit: u64) -> Result<String> {
    let mut f = File::open(path)?.take(limit.saturating_add(1));
    let mut hash = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    ensure!(f.limit() != 0, "Arquivo excede o limite de {limit} bytes");
    Ok(format!("{:x}", hash.finalize()))
}

/// Persistent content-addressed cache. Neither user bundles nor saves live here.
pub struct DiskCache {
    root: PathBuf,
    db: Mutex<Connection>,
    // Optional WAL readers for the first lookup only. Revalidation and
    // eviction continue to share the writer mutex.
    readers: Vec<Mutex<Connection>>,
    limit: u64,
    pinned: Mutex<HashSet<String>>,
    // Defer repetitive cache-LRU writes into short SQLite transactions.
    // Reads still validate the current key and SHA-256 before returning.
    accessed: Mutex<HashMap<String, i64>>,
    read_lock_wait_ns: AtomicU64,
    read_verify_ns: AtomicU64,
    lru_batch_count: AtomicU64,
    lru_entries_written: AtomicU64,
}
#[derive(serde::Serialize)]
pub struct CacheStats {
    pub bytes: u64,
    pub objects: u64,
    pub limit: u64,
}
impl DiskCache {
    pub const MAX_BATCH_BLOCKS: usize = 64;

    /// Reconfigure an existing cache budget without reopening SQLite. The
    /// previous implementation recreated the connection after GPU boot and
    /// rescanned staging, while background archive prefetch had already
    /// started. Future writes enforce the new limit exactly as on open.
    pub fn set_limit(&mut self, limit: u64) {
        self.limit = limit;
    }

    pub fn open(root: PathBuf, limit: u64) -> Result<Self> {
        Self::open_with_readers(root, limit, 0)
    }

    pub fn open_with_readers(root: PathBuf, limit: u64, reader_count: usize) -> Result<Self> {
        fs::create_dir_all(root.join("objects"))?;
        fs::create_dir_all(root.join("staging"))?;
        for entry in fs::read_dir(root.join("staging"))? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_suffix(".partial"))
                    .is_some_and(|name| uuid::Uuid::parse_str(name).is_ok())
            {
                fs::remove_file(entry.path())?;
            }
        }
        let db = Connection::open(root.join("cache.sqlite"))?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        // Evictable downloads only: WAL/NORMAL avoids a disk flush on every LRU
        // touch. A power loss may discard recent cache entries, never saves.
        db.execute_batch("PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA journal_size_limit=8388608;
            CREATE TABLE IF NOT EXISTS objects(hash TEXT PRIMARY KEY,size INTEGER NOT NULL,last_access INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS refs(key TEXT PRIMARY KEY,hash TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS cache_refs_hash ON refs(hash);
            CREATE INDEX IF NOT EXISTS cache_lru_order ON objects(last_access,hash);
            DROP INDEX IF EXISTS cache_lru;
            -- This total is read for every downloaded 128-KiB asset block.
            -- Computing SUM(size) over thousands of files per INSERT made
            -- the entire 32-lane streaming queue serialize on disk writes.
            -- Seed older caches once and maintain the total transactionally.
            CREATE TABLE IF NOT EXISTS cache_totals(id INTEGER PRIMARY KEY CHECK(id=1),bytes INTEGER NOT NULL);
            INSERT OR IGNORE INTO cache_totals(id,bytes)
                SELECT 1,COALESCE(SUM(size),0) FROM objects;
            CREATE TRIGGER IF NOT EXISTS cache_objects_insert AFTER INSERT ON objects
                BEGIN UPDATE cache_totals SET bytes=bytes+NEW.size WHERE id=1; END;
            CREATE TRIGGER IF NOT EXISTS cache_objects_delete AFTER DELETE ON objects
                BEGIN UPDATE cache_totals SET bytes=bytes-OLD.size WHERE id=1; END;
            CREATE TRIGGER IF NOT EXISTS cache_objects_size AFTER UPDATE OF size ON objects
                BEGIN UPDATE cache_totals SET bytes=bytes+NEW.size-OLD.size WHERE id=1; END;")?;
        let mut readers = Vec::new();
        for _ in 0..reader_count.min(8) {
            let reader = Connection::open_with_flags(
                root.join("cache.sqlite"),
                OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            reader.busy_timeout(std::time::Duration::from_secs(5))?;
            // Bound additional SQLite page caches to 512 KiB per reader.
            reader.execute_batch("PRAGMA cache_size=-512; PRAGMA query_only=ON;")?;
            reader.set_prepared_statement_cache_capacity(8);
            readers.push(Mutex::new(reader));
        }
        Ok(Self {
            root,
            db: Mutex::new(db),
            readers,
            limit,
            pinned: Mutex::new(HashSet::new()),
            accessed: Mutex::new(HashMap::new()),
            read_lock_wait_ns: AtomicU64::new(0),
            read_verify_ns: AtomicU64::new(0),
            lru_batch_count: AtomicU64::new(0),
            lru_entries_written: AtomicU64::new(0),
        })
    }
    fn path(&self, hash: &str) -> Result<PathBuf> {
        ensure!(
            hash.len() == 64
                && hash
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "SHA-256 inválido no índice do cache"
        );
        Ok(self.root.join("objects").join(&hash[..2]).join(hash))
    }
    pub fn temporary(&self) -> PathBuf {
        self.root
            .join("staging")
            .join(format!("{}.partial", Uuid::new_v4()))
    }

    fn flush_accesses(&self, db: &mut Connection) -> Result<()> {
        // Readers can continue enqueueing timestamps while SQLite writes the
        // previous batch. The DB writer lock still serializes transactions.
        let accessed = std::mem::take(
            &mut *self
                .accessed
                .lock()
                .map_err(|_| anyhow::anyhow!("Fila LRU ocupada"))?,
        );
        if accessed.is_empty() {
            return Ok(());
        }
        let result = (|| -> Result<()> {
            let tx = db.transaction()?;
            {
                let mut update = tx.prepare_cached(
                    "UPDATE objects SET last_access=?1 WHERE hash=?2 AND last_access<?1",
                )?;
                for (hash, access) in &accessed {
                    update.execute(params![access, hash])?;
                }
            }
            tx.commit()?;
            Ok(())
        })();
        if let Err(error) = result {
            // Preserve pending touches on I/O/transaction failure without
            // overwriting a more recent timestamp enqueued during the flush.
            let mut pending = self
                .accessed
                .lock()
                .map_err(|_| anyhow::anyhow!("Fila LRU ocupada"))?;
            for (hash, stamp) in accessed {
                let value = pending.entry(hash).or_insert(stamp);
                *value = (*value).max(stamp);
            }
            return Err(error);
        }
        self.lru_batch_count.fetch_add(1, Ordering::Relaxed);
        self.lru_entries_written
            .fetch_add(accessed.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    fn queue_access(&self, hash: String) -> Result<usize> {
        let mut accessed = self
            .accessed
            .lock()
            .map_err(|_| anyhow::anyhow!("Fila LRU ocupada"))?;
        accessed.insert(hash, next_cache_access_stamp());
        Ok(accessed.len())
    }

    /// Diagnostic counters are cumulative, including parallel readers.
    /// Milliseconds here are *not* the same as wall-clock game loading time.
    pub fn read_timings(&self) -> (u64, u64, u64, u64) {
        (
            self.read_lock_wait_ns.load(Ordering::Relaxed) / 1_000_000,
            self.read_verify_ns.load(Ordering::Relaxed) / 1_000_000,
            self.lru_batch_count.load(Ordering::Relaxed),
            self.lru_entries_written.load(Ordering::Relaxed),
        )
    }
    pub fn get(&self, key: &str) -> Result<Option<PathBuf>> {
        self.lookup(key, true, |path, hash| {
            Ok(file_hash(path)
                .is_ok_and(|actual| actual == hash)
                .then(|| path.to_path_buf()))
        })
    }
    /// Bounded, verified bytes in one file pass; callers need no path pin.
    fn read_entry(&self, key: &str) -> Result<Option<(String, Option<u64>)>> {
        fn lookup(db: &Connection, key: &str) -> Result<Option<(String, Option<u64>)>> {
            Ok(db.prepare_cached("SELECT refs.hash, objects.size FROM refs LEFT JOIN objects ON objects.hash=refs.hash WHERE refs.key=?1")?
                .query_row([key], |r| {
                    let size: Option<i64> = r.get(1)?;
                    Ok((r.get(0)?, size.and_then(|n| u64::try_from(n).ok())))
                }).optional()?)
        }
        for reader in &self.readers {
            if let Ok(db) = reader.try_lock() {
                return lookup(&db, key);
            }
        }
        let waited = Instant::now();
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Cache ocupado"))?;
        self.read_lock_wait_ns
            .fetch_add(waited.elapsed().as_nanos() as u64, Ordering::Relaxed);
        lookup(&db, key)
    }

    pub fn read(&self, key: &str, limit: usize) -> Result<Option<Vec<u8>>> {
        // The original shared SQLite lock covered disk I/O and SHA-256 of
        // the entire 128-KiB object. During gameplay dozens of parallel
        // readers therefore queued on *one* file read/hash. Look up a stable
        // content-addressed hash first; verify bytes outside the DB lock;
        // then revalidate the key before touching the LRU timestamp.
        let entry = self.read_entry(key)?;
        let Some((hash, size_hint)) = entry else {
            return Ok(None);
        };
        let path = self.path(&hash)?;
        let started_verify = Instant::now();
        let bytes = (|| -> Result<Option<Vec<u8>>> {
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            // The bounded take below already rejects an oversized file.
            // Avoid a separate metadata syscall on every content-addressed
            // 128-KiB block; Windows may otherwise incur another filesystem
            // and antivirus roundtrip before it starts reading the bytes.
            // The SQLite size is only an allocation hint, never evidence of
            // integrity. Retain the read bound and hash validation below.
            let capacity = size_hint.unwrap_or(128 << 10).min(128 << 10) as usize;
            let mut bytes = Vec::with_capacity(limit.min(capacity));
            file.take(limit.saturating_add(1) as u64)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() <= limit,
                "Objeto de cache excede o limite de leitura"
            );
            Ok(sha256_matches(&bytes, &hash).then_some(bytes))
        })()?;
        self.read_verify_ns.fetch_add(
            started_verify.elapsed().as_nanos() as u64,
            Ordering::Relaxed,
        );
        // A verified, owned value can be linearized at a second WAL lookup.
        // The file need not stay pinned after that point. A concurrent
        // remap must still be observed, and corrupt files use the serialized
        // repair path below. Only a full LRU batch needs the writer lock.
        if !self.readers.is_empty() && bytes.is_some() {
            if self
                .read_entry(key)?
                .as_ref()
                .map(|(current, _)| current.as_str())
                != Some(hash.as_str())
            {
                return Ok(None);
            }
            let queued = self.queue_access(hash)?;
            if queued >= 512 {
                if let Ok(mut db) = self.db.try_lock() {
                    self.flush_accesses(&mut db)?;
                } else if queued >= 4096 {
                    let waited = Instant::now();
                    let mut db = self
                        .db
                        .lock()
                        .map_err(|_| anyhow::anyhow!("Cache ocupado"))?;
                    self.read_lock_wait_ns
                        .fetch_add(waited.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    self.flush_accesses(&mut db)?;
                }
            }
            return Ok(bytes);
        }
        let waited = Instant::now();
        let mut db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Cache ocupado"))?;
        self.read_lock_wait_ns
            .fetch_add(waited.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let current: Option<String> = db
            .prepare_cached("SELECT hash FROM refs WHERE key=?1")?
            .query_row([key], |r| r.get(0))
            .optional()?;
        if current.as_deref() != Some(hash.as_str()) {
            // A writer/evictor changed the mapping while the file was being
            // verified. Do not overwrite its new mapping or return old bytes.
            return Ok(None);
        }
        if let Some(bytes) = bytes {
            let should_flush = self.queue_access(hash)? >= 512;
            if should_flush {
                self.flush_accesses(&mut db)?;
            }
            return Ok(Some(bytes));
        }
        // A parallel writer may have replaced the damaged/missing file just
        // before we acquired the lock; never delete its repaired contents.
        if path.is_file() && file_hash(&path).is_ok_and(|valid| valid == hash) {
            return Ok(None);
        }
        db.execute("DELETE FROM refs WHERE hash=?1", [&hash])?;
        db.execute("DELETE FROM objects WHERE hash=?1", [&hash])?;
        if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(None)
    }
    fn lookup<T>(
        &self,
        key: &str,
        pin: bool,
        load: impl FnOnce(&Path, &str) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Cache ocupado"))?;
        let hash: Option<String> = db
            .query_row("SELECT hash FROM refs WHERE key=?1", [key], |r| r.get(0))
            .optional()?;
        if let Some(hash) = hash {
            let path = self.path(&hash)?;
            if let Some(value) = load(&path, &hash)? {
                db.execute(
                    "UPDATE objects SET last_access=?1 WHERE hash=?2 AND last_access<>?1",
                    params![next_cache_access_stamp(), hash],
                )?;
                if pin {
                    self.pinned
                        .lock()
                        .map_err(|_| anyhow::anyhow!("Cache ocupado"))?
                        .insert(hash);
                }
                return Ok(Some(value));
            }
            db.execute("DELETE FROM refs WHERE hash=?1", [&hash])?;
            db.execute("DELETE FROM objects WHERE hash=?1", [&hash])?;
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
        Ok(None)
    }
    pub fn put(&self, key: &str, bytes: &[u8]) -> Result<PathBuf> {
        let temporary = self.temporary();
        fs::write(&temporary, bytes)?;
        match self.promote(key, &temporary) {
            Ok(path) => Ok(path),
            Err(error) => {
                let _ = fs::remove_file(temporary);
                Err(error)
            }
        }
    }

    // Stream the oldest candidates in bounded pages. Materializing the full
    // index while holding the writer mutex stalls all concurrent asset reads.
    fn evict_to_fit(
        &self,
        db: &Connection,
        mut used: u64,
        needed: u64,
        protected: impl Fn(&str) -> bool,
    ) -> Result<bool> {
        let mut cursor: Option<(i64, String)> = None;
        while used.saturating_add(needed) > self.limit {
            let page: Vec<(String, u64, i64)> = if let Some((stamp, hash)) = &cursor {
                db.prepare_cached("SELECT hash,size,last_access FROM objects WHERE (last_access,hash) > (?1,?2) ORDER BY last_access,hash LIMIT 128")?
                    .query_map(params![stamp, hash], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<rusqlite::Result<_>>()?
            } else {
                db.prepare_cached(
                    "SELECT hash,size,last_access FROM objects ORDER BY last_access,hash LIMIT 128",
                )?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?
            };
            let Some((last_hash, _, last_stamp)) = page.last() else {
                return Ok(false);
            };
            cursor = Some((*last_stamp, last_hash.clone()));
            for (hash, size, _) in page {
                if protected(&hash) {
                    continue;
                }
                let path = self.path(&hash)?;
                if path.exists() {
                    fs::remove_file(path)?;
                }
                db.execute("DELETE FROM refs WHERE hash=?1", [&hash])?;
                db.execute("DELETE FROM objects WHERE hash=?1", [&hash])?;
                used = used.saturating_sub(size);
                if used.saturating_add(needed) <= self.limit {
                    return Ok(true);
                }
            }
        }
        Ok(true)
    }

    /// Stores a *bounded* HTTP range (up to 8 blocks of 128 KiB) as one
    /// SQLite transaction, instead of serializing one transaction per block.
    /// Each object remains content-addressed and SHA-256 verified on reads.
    /// Existing single-object writers and the cache's pin/eviction policy
    /// continue to operate on the same schema.
    pub fn put_batch(&self, entries: &[(String, &[u8])]) -> Result<()> {
        self.put_batch_inner(entries, true)
    }

    /// The streaming caller already owns its bytes. It does not need file
    /// pins and must not clear pins acquired by other users of this cache.
    pub fn put_batch_unpinned(&self, entries: &[(String, &[u8])]) -> Result<()> {
        self.put_batch_inner(entries, false)
    }

    fn put_batch_inner(&self, entries: &[(String, &[u8])], pin: bool) -> Result<()> {
        ensure!(
            entries.len() <= Self::MAX_BATCH_BLOCKS,
            "Lote de cache excessivo"
        );
        if entries.is_empty() {
            return Ok(());
        }
        ensure!(
            entries.iter().all(|(_, bytes)| bytes.len() <= 128 << 10),
            "Bloco de cache maior que 128 KiB"
        );
        self.store_objects(entries, pin)
    }

    /// Grava um objeto já disponível em memória sem fixar o arquivo nem alterar outros pins.
    pub fn put_unpinned(&self, key: &str, bytes: &[u8]) -> Result<()> {
        self.store_objects(&[(key.to_owned(), bytes)], false)
    }

    fn store_objects(&self, entries: &[(String, &[u8])], pin: bool) -> Result<()> {
        struct Prepared<'a> {
            key: &'a str,
            hash: String,
            size: u64,
            temporary: PathBuf,
        }
        let mut items = Vec::with_capacity(entries.len());
        let result: Result<()> = (|| {
            for (key, bytes) in entries {
                let size = bytes.len() as u64;
                ensure!(size <= self.limit, "Bloco excede o limite do cache");
                let temporary = self.temporary();
                fs::write(&temporary, bytes)?;
                items.push(Prepared {
                    key,
                    hash: sha256(bytes),
                    size,
                    temporary,
                });
            }
            let mut db = self
                .db
                .lock()
                .map_err(|_| anyhow::anyhow!("Cache ocupado"))?;
            let mut pinned = self
                .pinned
                .lock()
                .map_err(|_| anyhow::anyhow!("Cache ocupado"))?;
            let used: u64 =
                db.query_row("SELECT bytes FROM cache_totals WHERE id=1", [], |row| {
                    row.get(0)
                })?;
            let mut requested = HashSet::with_capacity(items.len());
            let mut needed = 0u64;
            for item in &items {
                if !requested.insert(item.hash.as_str()) {
                    continue;
                }
                let present: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM objects WHERE hash=?1)",
                    [&item.hash],
                    |row| row.get(0),
                )?;
                if !present {
                    needed = needed.saturating_add(item.size);
                }
            }
            ensure!(needed <= self.limit, "Lote excede orçamento do cache");
            // Only eviction needs the complete LRU ordering. A write with
            // room available need not flush hundreds of unrelated touches.
            if used.saturating_add(needed) > self.limit {
                self.flush_accesses(&mut db)?;
            }
            ensure!(
                self.evict_to_fit(&db, used, needed, |hash| pinned.contains(hash)
                    || requested.contains(hash))?,
                "Cache em uso pela sessão; não há espaço para este lote"
            );
            let tx = db.transaction()?;
            for item in &items {
                let destination = self.path(&item.hash)?;
                fs::create_dir_all(destination.parent().context("Cache sem diretório")?)?;
                if destination.exists() && file_hash(&destination)? != item.hash {
                    fs::remove_file(&destination)?;
                }
                if !destination.exists() {
                    fs::rename(&item.temporary, &destination)?;
                }
                tx.execute(
                    "INSERT INTO objects(hash,size,last_access) VALUES(?1,?2,?3) ON CONFLICT(hash) DO UPDATE SET last_access=excluded.last_access",
                    params![item.hash,item.size,next_cache_access_stamp()],
                )?;
                tx.execute(
                    "INSERT INTO refs(key,hash) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET hash=excluded.hash",
                    params![item.key,item.hash],
                )?;
            }
            tx.commit()?;
            if pin {
                pinned.extend(requested.into_iter().map(str::to_owned));
            }
            Ok(())
        })();
        // On success, all staging files were moved or replaced by an existing
        // content-addressed object. On failure remove only our own staging.
        for item in &items {
            let _ = fs::remove_file(&item.temporary);
        }
        result
    }
    pub fn promote(&self, key: &str, temporary: &Path) -> Result<PathBuf> {
        ensure!(
            temporary.parent() == Some(self.root.join("staging").as_path()),
            "Staging de cache inválido"
        );
        let size = fs::metadata(temporary)?.len();
        ensure!(
            size <= self.limit,
            "Objeto maior que o limite do cache; aumente o limite nas configurações"
        );
        let hash = file_hash(temporary)?;
        let destination = self.path(&hash)?;
        let mut db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Cache ocupado"))?;
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM objects WHERE hash=?1)",
            [&hash],
            |r| r.get(0),
        )?;
        let pinned = self
            .pinned
            .lock()
            .map_err(|_| anyhow::anyhow!("Cache ocupado"))?;
        let used: u64 = db.query_row("SELECT bytes FROM cache_totals WHERE id=1", [], |r| {
            r.get(0)
        })?;
        if !exists && used.saturating_add(size) > self.limit {
            self.flush_accesses(&mut db)?;
            ensure!(
                self.evict_to_fit(&db, used, size, |hash| pinned.contains(hash))?,
                "Cache em uso pela sessão; não há espaço para este objeto"
            );
        }
        drop(pinned);
        fs::create_dir_all(destination.parent().context("Cache sem diretório")?)?;
        if destination.exists() && file_hash(&destination)? != hash {
            fs::remove_file(&destination)?;
        }
        if !destination.exists() {
            fs::rename(temporary, &destination)?;
        } else {
            fs::remove_file(temporary)?;
        }
        let tx = db.transaction()?;
        tx.execute("INSERT INTO objects(hash,size,last_access) VALUES(?1,?2,?3) ON CONFLICT(hash) DO UPDATE SET last_access=excluded.last_access",params![hash,size,next_cache_access_stamp()])?;
        tx.execute("INSERT INTO refs(key,hash) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET hash=excluded.hash",params![key,hash])?;
        tx.commit()?;
        self.pinned
            .lock()
            .map_err(|_| anyhow::anyhow!("Cache ocupado"))?
            .insert(hash);
        Ok(destination)
    }
    pub fn unpin_all(&self) {
        if let Ok(mut pinned) = self.pinned.lock() {
            pinned.clear();
        }
    }
    pub fn stats(&self) -> Result<CacheStats> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Cache ocupado"))?;
        let (bytes, objects) = db.query_row(
            "SELECT (SELECT bytes FROM cache_totals WHERE id=1), count(*) FROM objects",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(CacheStats {
            bytes,
            objects,
            limit: self.limit,
        })
    }
    pub fn clear(&self) -> Result<u64> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Cache ocupado"))?;
        let pinned = self
            .pinned
            .lock()
            .map_err(|_| anyhow::anyhow!("Cache ocupado"))?;
        ensure!(
            pinned.is_empty(),
            "Encerre a sessão antes de limpar o cache"
        );
        let hashes: Vec<String> = db
            .prepare("SELECT hash FROM objects")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut n = 0;
        for hash in hashes {
            let p = self.path(&hash)?;
            if p.is_file() {
                n += fs::metadata(&p)?.len();
                fs::remove_file(p)?;
            }
        }
        db.execute_batch("DELETE FROM refs;DELETE FROM objects;")?;
        self.accessed
            .lock()
            .map_err(|_| anyhow::anyhow!("Fila LRU ocupada"))?
            .clear();
        Ok(n)
    }
}

impl Drop for DiskCache {
    fn drop(&mut self) {
        // Preserve the last partial touch batch across normal clean exits.
        // The cache is disposable; failure to update recency must not panic.
        if let Ok(mut db) = self.db.lock() {
            let _ = self.flush_accesses(&mut db);
        }
    }
}

#[derive(Default, Deserialize)]
pub struct BundleManifest {
    pub title: Option<String>,
    pub description: Option<String>,
    pub entry_url: Option<String>,
    pub requirements: Option<crate::domain::Requirements>,
    pub version: Option<String>,
}
pub struct BundleInfo {
    pub root: PathBuf,
    pub entry: String,
    pub title: String,
    pub description: String,
    pub requirements: crate::domain::Requirements,
    pub version: Option<String>,
    pub size: u64,
}
pub fn inspect_bundle(root: &Path) -> Result<BundleInfo> {
    let root = root.canonicalize().context("Pasta de jogo ausente")?;
    ensure!(root.is_dir(), "Selecione uma pasta de jogo");
    let manifest_path = root.join("wgr.game.json");
    let manifest = if manifest_path.exists() {
        let path = rooted_file(&root, "wgr.game.json")?;
        ensure!(
            fs::metadata(&path)?.len() <= 65536,
            "Manifesto local maior que 64 KiB"
        );
        serde_json::from_slice::<BundleManifest>(&fs::read(path)?)?
    } else {
        BundleManifest::default()
    };
    let entry = manifest.entry_url.unwrap_or_else(|| "index.html".into());
    rooted_file(&root, &entry)?;
    ensure!(
        entry.ends_with(".html") || entry.ends_with(".htm"),
        "Entrada do pacote deve ser HTML"
    );
    let title = manifest.title.unwrap_or_else(|| {
        root.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });
    ensure!(
        !title.trim().is_empty() && title.len() <= 256,
        "Título do manifesto inválido"
    );
    let size = bundle_size(&root, &root, 0)?;
    Ok(BundleInfo {
        root,
        entry,
        title,
        description: manifest.description.unwrap_or_default(),
        requirements: manifest.requirements.unwrap_or_default(),
        version: manifest.version,
        size,
    })
}
fn bundle_size(root: &Path, folder: &Path, depth: usize) -> Result<u64> {
    ensure!(depth < 64, "Pacote com diretórios profundos demais");
    let mut total = 0u64;
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let metadata = entry.file_type()?;
        ensure!(
            !metadata.is_symlink(),
            "Links simbólicos não são aceitos no pacote"
        );
        let path = entry.path();
        ensure!(
            path.canonicalize()?.starts_with(root),
            "Reparse point fora da pasta do jogo"
        );
        total = total
            .checked_add(if metadata.is_dir() {
                bundle_size(root, &path, depth + 1)?
            } else {
                entry.metadata()?.len()
            })
            .context("Tamanho do pacote excedido")?;
    }
    Ok(total)
}
pub fn import_zip(zip_path: &Path, bundles: &Path) -> Result<PathBuf> {
    let mut archive = zip::ZipArchive::new(File::open(zip_path)?)?;
    ensure!(archive.len() <= 50_000, "ZIP com arquivos demais");
    let stage = bundles.join(format!("{}.partial", Uuid::new_v4()));
    fs::create_dir_all(&stage)?;
    let result = (|| -> Result<PathBuf> {
        let mut expanded = 0u64;
        let mut paths = HashSet::new();
        for i in 0..archive.len() {
            let mut member = archive.by_index(i)?;
            let relative = safe_relative(member.name().trim_end_matches('/'))?;
            ensure!(
                paths.insert(relative.to_string_lossy().to_ascii_lowercase()),
                "ZIP contém nomes duplicados/ambíguos"
            );
            ensure!(
                !member.is_symlink() && !member.encrypted(),
                "ZIP com symlink ou criptografia não suportado"
            );
            expanded = expanded
                .checked_add(member.size())
                .context("Tamanho ZIP excedido")?;
            ensure!(
                expanded <= MAX_EXPANDED && member.size() <= 1024 * 1024 * 1024,
                "ZIP excede limite de expansão (4 GiB total / 1 GiB por arquivo)"
            );
            ensure!(
                member.size() <= 1024 * 1024
                    || member.size() / member.compressed_size().max(1) <= 500,
                "ZIP com taxa de expansão perigosa"
            );
            let target = stage.join(relative);
            if member.is_dir() {
                fs::create_dir_all(&target)?;
                continue;
            }
            fs::create_dir_all(target.parent().context("ZIP sem diretório")?)?;
            let mut output = File::create(&target)?;
            let size = member.size();
            let copied = std::io::copy(&mut (&mut member).take(size + 1), &mut output)?;
            ensure!(copied == size, "ZIP truncado ou expansão divergente");
            output.flush()?;
        }
        let effective = if stage.join("index.html").exists() || stage.join("wgr.game.json").exists()
        {
            stage.clone()
        } else {
            let dirs: Vec<_> = fs::read_dir(&stage)?.collect::<std::io::Result<_>>()?;
            ensure!(
                dirs.len() == 1 && dirs[0].path().is_dir(),
                "ZIP precisa conter index.html ou uma única pasta de jogo"
            );
            dirs[0].path()
        };
        inspect_bundle(&effective)?;
        let destination = bundles.join(Uuid::new_v4().to_string());
        let sub = effective.strip_prefix(&stage)?.to_path_buf();
        fs::rename(&stage, &destination)?;
        Ok(destination.join(sub))
    })();
    if result.is_err() {
        // Only this freshly generated staging directory is removed.
        if stage.parent() == Some(bundles) && stage.extension().is_some_and(|e| e == "partial") {
            let _ = crate::security::remove_owned_directory(bundles, &stage);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Manual, synthetic I/O comparison. Not a substitute for GTA cold/warm
    /// scene timings: intentionally ignored by ordinary CI tests.
    #[test]
    #[ignore = "perfil de cache: benchmark manual de I/O local"]
    fn compare_verified_lru_reads_under_contention() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = std::sync::Arc::new(DiskCache::open(temp.path().into(), 32 << 20)?);
        let mut keys = Vec::new();
        for chunk in 0..12 {
            let owned: Vec<(String, Vec<u8>)> = (0..8)
                .map(|n| {
                    let k = chunk * 8 + n;
                    let bytes: Vec<u8> = (0..128 << 10)
                        .map(|j| ((j * 37 + k * 113 + j / 79) % 251) as u8)
                        .collect();
                    (format!("block-{k}"), bytes)
                })
                .collect();
            let borrowed: Vec<(String, &[u8])> = owned
                .iter()
                .map(|(key, value)| (key.clone(), value.as_slice()))
                .collect();
            cache.put_batch(&borrowed)?;
            cache.unpin_all();
            keys.extend(owned.into_iter().map(|(key, _)| key));
        }
        let compare = |old: bool| {
            let started = Instant::now();
            std::thread::scope(|scope| {
                for worker in 0..16 {
                    let cache = cache.clone();
                    let keys = &keys;
                    scope.spawn(move || {
                        for n in 0..450usize {
                            let key = &keys[(n * 17 + worker * 13) % keys.len()];
                            if old {
                                // Reference implementation from 7e79295:
                                // identical two SQL lookups, verify each
                                // 128-KiB file, immediate LRU update.
                                let hash: String = cache
                                    .db
                                    .lock()
                                    .unwrap()
                                    .query_row("SELECT hash FROM refs WHERE key=?1", [key], |r| r.get(0))
                                    .unwrap();
                                let path = cache.path(&hash).unwrap();
                                let file = File::open(path).unwrap();
                                assert!(file.metadata().unwrap().len() <= 128 << 10);
                                let mut bytes = Vec::new();
                                file.take((128 << 10) + 1).read_to_end(&mut bytes).unwrap();
                                assert_eq!(sha256(&bytes), hash);
                                let db = cache.db.lock().unwrap();
                                let current: String = db
                                    .query_row("SELECT hash FROM refs WHERE key=?1", [key], |r| r.get(0))
                                    .unwrap();
                                assert_eq!(hash, current);
                                db.execute(
                                    "UPDATE objects SET last_access=?1 WHERE hash=?2 AND last_access<>?1",
                                    params![crate::domain::now(), hash],
                                )
                                .unwrap();
                            } else {
                                assert_eq!(cache.read(key, 128 << 10).unwrap().unwrap().len(), 128 << 10);
                            }
                        }
                    });
                }
            });
            started.elapsed()
        };
        let legacy_a = compare(true);
        let new = compare(false);
        let legacy_b = compare(true);
        eprintln!(
            "cache synthetic benchmark: 7200 verified reads, legacy A={:.2}s, batched={:.2}s, legacy B={:.2}s",
            legacy_a.as_secs_f64(),
            new.as_secs_f64(),
            legacy_b.as_secs_f64()
        );
        Ok(())
    }
    #[test]
    fn allocation_free_digest_check_matches_existing_format() {
        for data in [b"".as_slice(), b"abc", &[0xff; 128], &[0x7e; 131072]] {
            let hash = sha256(data);
            assert!(sha256_matches(data, &hash));
            assert!(!sha256_matches(data, &hash[..63]));
            let mut wrong = hash.into_bytes();
            wrong[63] = if wrong[63] == b'0' { b'1' } else { b'0' };
            assert!(!sha256_matches(data, std::str::from_utf8(&wrong).unwrap()));
        }
    }

    #[test]
    fn bounded_file_hash_checks_the_entire_file_and_rejects_extra_bytes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fixture.wasm");
        for len in [0, 65535, 65536, 65537, 131073] {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            fs::write(&path, &data)?;
            assert_eq!(sha256_file(&path, len)?, sha256(&data));
            if len > 0 {
                assert!(sha256_file(&path, len - 1).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn verified_reads_use_small_allocation_hints_without_trusting_index_size() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = DiskCache::open(temp.path().into(), 1 << 20)?;
        let small = vec![7u8; 23];
        cache.put("small", &small)?;
        cache.unpin_all();
        let data = cache.read("small", 8 << 20)?.unwrap();
        assert_eq!(data, small);
        assert!(
            data.capacity() <= 256,
            "small file reserved {} bytes",
            data.capacity()
        );
        // Corrupt size metadata is not a trusted length or a validation bypass.
        cache
            .db
            .lock()
            .unwrap()
            .execute("UPDATE objects SET size=1 WHERE hash=?1", [sha256(&small)])?;
        assert_eq!(cache.read("small", 8 << 20)?, Some(small));
        assert!(cache.read("small", 3).is_err());
        Ok(())
    }

    #[test]
    fn writes_with_free_space_defer_lru_without_rewinding_recency() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = DiskCache::open(temp.path().into(), 64)?;
        cache.put("original", b"aaaa")?;
        cache.unpin_all();
        assert!(cache.read("original", 4)?.is_some());
        cache.put_batch(&[("other".into(), b"bbbb")])?;
        cache.put("alias", b"aaaa")?;
        assert_eq!(cache.read_timings().2, 0);
        let mut db = cache.db.lock().unwrap();
        let hash = sha256(b"aaaa");
        let stamp: i64 = db.query_row(
            "SELECT last_access FROM objects WHERE hash=?1",
            [&hash],
            |r| r.get(0),
        )?;
        cache.flush_accesses(&mut db)?;
        let after: i64 = db.query_row(
            "SELECT last_access FROM objects WHERE hash=?1",
            [&hash],
            |r| r.get(0),
        )?;
        assert_eq!(after, stamp, "a delayed read must not undo a newer write");
        Ok(())
    }

    #[test]
    fn batched_lru_touches_are_applied_before_eviction() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = DiskCache::open(temp.path().into(), 8)?;
        cache.put("old", b"aaaa")?;
        cache.put("recent", b"bbbb")?;
        cache.unpin_all();
        // Force deterministic recency ordering instead of sleeping for a
        // wall-clock second (crate::domain::now uses seconds).
        {
            let db = cache.db.lock().unwrap();
            db.execute(
                "UPDATE objects SET last_access=1 WHERE hash=?1",
                [sha256(b"bbbb")],
            )?;
            db.execute(
                "UPDATE objects SET last_access=0 WHERE hash=?1",
                [sha256(b"aaaa")],
            )?;
        }
        assert_eq!(cache.read("old", 4)?, Some(b"aaaa".to_vec()));
        assert_eq!(cache.read_timings().2, 0, "one touch stays pending");
        cache.put("new", b"cccc")?;
        assert_eq!(cache.read("old", 4)?, Some(b"aaaa".to_vec()));
        assert_eq!(
            cache.read("recent", 4)?,
            None,
            "untouched older object evicted"
        );
        assert_eq!(cache.read("new", 4)?, Some(b"cccc".to_vec()));
        assert!(cache.read_timings().2 >= 1);
        Ok(())
    }
    #[test]
    fn cache_budget_change_preserves_content_and_enforces_next_eviction() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cache = DiskCache::open(temp.path().into(), 16)?;
        cache.put("first", b"aaaa")?;
        cache.put("second", b"bbbb")?;
        cache.unpin_all();
        cache.set_limit(8);
        assert_eq!(cache.stats()?.limit, 8);
        assert_eq!(cache.read("first", 4)?, Some(b"aaaa".to_vec()));
        cache.put("third", b"cccc")?;
        assert_eq!(cache.stats()?.bytes, 8);
        assert_eq!(cache.read("first", 4)?, Some(b"aaaa".to_vec()));
        assert!(cache.read("second", 4)?.is_none());
        assert_eq!(cache.read("third", 4)?, Some(b"cccc".to_vec()));
        Ok(())
    }
    #[test]
    fn concurrent_verified_readers_and_batch_writers_keep_cache_consistent() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = std::sync::Arc::new(DiskCache::open_with_readers(
            temp.path().into(),
            16 << 20,
            4,
        )?);
        let contents: Vec<u8> = (0..128 << 10).map(|i| (i % 251) as u8).collect();
        cache.put("constant", &contents)?;
        cache.unpin_all();
        std::thread::scope(|scope| {
            for _ in 0..6 {
                let cache = cache.clone();
                let expected = &contents;
                scope.spawn(move || {
                    for _ in 0..30 {
                        assert_eq!(
                            cache.read("constant", 128 << 10).unwrap().as_deref(),
                            Some(expected.as_slice())
                        );
                    }
                });
            }
            let cache = cache.clone();
            scope.spawn(move || {
                for number in 0..30 {
                    let key = format!("other-{number}");
                    let block = vec![number as u8; 256];
                    cache.put_batch(&[(key, block.as_slice())]).unwrap();
                    cache.unpin_all();
                }
            });
        });
        assert_eq!(cache.read("constant", 128 << 10)?, Some(contents));
        assert!(cache.stats()?.bytes <= cache.stats()?.limit);
        Ok(())
    }

    #[test]
    fn pooled_verified_read_does_not_wait_for_writer_mutex() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = DiskCache::open_with_readers(temp.path().into(), 1 << 20, 2)?;
        cache.put("key", b"verified")?;
        let writer = cache.db.lock().unwrap();
        let result = std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let cache = &cache;
            scope.spawn(move || {
                let _ = tx.send(cache.read("key", 16));
            });
            let result = rx.recv_timeout(std::time::Duration::from_secs(2));
            drop(writer);
            result
        });
        assert_eq!(result??.as_deref(), Some(&b"verified"[..]));
        Ok(())
    }

    #[test]
    fn failed_lru_flush_retains_pending_accesses() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = DiskCache::open_with_readers(temp.path().into(), 1 << 20, 2)?;
        cache.put("key", b"verified")?;
        assert!(cache.read("key", 16)?.is_some());
        let mut db = cache.db.lock().unwrap();
        db.execute_batch("CREATE TRIGGER fail_touch BEFORE UPDATE OF last_access ON objects BEGIN SELECT RAISE(ABORT,'test'); END;")?;
        assert!(cache.flush_accesses(&mut db).is_err());
        assert_eq!(cache.accessed.lock().unwrap().len(), 1);
        db.execute_batch("DROP TRIGGER fail_touch;")?;
        cache.flush_accesses(&mut db)?;
        assert!(cache.accessed.lock().unwrap().is_empty());
        Ok(())
    }

    #[test]
    fn pooled_readers_observe_remaps_and_verify_corruption() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = DiskCache::open_with_readers(temp.path().into(), 1 << 20, 4)?;
        cache.put("key", b"first")?;
        assert_eq!(cache.read("key", 16)?.as_deref(), Some(&b"first"[..]));
        let second = cache.put("key", b"second")?;
        assert_eq!(cache.read("key", 16)?.as_deref(), Some(&b"second"[..]));
        // Invalid allocation hints cannot override verified contents.
        cache.db.lock().unwrap().execute(
            "UPDATE objects SET size=-1 WHERE hash=?1",
            [sha256(b"second")],
        )?;
        assert_eq!(cache.read("key", 16)?.as_deref(), Some(&b"second"[..]));
        assert!(cache.read("key", 3).is_err());
        fs::write(second, b"broken")?;
        assert!(cache.read("key", 16)?.is_none());
        Ok(())
    }

    #[test]
    #[ignore = "benchmark local de cache verificado"]
    fn compare_wal_reader_pool() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let bytes: Vec<u8> = (0..128 << 10).map(|n| (n % 251) as u8).collect();
        let cache = DiskCache::open(temp.path().into(), 64 << 20)?;
        for n in 0..128 {
            let mut block = bytes.clone();
            block[0] = n as u8;
            cache.put(&format!("block-{n}"), &block)?;
            cache.unpin_all();
        }
        drop(cache);
        for readers in [0, 4, 4, 0, 0, 4] {
            let cache = DiskCache::open_with_readers(temp.path().into(), 64 << 20, readers)?;
            let started = Instant::now();
            std::thread::scope(|scope| {
                for worker in 0..16 {
                    let cache = &cache;
                    let bytes = &bytes;
                    scope.spawn(move || {
                        for n in 0..128 {
                            let index = (worker * 13 + n * 17) % 128;
                            let data = cache
                                .read(&format!("block-{index}"), 128 << 10)
                                .unwrap()
                                .unwrap();
                            assert_eq!(data[0], index as u8);
                            assert_eq!(&data[1..], &bytes[1..]);
                        }
                    });
                }
            });
            let (wait, verify, _, _) = cache.read_timings();
            eprintln!(
                "wal readers={readers} reads=2048 elapsed_ms={} lock_wait_ms={wait} verify_ms={verify}",
                started.elapsed().as_millis()
            );
        }
        Ok(())
    }
    #[test]
    fn paged_eviction_preserves_pins_and_tie_breaks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = DiskCache::open(temp.path().into(), 300)?;
        {
            let mut db = cache.db.lock().unwrap();
            let tx = db.transaction()?;
            for i in 0..300 {
                let hash = format!("{i:064x}");
                tx.execute(
                    "INSERT INTO objects(hash,size,last_access) VALUES(?1,1,0)",
                    [&hash],
                )?;
                tx.execute("INSERT INTO refs(key,hash) VALUES(?1,?1)", [&hash])?;
            }
            tx.commit()?;
        }
        // Entire first page is pinned, including the equal-timestamp boundary.
        let db = cache.db.lock().unwrap();
        let pinned: HashSet<_> = (0..150).map(|i| format!("{i:064x}")).collect();
        assert!(cache.evict_to_fit(&db, 300, 140, |hash| pinned.contains(hash))?);
        let remaining: Vec<String> = db
            .prepare("SELECT hash FROM objects ORDER BY hash")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let expected: Vec<_> = (0..150)
            .chain(290..300)
            .map(|i| format!("{i:064x}"))
            .collect();
        assert_eq!(remaining, expected);
        let total: u64 = db.query_row("SELECT bytes FROM cache_totals WHERE id=1", [], |r| {
            r.get(0)
        })?;
        assert_eq!(total, 160);
        assert!(!cache.evict_to_fit(&db, 160, 141, |_| true)?);
        Ok(())
    }

    #[test]
    fn unpinned_streaming_batches_preserve_other_pins() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = DiskCache::open(temp.path().into(), 8)?;
        cache.put("pinned", b"abcd")?;
        cache.put_batch_unpinned(&[("stream-1".into(), b"efgh")])?;
        cache.put_batch_unpinned(&[("stream-2".into(), b"ijkl")])?;
        assert_eq!(cache.read("pinned", 4)?, Some(b"abcd".to_vec()));
        assert!(cache.read("stream-1", 4)?.is_none());
        assert_eq!(cache.read("stream-2", 4)?, Some(b"ijkl".to_vec()));
        assert_eq!(cache.pinned.lock().unwrap().len(), 1);
        Ok(())
    }

    #[test]
    fn unpinned_object_keeps_range_limits_and_protects_active_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pack = vec![7; (128 << 10) + 1];
        let cache = DiskCache::open(temp.path().into(), pack.len() as u64 + 4)?;
        cache.put("pinned", b"abcd")?;
        assert!(
            cache
                .put_batch_unpinned(&[("block".into(), &pack)])
                .is_err()
        );
        cache.put_unpinned("pack", &pack)?;
        cache.put_unpinned("alias", &pack)?;
        assert_eq!(cache.stats()?.objects, 2);
        assert_eq!(cache.read("pack", pack.len())?, Some(pack));
        cache.put_unpinned("next", b"efgh")?;
        assert!(cache.read("alias", 8)?.is_none());
        assert_eq!(cache.read("pinned", 4)?.as_deref(), Some(&b"abcd"[..]));
        assert_eq!(cache.pinned.lock().unwrap().len(), 1);
        Ok(())
    }

    #[test]
    fn bounded_cache_range_batch_is_atomic_for_refs_and_quota() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = DiskCache::open(temp.path().into(), 12)?;
        cache.put_batch(&[
            ("a".into(), b"abcd"),
            ("b".into(), b"efgh"),
            ("c".into(), b"abcd"),
        ])?;
        assert_eq!(cache.stats()?.objects, 2, "identical chunks share a hash");
        assert_eq!(cache.stats()?.bytes, 8);
        assert_eq!(cache.read("c", 8)?.as_deref(), Some(&b"abcd"[..]));
        assert!(cache.put_batch(&[("too-big".into(), &[0; 13])]).is_err());
        assert_eq!(cache.stats()?.bytes, 8);
        assert!(
            cache.put_batch(&[("d".into(), b"ijklmn")]).is_err(),
            "pinned batch cannot exceed quota"
        );
        assert_eq!(cache.stats()?.bytes, 8);
        cache.unpin_all();
        cache.put_batch(&[("d".into(), b"ijklmn")])?;
        assert!(cache.stats()?.bytes <= 12);
        assert_eq!(cache.read("d", 12)?.as_deref(), Some(&b"ijklmn"[..]));
        cache.unpin_all();
        cache.put_batch(&[("d".into(), b"ijklmn")])?;
        assert_eq!(
            cache.stats()?.bytes,
            10,
            "reusing a hash cannot double-account bytes"
        );
        Ok(())
    }
    #[test]
    fn cache_total_migrates_and_tracks_evictions_and_corruption() -> Result<()> {
        let temp = tempfile::tempdir()?;
        // Model a database created by a previous WGR version.
        {
            let db = Connection::open(temp.path().join("cache.sqlite"))?;
            db.execute_batch("CREATE TABLE objects(hash TEXT PRIMARY KEY,size INTEGER NOT NULL,last_access INTEGER NOT NULL);
                CREATE TABLE refs(key TEXT PRIMARY KEY,hash TEXT NOT NULL);")?;
        }
        let cache = DiskCache::open(temp.path().into(), 12)?;
        cache.put("first", b"aaaa")?;
        cache.put("second", b"bbbb")?;
        assert_eq!(cache.stats()?.bytes, 8);
        cache.unpin_all();
        cache.put("third", b"cccccccccccc")?;
        assert_eq!(cache.stats()?.bytes, 12);
        assert_eq!(cache.stats()?.objects, 1);
        assert_eq!(cache.read("third", 12)?, Some(b"cccccccccccc".to_vec()));
        drop(cache);
        let cache = DiskCache::open(temp.path().into(), 12)?;
        assert_eq!(
            cache.stats()?.bytes,
            12,
            "reopening must preserve the total"
        );
        cache.unpin_all();
        let path = cache.get("third")?.context("cached object")?;
        cache.unpin_all();
        fs::write(path, b"corrupt")?;
        assert_eq!(cache.read("third", 12)?, None);
        assert_eq!(
            cache.stats()?.bytes,
            0,
            "corrupt deletions update the total"
        );
        cache.put("last", b"ok")?;
        cache.unpin_all();
        assert_eq!(cache.stats()?.bytes, 2);
        cache.clear()?;
        assert_eq!(cache.stats()?.bytes, 0);
        Ok(())
    }
    #[test]
    fn corrupt_cache_hashes_are_rejected_without_poisoning_the_cache() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = DiskCache::open(temp.path().into(), 64)?;
        for hash in ["", "a", "é", "../outside", &"g".repeat(64), &"é".repeat(32)] {
            cache.db.lock().unwrap().execute(
                "INSERT OR REPLACE INTO refs(key,hash) VALUES('corrupt',?1)",
                [hash],
            )?;
            assert!(cache.get("corrupt").is_err(), "{hash:?}");
        }
        cache.put("valid", b"original")?;
        assert_eq!(cache.read("valid", 8)?, Some(b"original".to_vec()));
        cache.unpin_all();
        cache.db.lock().unwrap().execute(
            "INSERT INTO objects(hash,size,last_access) VALUES('',64,0)",
            [],
        )?;
        assert!(cache.clear().is_err());
        assert!(cache.put("evict", &[0; 64]).is_err());
        assert!(cache.stats().is_ok(), "erro não envenena o mutex");
        Ok(())
    }

    #[test]
    fn bounded_cache_reads_verify_content_without_pinning_or_deleting_on_limit_error() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let cache = DiskCache::open(temp.path().into(), 8)?;
        let first = cache.put("a", b"1234")?;
        cache.unpin_all();
        assert!(cache.read("a", 3).is_err());
        assert!(first.exists());
        assert_eq!(cache.read("a", 4)?, Some(b"1234".to_vec()));
        let second = cache.put("b", b"56789012")?;
        assert!(!first.exists());
        fs::write(&second, b"bad data")?;
        assert!(cache.read("b", 8)?.is_none());
        assert_eq!(cache.stats()?.objects, 0);
        Ok(())
    }
    #[test]
    fn cache_integrity_quota_and_pins() -> Result<()> {
        let t = tempfile::tempdir()?;
        let c = DiskCache::open(t.path().into(), 6)?;
        let a = c.put("a", b"1234")?;
        assert!(c.put("b", b"5678").is_err());
        c.unpin_all();
        c.put("b", b"5678")?;
        assert!(!a.exists());
        let b = c.get("b")?.context("objeto")?;
        fs::write(&b, b"bad!")?;
        assert!(c.get("b")?.is_none());
        assert_eq!(c.stats()?.objects, 0);
        Ok(())
    }
    #[test]
    fn zip_slip_is_rejected_without_escape() -> Result<()> {
        let t = tempfile::tempdir()?;
        let path = t.path().join("bad.zip");
        let mut z = zip::ZipWriter::new(File::create(&path)?);
        z.start_file("../escaped", zip::write::SimpleFileOptions::default())?;
        z.write_all(b"no")?;
        z.finish()?;
        let bundles = t.path().join("bundles");
        fs::create_dir(&bundles)?;
        assert!(import_zip(&path, &bundles).is_err());
        assert!(!t.path().join("escaped").exists());
        Ok(())
    }
}
