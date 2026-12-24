//! Persistence: engine snapshots and the incident store.
//!
//! * **Snapshots** capture the engine's learned state (series history,
//!   detector baselines, incidents, graph) every `snapshot_interval` and at
//!   shutdown, so that a restart does not mean hours of re-learning. The file
//!   is `ETIOSNAP` + container version + payload length + CRC-32 + an
//!   LZ4-compressed postcard payload, written to a temporary file, fsynced
//!   and atomically renamed: a crash mid-write leaves the previous snapshot
//!   intact, and a corrupted file is detected and ignored.
//! * **SQLite** keeps every incident ever seen (the engine keeps only recent
//!   ones in memory) and the feedback users give on root causes, which is
//!   what a retrained ranking model learns from.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use etio_engine::{EngineSnapshot, Event, Incident};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;

use crate::actor::EngineHandle;

const MAGIC: &[u8; 8] = b"ETIOSNAP";
const CONTAINER_VERSION: u32 = 1;
const SCHEMA_VERSION: i32 = 1;
/// Hard ceiling on uncompressed snapshot size (512 MiB), defending against LZ4
/// decompression bombs in tampered snapshot files.
const MAX_SNAPSHOT_UNCOMPRESSED_BYTES: usize = 512 << 20;
/// Hard ceiling on compressed snapshot file size read from disk.
const MAX_SNAPSHOT_FILE_BYTES: u64 = (512 << 20) + (1 << 20);

#[cfg(unix)]
fn create_restricted_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)
}

#[cfg(not(unix))]
fn create_restricted_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::create(path)
}

/// Reads a snapshot file from disk, refusing non-regular files and enforcing
/// [`MAX_SNAPSHOT_FILE_BYTES`] before buffering.
fn read_snapshot_bytes(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let meta = file.metadata().with_context(|| format!("stating {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.len() > MAX_SNAPSHOT_FILE_BYTES {
        bail!("snapshot {} exceeds the {MAX_SNAPSHOT_FILE_BYTES}-byte file size limit", path.display());
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(MAX_SNAPSHOT_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {}", path.display()))?;
    if (buf.len() as u64) > MAX_SNAPSHOT_FILE_BYTES {
        bail!("snapshot {} exceeds the {MAX_SNAPSHOT_FILE_BYTES}-byte file size limit", path.display());
    }
    Ok(Some(buf))
}

#[cfg(unix)]
fn restrict_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_file(_path: &Path) {}

/// Serialises a snapshot to `path` atomically. Returns the file size.
///
/// # Errors
/// Fails on serialisation or I/O errors.
pub fn write_snapshot(path: &Path, snap: &EngineSnapshot) -> anyhow::Result<usize> {
    let payload = postcard::to_stdvec(snap).context("serialising snapshot")?;
    let compressed = lz4_flex::compress_prepend_size(&payload);
    let mut buf = Vec::with_capacity(compressed.len() + 24);
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&CONTAINER_VERSION.to_le_bytes());
    buf.extend_from_slice(&(compressed.len() as u64).to_le_bytes());
    buf.extend_from_slice(&crc32fast::hash(&compressed).to_le_bytes());
    buf.extend_from_slice(&compressed);

    let tmp = path.with_extension("tmp");
    {
        let mut f = create_restricted_file(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        restrict_file(&tmp);
        f.write_all(&buf)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("renaming snapshot into {}", path.display()))?;
    restrict_file(path);
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(buf.len())
}

/// Reads a snapshot. Returns `Ok(None)` if the file does not exist.
///
/// # Errors
/// Fails if the file exists but is corrupted or of an unknown version.
pub fn read_snapshot(path: &Path) -> anyhow::Result<Option<EngineSnapshot>> {
    let Some(buf) = read_snapshot_bytes(path)? else {
        return Ok(None);
    };
    if buf.len() < 24 || &buf[..8] != MAGIC {
        bail!("{} is not an Etio snapshot", path.display());
    }
    let version = u32::from_le_bytes(buf[8..12].try_into()?);
    if version != CONTAINER_VERSION {
        bail!("unsupported snapshot container version {version}");
    }
    let len = usize::try_from(u64::from_le_bytes(buf[12..20].try_into()?))?;
    let crc = u32::from_le_bytes(buf[20..24].try_into()?);
    let end = 24usize.checked_add(len).context("snapshot length overflows")?;
    let payload = buf.get(24..end).context("snapshot is truncated")?;
    if crc32fast::hash(payload) != crc {
        bail!("snapshot checksum mismatch (corrupted file)");
    }
    if payload.len() < 4 {
        bail!("snapshot payload is truncated");
    }
    let uncompressed = u32::from_le_bytes(payload[..4].try_into()?) as usize;
    if uncompressed > MAX_SNAPSHOT_UNCOMPRESSED_BYTES {
        bail!("snapshot uncompressed size {uncompressed} exceeds the {MAX_SNAPSHOT_UNCOMPRESSED_BYTES}-byte limit");
    }
    let raw = lz4_flex::decompress_size_prepended(payload).context("decompressing snapshot")?;
    Ok(Some(postcard::from_bytes(&raw).context("decoding snapshot")?))
}

/// Metadata returned by [`inspect_snapshot`].
#[derive(Clone, Debug, serde::Serialize)]
pub struct SnapshotInfo {
    /// Snapshot container version.
    pub container_version: u32,
    /// Snapshot format version.
    pub snapshot_format: u32,
    /// File size on disk (bytes).
    pub compressed_bytes: usize,
    /// Uncompressed postcard payload size (bytes).
    pub raw_bytes: usize,
    /// Window resolution in seconds.
    pub resolution_s: f64,
    /// Number of series stored.
    pub series: usize,
    /// Latest window index stored, if any.
    pub last_window: Option<i64>,
    /// Number of incidents stored in the snapshot.
    pub incidents: usize,
    /// Number of dependency edges stored.
    pub edges: usize,
    /// Engine clock (ns since epoch).
    pub now: i64,
    /// Whether internal store invariants validate cleanly.
    pub valid: bool,
}

/// Verifies a snapshot's checksum and returns its metadata without starting an engine.
///
/// # Errors
/// Fails if the file cannot be read, is corrupted, or cannot be decoded.
pub fn inspect_snapshot(path: &Path) -> anyhow::Result<SnapshotInfo> {
    let buf = read_snapshot_bytes(path)?.with_context(|| format!("reading {}: file not found", path.display()))?;
    if buf.len() < 24 || &buf[..8] != MAGIC {
        bail!("{} is not an Etio snapshot", path.display());
    }
    let container_version = u32::from_le_bytes(buf[8..12].try_into()?);
    if container_version != CONTAINER_VERSION {
        bail!("unsupported snapshot container version {container_version}");
    }
    let len = usize::try_from(u64::from_le_bytes(buf[12..20].try_into()?))?;
    let crc = u32::from_le_bytes(buf[20..24].try_into()?);
    let end = 24usize.checked_add(len).context("snapshot length overflows")?;
    let payload = buf.get(24..end).context("snapshot is truncated")?;
    if crc32fast::hash(payload) != crc {
        bail!("snapshot checksum mismatch (corrupted file)");
    }
    if payload.len() < 4 {
        bail!("snapshot payload is truncated");
    }
    let uncompressed = u32::from_le_bytes(payload[..4].try_into()?) as usize;
    if uncompressed > MAX_SNAPSHOT_UNCOMPRESSED_BYTES {
        bail!("snapshot uncompressed size {uncompressed} exceeds the {MAX_SNAPSHOT_UNCOMPRESSED_BYTES}-byte limit");
    }
    let raw = lz4_flex::decompress_size_prepended(payload).context("decompressing snapshot")?;
    let snap: EngineSnapshot = postcard::from_bytes(&raw).context("decoding snapshot")?;
    #[allow(clippy::cast_precision_loss)]
    Ok(SnapshotInfo {
        container_version,
        snapshot_format: snap.format,
        compressed_bytes: buf.len(),
        raw_bytes: raw.len(),
        resolution_s: snap.resolution as f64 / 1e9,
        series: snap.store.len(),
        last_window: snap.store.last_window(),
        incidents: snap.incidents.all().count(),
        edges: snap.edges.len(),
        now: snap.now,
        valid: snap.store.validate().is_ok(),
    })
}

/// A feedback entry.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FeedbackRow {
    /// Incident.
    pub incident: String,
    /// Confirmed root cause.
    pub root_cause: String,
    /// Free text.
    pub comment: String,
    /// When it was recorded, seconds since the epoch.
    pub recorded_at: i64,
}

/// The durable store.
pub struct Store {
    conn: Mutex<Connection>,
    dir: PathBuf,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("dir", &self.dir).finish_non_exhaustive()
    }
}

impl Store {
    /// Opens (or creates) the store in `dir`.
    ///
    /// # Errors
    /// Fails if the directory or database cannot be created or migrated.
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let db_path = dir.join("etio.sqlite");
        let conn = Connection::open(&db_path).context("opening the incident database")?;
        restrict_file(&db_path);
        conn.pragma_update(None, "busy_timeout", 5_000)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        restrict_file(&dir.join("etio.sqlite-wal"));
        restrict_file(&dir.join("etio.sqlite-shm"));
        let version: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            bail!("database schema {version} is newer than this server ({SCHEMA_VERSION})");
        }
        if version < 1 {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS incidents (
                     id TEXT PRIMARY KEY,
                     status TEXT NOT NULL,
                     start_ns INTEGER NOT NULL,
                     opened_ns INTEGER NOT NULL,
                     resolved_ns INTEGER,
                     top_candidate TEXT,
                     body TEXT NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS incidents_start ON incidents(start_ns);
                 CREATE TABLE IF NOT EXISTS feedback (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     incident TEXT NOT NULL,
                     root_cause TEXT NOT NULL,
                     comment TEXT NOT NULL,
                     recorded_at INTEGER NOT NULL
                 );
                 PRAGMA user_version = 1;",
            )?;
        }
        Ok(Self { conn: Mutex::new(conn), dir: dir.to_owned() })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Path of the engine snapshot.
    #[must_use]
    pub fn snapshot_path(&self) -> PathBuf {
        self.dir.join("engine.snapshot")
    }

    /// Inserts or updates an incident.
    ///
    /// # Errors
    /// Fails on database errors.
    pub fn upsert_incident(&self, i: &Incident) -> anyhow::Result<()> {
        let body = serde_json::to_string(i)?;
        let status = serde_json::to_value(i.status)?.as_str().unwrap_or("open").to_owned();
        self.conn().execute(
            "INSERT INTO incidents (id, status, start_ns, opened_ns, resolved_ns, top_candidate, body)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET status = excluded.status, resolved_ns = excluded.resolved_ns,
                 top_candidate = excluded.top_candidate, body = excluded.body",
            params![
                i.id,
                status,
                i.start,
                i.opened_at,
                i.resolved_at,
                i.top_candidate().map(|(s, _)| s.to_owned()),
                body
            ],
        )?;
        Ok(())
    }

    /// Looks up an incident.
    ///
    /// # Errors
    /// Fails on database or decoding errors.
    pub fn incident(&self, id: &str) -> anyhow::Result<Option<Incident>> {
        let body: Option<String> =
            self.conn().query_row("SELECT body FROM incidents WHERE id = ?1", [id], |r| r.get(0)).optional()?;
        body.map(|b| serde_json::from_str(&b).context("decoding stored incident")).transpose()
    }

    /// Records the root cause a user confirmed.
    ///
    /// # Errors
    /// Fails on database errors.
    pub fn record_feedback(&self, incident: &str, root_cause: &str, comment: &str) -> anyhow::Result<()> {
        let now = i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs())?;
        self.conn().execute(
            "INSERT INTO feedback (incident, root_cause, comment, recorded_at) VALUES (?1, ?2, ?3, ?4)",
            params![incident, root_cause, comment, now],
        )?;
        Ok(())
    }

    /// Lists persisted incidents, most recent first, with optional filters.
    ///
    /// # Errors
    /// Fails on database or decoding errors.
    pub fn list_incidents(
        &self,
        status: Option<&str>,
        from_ns: Option<i64>,
        to_ns: Option<i64>,
        limit: usize,
        offset: usize,
    ) -> anyhow::Result<Vec<Incident>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT body FROM incidents
             WHERE (?1 IS NULL OR status = ?1)
               AND (?2 IS NULL OR start_ns >= ?2)
               AND (?3 IS NULL OR start_ns <= ?3)
             ORDER BY start_ns DESC, id DESC
             LIMIT ?4 OFFSET ?5",
        )?;
        let limit_i = i64::try_from(limit.min(500)).unwrap_or(500);
        let offset_i = i64::try_from(offset).unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![status, from_ns, to_ns, limit_i, offset_i], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let body = row?;
            out.push(serde_json::from_str(&body).context("decoding stored incident")?);
        }
        Ok(out)
    }

    /// Feedback entries recorded for a specific incident, oldest first.
    ///
    /// # Errors
    /// Fails on database errors.
    pub fn feedback_for(&self, incident: &str) -> anyhow::Result<Vec<FeedbackRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT incident, root_cause, comment, recorded_at FROM feedback WHERE incident = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([incident], |r| {
            Ok(FeedbackRow { incident: r.get(0)?, root_cause: r.get(1)?, comment: r.get(2)?, recorded_at: r.get(3)? })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Paginated feedback entries, most recent first.
    ///
    /// # Errors
    /// Fails on database errors.
    pub fn feedback_page(&self, limit: usize, offset: usize) -> anyhow::Result<Vec<FeedbackRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT incident, root_cause, comment, recorded_at FROM feedback ORDER BY id DESC LIMIT ?1 OFFSET ?2",
        )?;
        let limit_i = i64::try_from(limit.min(1000)).unwrap_or(1000);
        let offset_i = i64::try_from(offset).unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![limit_i, offset_i], |r| {
            Ok(FeedbackRow { incident: r.get(0)?, root_cause: r.get(1)?, comment: r.get(2)?, recorded_at: r.get(3)? })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// All feedback, oldest first.
    ///
    /// # Errors
    /// Fails on database errors.
    pub fn feedback(&self) -> anyhow::Result<Vec<FeedbackRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT incident, root_cause, comment, recorded_at FROM feedback ORDER BY id")?;
        let rows = stmt.query_map([], |r| {
            Ok(FeedbackRow { incident: r.get(0)?, root_cause: r.get(1)?, comment: r.get(2)?, recorded_at: r.get(3)? })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

/// Takes a snapshot through the engine actor and writes it.
///
/// # Errors
/// Fails if the engine stopped or the file cannot be written.
pub async fn snapshot_now(handle: &EngineHandle, store: &Store) -> anyhow::Result<usize> {
    let started = Instant::now();
    let snap = handle.with_engine(|e| e.snapshot()).await?;
    let path = store.snapshot_path();
    let bytes = tokio::task::spawn_blocking(move || write_snapshot(&path, &snap)).await??;
    let m = handle.metrics();
    m.snapshot_seconds.observe(started.elapsed().as_secs_f64());
    m.snapshot_bytes.set(i64::try_from(bytes).unwrap_or(i64::MAX));
    Ok(bytes)
}

/// Background task: periodic snapshots, and every incident event persisted.
pub async fn run(handle: EngineHandle, store: Arc<Store>, interval: Duration, mut shutdown: watch::Receiver<bool>) {
    let mut events = handle.subscribe();
    let mut ticker = tokio::time::interval(interval);
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if let Err(e) = snapshot_now(&handle, &store).await {
                    tracing::warn!(error = %e, "snapshot failed");
                }
            }
            ev = events.recv() => match ev {
                Ok(event) => persist_event(&store, &event).await,
                Err(RecvError::Lagged(n)) => tracing::warn!(missed = n, "persistence fell behind the event stream"),
                Err(RecvError::Closed) => break,
            },
            _ = shutdown.changed() => {
                // Flush any incident events already queued in the broadcast channel.
                while let Ok(event) = events.try_recv() {
                    persist_event(&store, &event).await;
                }
                break;
            }
        }
    }
}

async fn persist_event(store: &Arc<Store>, event: &Event) {
    let incident = match event {
        Event::IncidentOpened { incident }
        | Event::IncidentAnalyzed { incident }
        | Event::IncidentResolved { incident } => incident,
    };
    let store = store.clone();
    let incident = incident.clone();
    let r = tokio::task::spawn_blocking(move || store.upsert_incident(&incident)).await;
    if !matches!(r, Ok(Ok(()))) {
        tracing::warn!("failed to persist incident");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use etio_engine::{Engine, EngineConfig};

    #[test]
    fn snapshots_round_trip_and_detect_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine.snapshot");
        assert!(read_snapshot(&path).unwrap().is_none());
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let bytes = write_snapshot(&path, &engine.snapshot()).unwrap();
        assert!(bytes > 24);
        let info = inspect_snapshot(&path).unwrap();
        assert_eq!(info.snapshot_format, etio_engine::SNAPSHOT_FORMAT);
        assert!(info.valid);
        assert_eq!(info.compressed_bytes, bytes);
        let back = read_snapshot(&path).unwrap().unwrap();
        assert_eq!(back.format, etio_engine::SNAPSHOT_FORMAT);

        let mut raw = std::fs::read(&path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xff;
        std::fs::write(&path, &raw).unwrap();
        assert!(read_snapshot(&path).unwrap_err().to_string().contains("checksum"));
        std::fs::write(&path, b"garbage").unwrap();
        assert!(read_snapshot(&path).is_err());

        // Length overflow and LZ4 uncompressed-size bomb must be rejected cleanly.
        let mut overflow = Vec::new();
        overflow.extend_from_slice(MAGIC);
        overflow.extend_from_slice(&CONTAINER_VERSION.to_le_bytes());
        overflow.extend_from_slice(&u64::MAX.to_le_bytes());
        overflow.extend_from_slice(&0u32.to_le_bytes());
        std::fs::write(&path, &overflow).unwrap();
        assert!(read_snapshot(&path).is_err());

        let mut bomb_payload = Vec::new();
        bomb_payload.extend_from_slice(&(u32::MAX).to_le_bytes());
        bomb_payload.extend_from_slice(&[0u8; 16]);
        let mut bomb = Vec::new();
        bomb.extend_from_slice(MAGIC);
        bomb.extend_from_slice(&CONTAINER_VERSION.to_le_bytes());
        bomb.extend_from_slice(&(bomb_payload.len() as u64).to_le_bytes());
        bomb.extend_from_slice(&crc32fast::hash(&bomb_payload).to_le_bytes());
        bomb.extend_from_slice(&bomb_payload);
        std::fs::write(&path, &bomb).unwrap();
        assert!(read_snapshot(&path).unwrap_err().to_string().contains("limit"));
    }

    #[test]
    fn store_keeps_incidents_and_feedback() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert!(store.incident("nope").unwrap().is_none());
        store.record_feedback("inc-1", "cart", "confirmed by on-call").unwrap();
        let fb = store.feedback().unwrap();
        assert_eq!(fb.len(), 1);
        assert_eq!(fb[0].root_cause, "cart");
        drop(store);
        // Re-opening an existing database keeps its content and schema.
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(store.feedback().unwrap().len(), 1);
        // Huge offsets must return an empty page rather than wrapping to offset 0.
        assert!(store.feedback_page(10, usize::MAX).unwrap().is_empty());
        assert!(store.list_incidents(None, None, None, 10, usize::MAX).unwrap().is_empty());
    }
}
