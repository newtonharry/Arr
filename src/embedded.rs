//! The embedded BitTorrent engine: one librqbit 9.1.0 session inside this process, used
//! instead of qBittorrent when `[embedded]` is configured. There is no HTTP daemon, web UI,
//! qBittorrent URL, credential or API.
//!
//! The rest of the app sees the same normalised client view as with qBittorrent
//! (`TorrentInfo`, `TorrentFile`, the qBittorrent state vocabulary), filled from the engine's
//! real state and from this module's own records:
//! - **Ownership.** Category and the `unified-media` tag are what the app assigned when it
//!   added the torrent (`embedded_torrents`). A torrent in the engine without that record
//!   reports neither, so it is treated as foreign.
//! - **Layout.** Files land where qBittorrent's default ("Original") layout would put them:
//!   a single-file torrent in the download directory, a multi-file torrent in
//!   `download_dir/<name>/`. Names are checked before anything is written.
//! - **Accounting.** The engine's upload and download counters exist only while a torrent is
//!   live and restart at every pause and session start. Lifetime bytes and seeding time are
//!   kept in SQLite, adding only increments observed within one live state, so a restart can
//!   lose a few unobserved bytes but never invents any. Seeding time counts only intervals
//!   whose both ends saw the torrent complete and live in the same live state.
//! - **Share limits.** The engine has none. They are enforced here: a complete torrent is
//!   paused once its ratio or seeding-time limit is met (qBittorrent's pause action), which
//!   is what lets the unchanged cleanup logic remove it.
//! - **Verification.** The engine checks each piece as it arrives, but trusts its fast-resume
//!   bitfield after a restart. Before a torrent is reported complete (and so before any
//!   import), every piece is checked once more against its hash from the files on disk.
//! - **Data.** Removal never deletes data in the engine. The app's journaled removal deletes
//!   exactly the tracked files, after its inode, size and symlink checks.

use crate::config::EmbeddedConfig;
use crate::fsutil;
use crate::paths;
use crate::prowlarr::Payload;
use crate::qbit::{AddRequest, Preferences, Properties, TorrentFile, TorrentInfo};
use crate::store::Store;
use crate::upstream::UpstreamError;
use librqbit::api::TorrentIdOrHash;
use librqbit::dht::{DhtPersistenceConfig, Id20};
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListenerMode,
    ListenerOptions, ManagedTorrent, Session, SessionOptions, SessionPersistenceConfig,
    TorrentStats, TorrentStatsState,
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::OnceCell;

pub const ENGINE: &str = "librqbit 9.1.0";

pub struct Embedded {
    cfg: EmbeddedConfig,
    store: Store,
    session: OnceCell<Arc<Session>>,
    /// Serialises observations with engine controls (pause, resume, removal, shutdown), so a
    /// counter reading always belongs to the live state it was taken from.
    ops: tokio::sync::Mutex<()>,
    seen: Mutex<HashMap<String, Seen>>,
    verifying: Arc<Mutex<HashSet<String>>>,
    /// Finished downloads whose files could not be read for their check, by hash.
    unread: Arc<Mutex<HashMap<String, Unread>>>,
    /// Running full piece checks, drained before the engine lock is released.
    checks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Full piece checks reading at once; the others wait, bound and still `checking`.
    check_slots: Arc<tokio::sync::Semaphore>,
    /// Tests hold this to keep spawned piece checks from running until they release it.
    #[cfg(test)]
    check_gate: Arc<tokio::sync::RwLock<()>>,
    /// The state directory's exclusive engine lock, held until the session has stopped.
    lock: Mutex<Option<std::fs::File>>,
    /// Whether the session bound dual-stack (IPv4 and IPv6); set once it has started.
    dual_stack: std::sync::OnceLock<bool>,
}

/// Where the engine listens: the configured address, or `[::]` with the same port when that
/// is `0.0.0.0` and IPv6 is usable (the listener then accepts both families).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ListenPlan {
    addr: SocketAddr,
    dual_stack: bool,
}

fn listen_plan(configured: SocketAddr, ipv6: bool) -> ListenPlan {
    match configured.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() && ipv6 => ListenPlan {
            addr: SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, configured.port())),
            dual_stack: true,
        },
        // A specific address stays exactly as configured; an IPv6 one keeps IPv6 on, as before.
        _ => ListenPlan {
            addr: configured,
            dual_stack: configured.is_ipv6(),
        },
    }
}

/// Whether this host can bind an IPv6 socket at all.
fn ipv6_available() -> bool {
    std::net::TcpListener::bind((std::net::Ipv6Addr::UNSPECIFIED, 0)).is_ok()
}

/// Identity of one engine live state. A weak reference keeps its allocation, so the address
/// cannot be reused by a later live state while it is remembered.
type LiveRef = std::sync::Weak<dyn std::any::Any + Send + Sync>;

/// One reading of a live state's own counters.
#[derive(Debug, Clone, Copy)]
struct Sample {
    uploaded: u64,
    fetched: u64,
    finished: bool,
    at: Instant,
}

/// The previous reading of a torrent in this process.
struct Seen {
    live: LiveRef,
    sample: Sample,
    /// Seeding milliseconds not yet recorded as a whole second.
    carry_ms: u64,
}

/// What a reading adds to the lifetime counters.
#[derive(Debug, PartialEq, Eq)]
struct Delta {
    uploaded: u64,
    fetched: u64,
    seeding_secs: u64,
    carry_ms: u64,
    consistent: bool,
}

/// One torrent's reading, to be recorded.
struct Reading {
    hash: String,
    delta: Delta,
    finished: bool,
}

/// The increments from `prev`, the previous reading of the same live state (with its carry),
/// to `cur`. A live state starts its counters at zero, so without a previous reading of it
/// everything it counted is new. Seeding time accrues only between two readings that both
/// saw the torrent complete.
fn delta(prev: Option<(&Sample, u64)>, cur: &Sample) -> Delta {
    let Some((p, carry)) = prev else {
        return Delta {
            uploaded: cur.uploaded,
            fetched: cur.fetched,
            seeding_secs: 0,
            carry_ms: 0,
            consistent: true,
        };
    };
    match (
        cur.uploaded.checked_sub(p.uploaded),
        cur.fetched.checked_sub(p.fetched),
    ) {
        (Some(uploaded), Some(fetched)) => {
            let seeding = if p.finished && cur.finished {
                cur.at.saturating_duration_since(p.at).as_millis() as u64
            } else {
                0
            };
            let ms = seeding + carry;
            Delta {
                uploaded,
                fetched,
                seeding_secs: ms / 1000,
                carry_ms: ms % 1000,
                consistent: true,
            }
        }
        // A live state's counters only grow: anything else is not trusted.
        _ => Delta {
            uploaded: 0,
            fetched: 0,
            seeding_secs: 0,
            carry_ms: 0,
            consistent: false,
        },
    }
}

/// This app's record of an engine torrent.
#[derive(Debug, Clone)]
struct Row {
    name: String,
    category: String,
    tags: String,
    save_path: String,
    output_folder: String,
    multi_file: bool,
    ratio_limit: f64,
    seeding_time_limit: i64,
    uploaded: i64,
    downloaded: i64,
    seeding_secs: i64,
    counters_valid: bool,
    removed: bool,
    verified: bool,
    verify_error: Option<String>,
    admitted: bool,
}

/// What a full piece check reads: piece length, the concatenated piece hashes, and the
/// files in torrent order (relative path, length, padding).
pub struct Layout {
    pub piece_length: u64,
    pub pieces: Vec<u8>,
    pub files: Vec<(PathBuf, u64, bool)>,
    /// Per file, whether it was selected for download (`None` = all of them). Only the
    /// pieces of selected files were fetched; the other files hold at most the edges of
    /// those pieces.
    pub selected: Option<Vec<bool>>,
}

impl Layout {
    pub fn of<B: AsRef<[u8]>>(info: &librqbit::ValidatedTorrentMetaV1Info<B>) -> Layout {
        Layout {
            piece_length: u64::from(info.info().piece_length),
            pieces: info.info().pieces.as_ref().to_vec(),
            files: info
                .iter_file_details()
                .map(|f| (f.filename.to_pathbuf(), f.len, f.attrs().padding))
                .collect(),
            selected: None,
        }
    }

    /// The layout of a torrent downloaded with `only_files` (`None` = all files).
    pub fn with_selection(mut self, only_files: Option<&[usize]>) -> Layout {
        self.selected = only_files.map(|o| (0..self.files.len()).map(|i| o.contains(&i)).collect());
        self
    }
}

/// Why a full piece check did not pass.
#[derive(Debug, PartialEq, Eq)]
pub enum CheckFailure {
    /// The files are not what the torrent says.
    Wrong(String),
    /// A file could not be read, which says nothing about its data (a drive that fails or went
    /// away). `missing`: it is not there at all.
    Unread { why: String, missing: bool },
}

impl CheckFailure {
    fn unread(rel: &Path, e: &std::io::Error) -> Self {
        let why = format!("{}: {}", rel.display(), e.kind());
        match e.kind() {
            // (a file that is too short holds less than the torrent says)
            std::io::ErrorKind::UnexpectedEof => CheckFailure::Wrong(why),
            kind => CheckFailure::Unread {
                why,
                missing: kind == std::io::ErrorKind::NotFound,
            },
        }
    }
}

impl From<String> for CheckFailure {
    fn from(why: String) -> Self {
        CheckFailure::Wrong(why)
    }
}

impl From<&str> for CheckFailure {
    fn from(why: &str) -> Self {
        CheckFailure::Wrong(why.into())
    }
}

/// A finished download whose files could not be read for its piece check.
struct Unread {
    why: String,
    missing: bool,
    tries: u32,
    /// When it is checked again: each try can read the whole download.
    again: Instant,
}

impl Unread {
    fn wait(missing: bool, tries: u32) -> std::time::Duration {
        // A missing file fails the download after `ERROR_GRACE`, so it is looked for more often
        // until then.
        let mins = if missing && tries < 6 {
            5
        } else {
            (5 << tries.min(4)).min(60)
        };
        std::time::Duration::from_secs(mins * 60)
    }
}

/// As `verify_pieces`, for a download of some files only: every piece that overlaps a
/// selected file is checked against its hash. Selected files must be regular files of their
/// exact length; a file that was not selected need only exist as a regular file (it is created
/// empty, and holds just the bytes of the pieces it shares with a selected neighbour).
fn verify_selected(root: &Path, layout: &Layout, selected: &[bool]) -> Result<(), CheckFailure> {
    use sha1::{Digest, Sha1};
    use std::io::{Seek, SeekFrom};
    let piece = layout.piece_length;
    if piece == 0 || !layout.pieces.len().is_multiple_of(20) {
        return Err("malformed piece table".into());
    }
    let mut spans: Vec<(u64, u64)> = Vec::with_capacity(layout.files.len());
    let mut total = 0u64;
    for (_, len, _) in &layout.files {
        spans.push((total, total + len));
        total += len;
    }
    let count = layout.pieces.len() / 20;
    if total.div_ceil(piece) != count as u64 {
        return Err("the files do not match the piece table".into());
    }
    let is_selected = |i: usize| selected.get(i).copied().unwrap_or(false);
    let mut needed = vec![false; count];
    for (i, (_, len, padding)) in layout.files.iter().enumerate() {
        if *padding || *len == 0 || !is_selected(i) {
            continue;
        }
        let (start, end) = spans[i];
        for n in needed
            .iter_mut()
            .take(((end - 1) / piece) as usize + 1)
            .skip((start / piece) as usize)
        {
            *n = true;
        }
    }
    let touches_needed = |i: usize| {
        let (start, end) = spans[i];
        end > start
            && (start / piece..=(end - 1) / piece).any(|p| needed.get(p as usize) == Some(&true))
    };
    for (i, (rel, len, padding)) in layout.files.iter().enumerate() {
        if *padding || !(is_selected(i) || touches_needed(i)) {
            continue;
        }
        let path = root.join(rel);
        paths::check_no_symlinks(root, &path)?;
        let meta = std::fs::symlink_metadata(&path).map_err(|e| CheckFailure::unread(rel, &e))?;
        if !meta.file_type().is_file() || (is_selected(i) && meta.len() != *len) {
            return Err(format!("{} is not a regular file of {len} bytes", rel.display()).into());
        }
    }
    let mut open: Option<(usize, std::fs::File)> = None;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 256 * 1024];
    for (index, _) in needed.iter().enumerate().filter(|(_, n)| **n) {
        let start = index as u64 * piece;
        let end = (start + piece).min(total);
        let mut pos = start;
        let mut f = spans.partition_point(|s| s.1 <= start);
        while pos < end {
            let (fs, fe) = spans[f];
            if fe <= pos {
                f += 1;
                continue;
            }
            let take = end.min(fe) - pos;
            let (rel, _, padding) = &layout.files[f];
            let mut file = if *padding {
                None
            } else {
                if open.as_ref().is_none_or(|(i, _)| *i != f) {
                    let file = std::fs::File::open(root.join(rel))
                        .map_err(|e| CheckFailure::unread(rel, &e))?;
                    open = Some((f, file));
                }
                let file = &mut open.as_mut().expect("opened").1;
                file.seek(SeekFrom::Start(pos - fs))
                    .map_err(|e| CheckFailure::unread(rel, &e))?;
                Some(file)
            };
            let mut left = take;
            while left > 0 {
                let want = (buf.len() as u64).min(left) as usize;
                match file.as_mut() {
                    Some(file) => file
                        .read_exact(&mut buf[..want])
                        .map_err(|e| CheckFailure::unread(rel, &e))?,
                    None => buf[..want].fill(0),
                }
                hasher.update(&buf[..want]);
                left -= want as u64;
            }
            pos += take;
            if pos >= fe {
                f += 1;
            }
        }
        let digest = hasher.finalize_reset();
        if digest.as_slice() != &layout.pieces[index * 20..index * 20 + 20] {
            return Err(format!("piece {index} does not match its hash").into());
        }
    }
    Ok(())
}

/// Checks every piece of the files below `root` against its hash. Each file must be a
/// regular file of exactly its length, reached without symlinks; padding entries are zeros.
pub fn verify_pieces(root: &Path, layout: &Layout) -> Result<(), CheckFailure> {
    use sha1::{Digest, Sha1};
    if let Some(selected) = &layout.selected {
        return verify_selected(root, layout, selected);
    }
    let piece = layout.piece_length;
    if piece == 0 || !layout.pieces.len().is_multiple_of(20) {
        return Err("malformed piece table".into());
    }
    let mut hasher = Sha1::new();
    let (mut filled, mut index) = (0u64, 0usize);
    let mut buf = vec![0u8; 256 * 1024];
    let finish = |hasher: &mut Sha1, index: &mut usize| -> Result<(), String> {
        let digest = hasher.finalize_reset();
        let expected = layout
            .pieces
            .get(*index * 20..*index * 20 + 20)
            .ok_or("more data than the piece table covers")?;
        if digest.as_slice() != expected {
            return Err(format!("piece {} does not match its hash", *index));
        }
        *index += 1;
        Ok(())
    };
    for (rel, len, padding) in &layout.files {
        let mut reader: Box<dyn Read> = if *padding {
            Box::new(std::io::repeat(0).take(*len))
        } else {
            let path = root.join(rel);
            paths::check_no_symlinks(root, &path)?;
            let meta =
                std::fs::symlink_metadata(&path).map_err(|e| CheckFailure::unread(rel, &e))?;
            if !meta.file_type().is_file() || meta.len() != *len {
                return Err(
                    format!("{} is not a regular file of {len} bytes", rel.display()).into(),
                );
            }
            Box::new(std::fs::File::open(&path).map_err(|e| CheckFailure::unread(rel, &e))?)
        };
        let mut remaining = *len;
        while remaining > 0 {
            let want = (buf.len() as u64).min(remaining).min(piece - filled) as usize;
            reader
                .read_exact(&mut buf[..want])
                .map_err(|e| CheckFailure::unread(rel, &e))?;
            hasher.update(&buf[..want]);
            filled += want as u64;
            remaining -= want as u64;
            if filled == piece {
                finish(&mut hasher, &mut index)?;
                filled = 0;
            }
        }
    }
    if filled > 0 {
        finish(&mut hasher, &mut index)?;
    }
    if index * 20 != layout.pieces.len() {
        return Err("the files are shorter than the piece table".into());
    }
    Ok(())
}

/// A torrent's metadata as the engine will lay it out, after validation.
#[derive(Debug)]
struct Inspected {
    hash: String,
    name: String,
    multi: bool,
    /// Paths relative to the output folder, as the engine writes them.
    files: Vec<PathBuf>,
    /// Each file's length.
    sizes: Vec<u64>,
}

fn now_s() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

fn unavailable(what: impl std::fmt::Display) -> UpstreamError {
    UpstreamError::Unavailable {
        reason: format!("embedded engine: {what}"),
    }
}

/// A librqbit failure, described by stage and error kind only. The engine's own messages can
/// carry tracker URLs (with passkeys), magnet links or peer addresses; none leaves here.
fn engine_failure(stage: &str, e: &anyhow::Error) -> UpstreamError {
    unavailable(format_args!("{stage} failed ({})", failure_kind(e)))
}

fn failure_kind(e: &anyhow::Error) -> String {
    match e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()) {
        Some(io) => format!("i/o: {:?}", io.kind()),
        None => "engine error".into(),
    }
}

fn io_failure(stage: &str, e: &std::io::Error) -> UpstreamError {
    unavailable(format_args!("{stage} failed (i/o: {:?})", e.kind()))
}

/// The record of one torrent.
fn read_row(c: &rusqlite::Connection, hash: &str) -> anyhow::Result<Option<Row>> {
    Ok(c.query_row(
        "SELECT name, category, tags, save_path, output_folder, multi_file, ratio_limit, seeding_time_limit, uploaded, downloaded, seeding_secs, counters_valid, removed_at IS NOT NULL, verified_at IS NOT NULL, verify_error, admitted_at IS NOT NULL FROM embedded_torrents WHERE info_hash = ?1",
        [hash],
        |r| {
            Ok(Row {
                name: r.get(0)?,
                category: r.get(1)?,
                tags: r.get(2)?,
                save_path: r.get(3)?,
                output_folder: r.get(4)?,
                multi_file: r.get(5)?,
                ratio_limit: r.get(6)?,
                seeding_time_limit: r.get(7)?,
                uploaded: r.get(8)?,
                downloaded: r.get(9)?,
                seeding_secs: r.get(10)?,
                counters_valid: r.get(11)?,
                removed: r.get(12)?,
                verified: r.get(13)?,
                verify_error: r.get(14)?,
                admitted: r.get(15)?,
            })
        },
    )
    .optional()?)
}

fn db_failure(e: anyhow::Error) -> UpstreamError {
    engine_failure("the state database", &e)
}

fn invalid(what: impl std::fmt::Display) -> UpstreamError {
    UpstreamError::BadResponse {
        reason: format!("invalid torrent for the embedded engine: {what}"),
    }
}

/// A torrent file as the client names it: `<torrent name>/<path>` in a multi-file torrent.
fn pack_name(torrent: &str, multi: bool, file: &Path) -> String {
    let rel = paths::rel_string(file).unwrap_or_else(|| file.to_string_lossy().into_owned());
    if multi {
        format!("{torrent}/{rel}")
    } else {
        rel
    }
}

fn id20(hash: &str) -> Option<Id20> {
    crate::torrent::is_info_hash(hash)
        .then(|| Id20::from_str(hash).ok())
        .flatten()
}

/// Parses and validates torrent bytes with the engine's own parser (so the names checked
/// are the names it writes): safe relative paths, a safe directory name for multi-file
/// torrents, and no symlink entries.
fn inspect(bytes: &[u8]) -> Result<Inspected, String> {
    let t = librqbit::torrent_from_bytes(bytes)
        .map_err(|_| "it is not a parseable .torrent (bencode)".to_string())?;
    let hash = t.info_hash.as_string();
    let info = t
        .info
        .data
        .validate()
        .map_err(|_| "the engine's metadata validation rejected it".to_string())?;
    let multi = info.info().files.is_some();
    let name = info.name().map(|n| n.into_owned()).unwrap_or_default();
    if multi && (paths::safe_rel(&name).is_none() || name.contains('/')) {
        return Err(format!("unsafe torrent name {name:?}"));
    }
    let mut files = vec![];
    let mut sizes = vec![];
    for f in info.iter_file_details() {
        if f.attrs().symlink {
            return Err("the torrent contains a symlink entry".into());
        }
        let rel = f.filename.to_pathbuf();
        if paths::rel_string(&rel)
            .and_then(|r| paths::safe_rel(&r))
            .is_none()
        {
            return Err(format!("unsafe file name {:?}", rel.to_string_lossy()));
        }
        files.push(rel);
        sizes.push(f.len);
    }
    Ok(Inspected {
        hash,
        name,
        multi,
        files,
        sizes,
    })
}

/// The download directory and every ancestor that exists must be real directories, so that
/// confinement below it means what it says.
fn real_directories(path: &Path) -> Result<(), UpstreamError> {
    download_dir_problem(path).map_or(Ok(()), |p| Err(unavailable(p)))
}

/// Why the engine would refuse `path` as its download directory at start (a symbolic link,
/// or a file, in it), if it would. The setup page checks this before recording the folder.
pub fn download_dir_problem(path: &Path) -> Option<String> {
    let mut p = PathBuf::new();
    for c in path.components() {
        p.push(c);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                return Some(format!(
                    "{} is a symbolic link; embedded.download_dir must be a real path without symlinks",
                    p.display()
                ));
            }
            Ok(m) if !m.is_dir() => {
                return Some(format!("{} is not a directory", p.display()));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    None
}

/// Takes the exclusive engine lock of a state's session directory (non-blocking).
fn lock_session(dir: &Path) -> Result<std::fs::File, UpstreamError> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).truncate(false).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let f = o
        .open(dir.join("engine.lock"))
        .map_err(|e| io_failure("opening the engine lock", &e))?;
    // flock(LOCK_EX | LOCK_NB) on Unix, LockFileEx on Windows.
    if f.try_lock().is_err() {
        return Err(unavailable(
            "another engine already runs on this state directory; one state directory has one embedded engine",
        ));
    }
    Ok(f)
}

/// Issues and binds the token of a new full piece check: only a completed, unverified,
/// active record is bound. Removal, re-adding and a new engine session clear it.
async fn bind_check(store: &Store, hash: &str) -> Option<String> {
    let token = fsutil::random_hex(12).ok()?;
    let (h, t) = (hash.to_string(), token.clone());
    let bound = store
        .with(move |c| {
            Ok(c.execute(
                "UPDATE embedded_torrents SET verify_token = ?2 WHERE info_hash = ?1 AND completed_at IS NOT NULL AND verified_at IS NULL AND verify_error IS NULL AND removed_at IS NULL",
                params![h, t],
            )?)
        })
        .await
        .ok()?;
    (bound == 1).then_some(token)
}

/// Records a check's result only while its token is still the record's. Returns whether it
/// was recorded.
async fn finish_check(store: &Store, hash: &str, token: &str, result: Result<(), String>) -> bool {
    let (h, t) = (hash.to_string(), token.to_string());
    store
        .with(move |c| {
            let n = match result {
                Ok(()) => c.execute(
                    "UPDATE embedded_torrents SET verified_at = ?3, verify_error = NULL, updated_at = ?3 WHERE info_hash = ?1 AND verify_token = ?2 AND removed_at IS NULL",
                    params![h, t, now_s()],
                )?,
                Err(e) => c.execute(
                    "UPDATE embedded_torrents SET verify_error = ?3, updated_at = ?4 WHERE info_hash = ?1 AND verify_token = ?2 AND removed_at IS NULL",
                    params![h, t, e, now_s()],
                )?,
            };
            Ok(n == 1)
        })
        .await
        .unwrap_or(false)
}

/// Whether `token` is still the record's check, so its result would be recorded.
async fn check_is_current(store: &Store, hash: &str, token: &str) -> bool {
    let (h, t) = (hash.to_string(), token.to_string());
    store
        .with(move |c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM embedded_torrents WHERE info_hash = ?1 AND verify_token = ?2 AND removed_at IS NULL)",
                params![h, t],
                |r| r.get::<_, bool>(0),
            )?)
        })
        .await
        .unwrap_or(false)
}

/// The effective limit: `>= 0` own, `-2` the configured global one, `-1` none.
fn effective<T: Copy + PartialOrd + Default>(own: T, global: Option<T>, minus_two: T) -> Option<T> {
    if own >= T::default() {
        Some(own)
    } else if own == minus_two {
        global
    } else {
        None
    }
}

/// Whether the limit `new` lets a torrent seed for longer than `old`; `None` is no limit.
fn higher<T: PartialOrd>(new: Option<T>, old: Option<T>) -> bool {
    match (new, old) {
        (None, old) => old.is_some(),
        (Some(new), Some(old)) => new > old,
        (Some(_), None) => false,
    }
}

impl Embedded {
    pub fn new(cfg: EmbeddedConfig, store: Store) -> Self {
        Embedded {
            cfg,
            store,
            session: OnceCell::new(),
            ops: tokio::sync::Mutex::new(()),
            seen: Mutex::new(HashMap::new()),
            verifying: Arc::new(Mutex::new(HashSet::new())),
            unread: Arc::default(),
            checks: Mutex::new(vec![]),
            check_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            #[cfg(test)]
            check_gate: Arc::default(),
            lock: Mutex::new(None),
            dual_stack: std::sync::OnceLock::new(),
        }
    }

    pub fn save_path(&self) -> &str {
        &self.cfg.save_path
    }

    pub fn started(&self) -> bool {
        self.session.initialized()
    }

    /// Starts the session (once): listeners, persistence and fast-resume under the state
    /// directory, and every persisted torrent resumed after the checks below. DHT, local
    /// discovery and UPnP only as configured (UPnP on unless `upnp = false`).
    pub async fn start(&self) -> Result<Arc<Session>, UpstreamError> {
        self.session.get_or_try_init(|| self.open()).await.cloned()
    }

    async fn open(&self) -> Result<Arc<Session>, UpstreamError> {
        let c = &self.cfg;
        fsutil::ensure_private_dir(&c.session_dir)
            .map_err(|e| engine_failure("preparing the engine state", &e))?;
        // One engine per state directory, held until this engine has stopped.
        let lock = lock_session(&c.session_dir)?;
        self.bind_download_dir().await?;
        let persistence = c.session_dir.join("session");
        fsutil::ensure_private_dir(&persistence)
            .map_err(|e| engine_failure("preparing the engine state", &e))?;
        real_directories(&c.download_dir)?;
        std::fs::create_dir_all(&c.download_dir)
            .map_err(|e| io_failure("creating the download directory", &e))?;
        self.check_persisted(&persistence).await?;
        self.reset_pending_verification().await?;
        // Dual-stack when the configured address is 0.0.0.0 and this host has IPv6; a host
        // without it starts on IPv4 as before.
        let plan = listen_plan(c.listen, ipv6_available());
        let session = {
            let dht = c.dht.then(|| DhtSessionConfig {
                bootstrap_addrs: None,
                port: None,
                persistence: Some(DhtPersistenceConfig {
                    dump_interval: Some(std::time::Duration::from_secs(30 * 60)),
                    config_filename: Some(c.session_dir.join("dht.json")),
                }),
            });
            let opts = SessionOptions {
                dht,
                disable_trackers: !c.trackers,
                fastresume: true,
                persistence: Some(SessionPersistenceConfig::Json {
                    folder: Some(persistence),
                }),
                listen: Some(ListenerOptions {
                    mode: ListenerMode::TcpAndUtp,
                    listen_addr: plan.addr,
                    enable_upnp_port_forwarding: c.upnp,
                    ipv4_only: !plan.dual_stack,
                    // librqbit-utp's defaults allow 128 streams of 1 MiB each way.
                    utp_opts: Some(librqbit_utp::SocketOpts {
                        vsock_rx_bufsize_bytes: NonZeroUsize::new(256 * 1024),
                        vsock_tx_bufsize_bytes_max: NonZeroUsize::new(256 * 1024),
                        max_live_vsocks: NonZeroUsize::new(64),
                        ..Default::default()
                    }),
                    max_pending_incoming_handshake_checks: 64,
                    ..Default::default()
                }),
                ratelimits: LimitsConfig {
                    upload_bps: c.upload_bps,
                    download_bps: c.download_bps,
                },
                peer_limit: Some(c.peer_limit),
                concurrent_init_limit: Some(1),
                disable_local_service_discovery: !c.local_discovery,
                ipv4_only: !plan.dual_stack,
                ..Default::default()
            };
            Session::new_with_opts(c.download_dir.clone(), opts)
                .await
                .map_err(|e| engine_failure("starting the engine session", &e))?
        };
        let _ = self.dual_stack.set(plan.dual_stack);
        if let Err(e) = self.after_restore(&session).await {
            // Nothing is left running when startup fails.
            session.stop().await;
            return Err(e);
        }
        *self.lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(lock);
        Ok(session)
    }

    /// A torrent the engine restored from its own persistence was created there without
    /// overwriting anything (or resumed by an admitted record), so its record is admitted.
    async fn after_restore(&self, session: &Arc<Session>) -> Result<(), UpstreamError> {
        let restored: Vec<String> = session.with_torrents(|it| {
            it.map(|(_, t)| t.info_hash().as_string())
                .collect::<Vec<_>>()
        });
        self.store
            .with(move |c| {
                let now = now_s();
                for h in &restored {
                    c.execute(
                        "UPDATE embedded_torrents SET admitted_at = COALESCE(admitted_at, ?2) WHERE info_hash = ?1 AND removed_at IS NULL",
                        params![h, now],
                    )?;
                }
                Ok(())
            })
            .await
            .map_err(db_failure)?;
        self.reattach_initial_peers(session).await
    }

    /// A completed download not yet imported is checked again in every engine session: its
    /// files could have changed while the engine was stopped, and the engine's fast-resume
    /// samples only a few pieces. Imported downloads keep their check (the library has the
    /// data), and transfer counters are untouched.
    async fn reset_pending_verification(&self) -> Result<(), UpstreamError> {
        self.store
            .with(|c| {
                c.execute(
                    "UPDATE embedded_torrents SET verified_at = NULL, verify_token = NULL, updated_at = ?1
                     WHERE removed_at IS NULL AND (verified_at IS NOT NULL OR verify_token IS NOT NULL)
                       AND info_hash NOT IN (SELECT info_hash FROM grabs WHERE state = 'imported')",
                    [now_s()],
                )?;
                Ok(())
            })
            .await
            .map_err(db_failure)
    }

    /// The engine's persisted torrents resume at the paths they were added with. A state is
    /// therefore bound to its first download directory; a different one is refused before
    /// anything resumes.
    async fn bind_download_dir(&self) -> Result<(), UpstreamError> {
        let dir = self.cfg.save_path.clone();
        let bound = self
            .store
            .with(move |c| {
                let bound: Option<String> = c
                    .query_row(
                        "SELECT value FROM meta WHERE key = 'embedded_download_dir'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                if bound.is_none() {
                    c.execute(
                        "INSERT INTO meta (key, value) VALUES ('embedded_download_dir', ?1)",
                        [&dir],
                    )?;
                }
                Ok(bound)
            })
            .await
            .map_err(db_failure)?;
        match bound {
            Some(b) if b != self.cfg.save_path => Err(unavailable(format_args!(
                "embedded.download_dir changed from {b} to {}; the engine's torrents would resume at the old paths. Restore the original directory or use a fresh state directory",
                self.cfg.save_path
            ))),
            _ => Ok(()),
        }
    }

    /// The engine resumes its persisted torrents at their recorded folders as soon as the
    /// session starts. Each one must be a torrent this app recorded, not removed, at exactly
    /// the folder it recorded, below the download directory and reached without symlinks;
    /// otherwise nothing starts.
    async fn check_persisted(&self, persistence: &Path) -> Result<(), UpstreamError> {
        let file = persistence.join("session.json");
        if std::fs::symlink_metadata(&file).is_err() {
            return Ok(());
        }
        let refuse = |why: &str| {
            unavailable(format_args!(
                "{why}; nothing is restored (each persisted torrent must be one this app recorded, at its recorded folder below the download directory, without symlinks)"
            ))
        };
        let bytes = fsutil::read_bounded(&file, 64 * 1024 * 1024)
            .map_err(|_| refuse("the engine's session.json cannot be read"))?;
        let v: Value = serde_json::from_slice(&bytes)
            .map_err(|_| refuse("the engine's session.json is not valid JSON"))?;
        let Some(torrents) = v.get("torrents").and_then(Value::as_object) else {
            return Err(refuse("the engine's session.json has no torrent table"));
        };
        let rows: HashMap<String, (String, bool)> = self
            .store
            .with(|c| {
                let mut stmt = c.prepare(
                    "SELECT info_hash, output_folder, removed_at IS NOT NULL FROM embedded_torrents",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
                    .collect::<rusqlite::Result<HashMap<_, _>>>()?;
                Ok(rows)
            })
            .await
            .map_err(db_failure)?;
        let root = &self.cfg.download_dir;
        for t in torrents.values() {
            let hash = t["info_hash"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            let out = t["output_folder"].as_str().unwrap_or_default();
            let recorded = matches!(rows.get(&hash), Some((o, false)) if o == out);
            let confined = Path::new(out).starts_with(root)
                && paths::check_no_symlinks(root, Path::new(out)).is_ok();
            if !recorded || !confined {
                return Err(refuse(
                    "a persisted engine torrent is not where this app recorded it",
                ));
            }
        }
        Ok(())
    }

    /// Torrents restored from the engine's persistence keep no `initial_peers` (librqbit
    /// 9.0.1 does not persist them, nor can peers be added to a running torrent). With
    /// explicit peers configured, every incomplete torrent this app recorded is re-added at
    /// the same place with them; the engine then re-checks its existing data piece by piece.
    async fn reattach_initial_peers(&self, session: &Arc<Session>) -> Result<(), UpstreamError> {
        if self.cfg.initial_peers.is_empty() {
            return Ok(());
        }
        let incomplete: HashSet<String> = self
            .store
            .with(|c| {
                let mut stmt = c.prepare(
                    "SELECT info_hash FROM embedded_torrents WHERE completed_at IS NULL AND removed_at IS NULL",
                )?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<HashSet<_>>>()?;
                Ok(rows)
            })
            .await
            .map_err(db_failure)?;
        let restored: Vec<Arc<ManagedTorrent>> = session.with_torrents(|it| {
            it.map(|(_, t)| t.clone())
                .filter(|t| incomplete.contains(&t.info_hash().as_string()))
                .collect()
        });
        let stage = "re-adding a restored torrent with its explicit peers";
        for t in restored {
            let bytes = t
                .with_metadata(|m| m.torrent_bytes.clone())
                .map_err(|e| engine_failure(stage, &e))?;
            let output = t.output_folder().to_string_lossy().to_string();
            let paused = t.is_paused();
            let only_files = t.only_files();
            session
                .delete(TorrentIdOrHash::Hash(t.info_hash()), false)
                .await
                .map_err(|e| engine_failure(stage, &e))?;
            session
                .add_torrent(
                    AddTorrent::from_bytes(bytes),
                    Some(AddTorrentOptions {
                        paused,
                        output_folder: Some(output),
                        overwrite: true,
                        initial_peers: Some(self.cfg.initial_peers.clone()),
                        // The engine does not keep the file selection across a delete; it
                        // is re-applied from the torrent it just had.
                        only_files,
                        ..Default::default()
                    }),
                )
                .await
                .map_err(|e| engine_failure(stage, &e))?;
        }
        Ok(())
    }

    /// The running session, once started.
    pub fn session(&self) -> Option<&Arc<Session>> {
        self.session.get()
    }

    /// The bound BitTorrent listen address once started (the actual port when configured 0).
    pub fn listen_addr(&self) -> Option<SocketAddr> {
        self.session.get().and_then(|s| s.listen_addr())
    }

    /// Records the counters of every torrent, stops the session (persistence flushed;
    /// torrents resume on the next start), lets running piece checks finish, and only then
    /// releases the state directory's engine lock.
    pub async fn shutdown(&self) {
        let Some(session) = self.session.get() else {
            return;
        };
        // Checks still waiting for a slot give up; only the ones already reading are waited for.
        self.check_slots.close();
        {
            let _ops = self.ops.lock().await;
            let handles: Vec<(String, Arc<ManagedTorrent>)> = session.with_torrents(|it| {
                it.map(|(_, t)| (t.info_hash().as_string(), t.clone()))
                    .collect()
            });
            let _ = self.observe(session, handles).await;
            session.stop().await;
        }
        let checks = std::mem::take(&mut *self.checks.lock().unwrap_or_else(|e| e.into_inner()));
        for c in checks {
            let _ = c.await;
        }
        self.lock.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// Engine status for diagnostics: configuration and aggregates of the engine's own
    /// state. Read-only (no counter is recorded); no paths, hashes or peer addresses.
    pub fn status(&self) -> Value {
        let c = &self.cfg;
        let mut v = json!({
            "backend": "embedded",
            "engine": ENGINE,
            "transport": "tcp+utp",
            "ipv6": self.dual_stack.get().copied().unwrap_or(false),
            "trackers": c.trackers,
            "dht": c.dht,
            "local_discovery": c.local_discovery,
            "upnp": c.upnp,
            "upnp_mapping": if c.upnp {
                "TCP, the listen port only; asked of the router every 30 s with a 60 s lease (librqbit 9.0.1 reports no mapping result)"
            } else {
                "off"
            },
            "pex": "on for public torrents (not configurable in librqbit 9.0.1); never for private torrents",
            "initial_peers": c.initial_peers.len(),
            "max_active_downloads": c.max_active_downloads,
            "share_limits_without_indexer_goal": { "ratio": c.ratio_limit, "seeding_time_minutes": c.seeding_time_limit_minutes },
        });
        match self.session.get() {
            None => v["status"] = json!("not_started"),
            Some(s) => {
                v["status"] = json!("running");
                v["listen"] = json!(s.listen_addr().map(|a| a.to_string()));
                // Outgoing connections since the engine started, by transport.
                // Counts only: attempts, successes and errors per address family.
                let cs = s.stats_snapshot().connections;
                v["connections"] = json!({
                    "tcp": serde_json::to_value(&cs.tcp).unwrap_or(Value::Null),
                    "utp": serde_json::to_value(&cs.utp).unwrap_or(Value::Null),
                });
                let mut n = [0u64; 6];
                let (mut peers, mut down, mut up) = (0u64, 0u64, 0u64);
                let all: Vec<Arc<ManagedTorrent>> =
                    s.with_torrents(|it| it.map(|(_, t)| t.clone()).collect());
                {
                    for t in &all {
                        let st = t.stats();
                        let slot = match st.state {
                            TorrentStatsState::Initializing { .. } => 0,
                            TorrentStatsState::Live if st.finished => 2,
                            TorrentStatsState::Live => 1,
                            TorrentStatsState::Paused => 3,
                            TorrentStatsState::Error => 4,
                        };
                        n[slot] += 1;
                        n[5] += u64::from(st.finished);
                        if let Some(l) = &st.live {
                            peers += u64::from(l.snapshot.peer_stats.live);
                            down += l.download_speed.as_bytes();
                            up += l.upload_speed.as_bytes();
                        }
                    }
                }
                v["torrents"] = json!(n[..5].iter().sum::<u64>());
                v["engine_states"] = json!({
                    "checking": n[0], "downloading": n[1], "seeding": n[2], "paused": n[3], "error": n[4], "complete": n[5],
                });
                v["live_peers"] = json!(peers);
                v["download_bytes_per_sec"] = json!(down);
                v["upload_bytes_per_sec"] = json!(up);
            }
        }
        v
    }

    async fn row(&self, hash: &str) -> Result<Option<Row>, UpstreamError> {
        let h = hash.to_string();
        self.store
            .with(move |c| read_row(c, &h))
            .await
            .map_err(db_failure)
    }

    fn handle(&self, session: &Session, hash: &str) -> Option<Arc<ManagedTorrent>> {
        session.get(TorrentIdOrHash::Hash(id20(hash)?))
    }

    /// Adds a torrent: `.torrent` bytes, or a magnet whose metadata is first fetched from
    /// peers without writing anything. Returns `Ok(true)` once the engine manages it.
    pub async fn add(&self, req: &AddRequest) -> Result<bool, UpstreamError> {
        let session = self.start().await?;
        let peers = (!self.cfg.initial_peers.is_empty()).then(|| self.cfg.initial_peers.clone());
        let bytes = match &req.payload {
            Payload::Torrent(b) => b.clone().into(),
            Payload::Magnet(m) => {
                if crate::torrent::magnet_hash(m).is_err() {
                    return Err(invalid("malformed magnet link"));
                }
                let opts = AddTorrentOptions {
                    list_only: true,
                    initial_peers: peers.clone(),
                    ..Default::default()
                };
                let reached = || {
                    let c = session.stats_snapshot().connections;
                    [c.tcp, c.utp, c.socks]
                        .iter()
                        .map(|f| f.v4.successes + f.v6.successes)
                        .sum::<u64>()
                };
                let before = reached();
                // The engine checks the metadata a peer sent inside this call, and some malformed
                // metadata makes it panic (a piece length of 0 divides by zero) before Arr can
                // see it. The fetch runs in its own task, so such a panic fails this release
                // instead of unwinding through the caller (the worker). The task is aborted when
                // the wait ends first.
                let (s, url) = (session.clone(), m.clone());
                let mut fetch = tokio::spawn(async move {
                    s.add_torrent(AddTorrent::from_url(url), Some(opts)).await
                });
                let waited = tokio::time::timeout(self.cfg.metadata_timeout, &mut fetch).await;
                fetch.abort();
                let waited = match waited {
                    Ok(Err(e)) if e.is_panic() => {
                        return Err(invalid(
                            "the metadata a peer sent for the magnet is malformed",
                        ));
                    }
                    Ok(Err(_)) => {
                        return Err(unavailable("the magnet metadata fetch was stopped"));
                    }
                    Ok(Ok(r)) => Ok(r),
                    Err(e) => Err(e),
                };
                match waited {
                    // Only a wait in which the engine reached some peer says the magnet is
                    // dead; without one the network may be down, which is no release's fault.
                    Err(_) if reached() > before => {
                        return Err(crate::upstream::no_metadata(
                            self.cfg.metadata_timeout.as_secs(),
                        ));
                    }
                    Err(_) => {
                        return Err(unavailable(format_args!(
                            "magnet metadata did not arrive within {} s and no peer could be reached",
                            self.cfg.metadata_timeout.as_secs()
                        )));
                    }
                    Ok(Err(e)) => return Err(engine_failure("fetching magnet metadata", &e)),
                    Ok(Ok(AddTorrentResponse::ListOnly(l))) => l.torrent_bytes,
                    // Already managed by hash: reconciliation decides whether it is ours.
                    Ok(Ok(_)) => return Ok(true),
                }
            }
        };
        // Fetching metadata writes nothing and can wait minutes, so the operations lock is
        // taken only once the metadata is in hand: pausing, resuming and removing other
        // torrents are not held up behind a magnet that is still looking for peers.
        let _ops = self.ops.lock().await;
        let t = inspect(&bytes).map_err(invalid)?;
        if let Payload::Magnet(m) = &req.payload
            && crate::torrent::magnet_hash(m).ok().as_deref() != Some(t.hash.as_str())
        {
            return Err(invalid(
                "the metadata does not match the magnet's info-hash",
            ));
        }
        if req.save_path.trim_end_matches('/') != self.cfg.save_path {
            return Err(invalid(
                "the grab's save path is not the embedded download directory",
            ));
        }
        // A season pack grabbed for some of its episodes: only those files are fetched. The
        // names are matched exactly as the import matches them.
        let only_files = match &req.select {
            Some(sel) => {
                let names: Vec<(String, u64)> = t
                    .files
                    .iter()
                    .zip(&t.sizes)
                    .map(|(f, len)| (pack_name(&t.name, t.multi, f), *len))
                    .collect();
                crate::ingest::pack_plan(&names, sel.series, &sel.targets, &sel.known, &sel.titles)
                    .map_err(invalid)?
                    .only
            }
            None => None,
        };
        // Already managed by the engine (a replayed or retried add): its record keeps its
        // counters and verification and the observation of its live state stays, so the
        // replay counts nothing again; it is only confirmed admitted, as at a restore.
        // Reconciliation by hash decides whether it is ours.
        if let Some(h) = self.handle(&session, &t.hash) {
            // A pack grabbed again for other episodes: their files are selected as well.
            if req.select.is_some() {
                self.widen_selection(&session, &h, &t.hash, &only_files)
                    .await?;
            }
            let hash = t.hash.clone();
            self.store
                .with(move |c| {
                    c.execute(
                        "UPDATE embedded_torrents SET admitted_at = COALESCE(admitted_at, ?2) WHERE info_hash = ?1 AND removed_at IS NULL",
                        params![hash, now_s()],
                    )?;
                    Ok(())
                })
                .await
                .map_err(db_failure)?;
            return Ok(true);
        }
        let output = if t.multi {
            self.cfg.download_dir.join(&t.name)
        } else {
            self.cfg.download_dir.clone()
        };
        let output_s = output.to_string_lossy().to_string();
        // Nothing is written through a symlink: every existing component from the download
        // directory to the output folder and to each file must be a real directory or file.
        for f in std::iter::once(output.clone()).chain(t.files.iter().map(|f| output.join(f))) {
            paths::check_no_symlinks(&self.cfg.download_dir, &f)
                .map_err(crate::upstream::files_in_the_way)?;
        }
        // Admission. Existing files may be resumed only by an admitted, active record of this
        // torrent at the same place: one whose files the engine itself created. A record that
        // never passed admission (for example left by a crash before the engine opened its
        // files) proves nothing, so any existing file at the destination is refused.
        let row = self.row(&t.hash).await?;
        let trusted = row
            .as_ref()
            .is_some_and(|r| r.admitted && !r.removed && r.output_folder == output_s);
        if !trusted
            && let Some(f) = t
                .files
                .iter()
                .find(|f| std::fs::symlink_metadata(output.join(f)).is_ok())
        {
            return Err(crate::upstream::files_in_the_way(format_args!(
                "{} already exists at the destination and was not created by this app's engine",
                f.display()
            )));
        }
        // The record, before the engine sees the torrent. The same active transfer keeps its
        // counters; a record released earlier starts a new lifecycle (counters, completion,
        // share-limit stop and admission reset).
        let (hash, name, category, tags) = (
            t.hash.clone(),
            t.name.clone(),
            req.category.clone(),
            req.tags.clone(),
        );
        let (save, out, multi) = (self.cfg.save_path.clone(), output_s.clone(), t.multi);
        let ratio = req.ratio_limit.unwrap_or(-2.0);
        let minutes = req.seeding_time_limit_minutes.unwrap_or(-2);
        self.store
            .with(move |c| {
                c.execute(
                    "INSERT INTO embedded_torrents (info_hash, name, category, tags, save_path, output_folder, multi_file, ratio_limit, seeding_time_limit, added_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)
                     ON CONFLICT (info_hash) DO UPDATE SET name = excluded.name, category = excluded.category, tags = excluded.tags,
                       save_path = excluded.save_path, output_folder = excluded.output_folder, multi_file = excluded.multi_file,
                       ratio_limit = excluded.ratio_limit, seeding_time_limit = excluded.seeding_time_limit,
                       verified_at = NULL, verify_error = NULL, verify_token = NULL,
                       uploaded = CASE WHEN removed_at IS NULL THEN uploaded ELSE 0 END,
                       downloaded = CASE WHEN removed_at IS NULL THEN downloaded ELSE 0 END,
                       seeding_secs = CASE WHEN removed_at IS NULL THEN seeding_secs ELSE 0 END,
                       counters_valid = CASE WHEN removed_at IS NULL THEN counters_valid ELSE 1 END,
                       completed_at = CASE WHEN removed_at IS NULL THEN completed_at ELSE NULL END,
                       stopped_at_limit = CASE WHEN removed_at IS NULL THEN stopped_at_limit ELSE NULL END,
                       admitted_at = CASE WHEN removed_at IS NULL AND output_folder = excluded.output_folder THEN admitted_at ELSE NULL END,
                       added_at = CASE WHEN removed_at IS NULL THEN added_at ELSE excluded.added_at END,
                       removed_at = NULL, updated_at = excluded.updated_at",
                    params![hash, name, category, tags, save, out, multi, ratio, minutes, now_s()],
                )?;
                Ok(())
            })
            .await
            .map_err(db_failure)?;
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&t.hash);
        self.forget_unread(&t.hash);
        let opts = AddTorrentOptions {
            paused: req.paused,
            output_folder: Some(output_s),
            overwrite: trusted,
            initial_peers: peers,
            only_files,
            ..Default::default()
        };
        let answer = session
            .add_torrent(AddTorrent::from_bytes(bytes), Some(opts))
            .await;
        let hash = t.hash.clone();
        match answer {
            Ok(AddTorrentResponse::Added(..) | AddTorrentResponse::AlreadyManaged(..)) => {
                self.store
                    .with(move |c| {
                        c.execute(
                            "UPDATE embedded_torrents SET admitted_at = COALESCE(admitted_at, ?2) WHERE info_hash = ?1",
                            params![hash, now_s()],
                        )?;
                        Ok(())
                    })
                    .await
                    .map_err(db_failure)?;
                Ok(true)
            }
            Ok(AddTorrentResponse::ListOnly(_)) => Err(unavailable("unexpected list-only answer")),
            Err(e) => {
                if !trusted {
                    let _ = self
                        .store
                        .with(move |c| {
                            c.execute(
                                "DELETE FROM embedded_torrents WHERE info_hash = ?1",
                                [hash],
                            )?;
                            Ok(())
                        })
                        .await;
                    // What the engine made before it stopped would be in the way of the next
                    // try. None of these files was there before, and an empty one holds nothing.
                    for f in t.files.iter().map(|f| output.join(f)) {
                        if std::fs::symlink_metadata(&f).is_ok_and(|m| m.is_file() && m.len() == 0)
                        {
                            let _ = std::fs::remove_file(&f);
                        }
                    }
                }
                use std::io::ErrorKind as K;
                let io = e.chain().find_map(|c| c.downcast_ref::<std::io::Error>());
                Err(match io.map(std::io::Error::kind) {
                    Some(K::AlreadyExists) => {
                        crate::upstream::files_in_the_way("a file is already at the destination")
                    }
                    // (a name this drive cannot hold is the torrent's own)
                    None | Some(K::InvalidInput | K::InvalidFilename) => {
                        invalid(format_args!("the engine refused it ({})", failure_kind(&e)))
                    }
                    // The drive's fault, not the torrent's: tried again.
                    Some(_) => engine_failure("adding the torrent", &e),
                })
            }
        }
    }

    /// A season pack that is already in the engine, grabbed (again) for `sel`'s episodes: the
    /// same file mapping as a fresh add, so a grab with no file in the pack is refused
    /// (`invalid`) and nothing of the torrent is touched, and otherwise the files of its
    /// episodes are selected besides those already selected. Returns the episodes the pack has
    /// no file for. A torrent that is not ours or not in the engine: nothing to do.
    pub async fn settle_selection(
        &self,
        hash: &str,
        sel: &crate::qbit::FileSelection,
    ) -> Result<Vec<crate::ids::MediaId>, UpstreamError> {
        let session = self.start().await?;
        let hash = hash.to_ascii_lowercase();
        let _ops = self.ops.lock().await;
        let (Some(h), Some(row)) = (self.handle(&session, &hash), self.row(&hash).await?) else {
            return Ok(vec![]);
        };
        let infos = h
            .with_metadata(|m| {
                m.file_infos
                    .iter()
                    .map(|f| (f.relative_filename.clone(), f.len))
                    .collect::<Vec<_>>()
            })
            .map_err(|e| engine_failure("reading the torrent's metadata", &e))?;
        let names: Vec<(String, u64)> = infos
            .iter()
            .map(|(f, len)| (pack_name(&row.name, row.multi_file, f), *len))
            .collect();
        let plan =
            crate::ingest::pack_plan(&names, sel.series, &sel.targets, &sel.known, &sel.titles)
                .map_err(invalid)?;
        self.widen_selection(&session, &h, &hash, &plan.only)
            .await?;
        Ok(plan.missing)
    }

    /// Adds the files `only` wants (`None` = all) to the torrent's selection, leaving every
    /// file already selected as it is. A selection that grows has files still to fetch and
    /// check, so the completed check is run again; a torrent the share limit stopped goes on.
    async fn widen_selection(
        &self,
        session: &Arc<Session>,
        h: &Arc<ManagedTorrent>,
        hash: &str,
        only: &Option<Vec<usize>>,
    ) -> Result<(), UpstreamError> {
        let Some(current) = h.only_files() else {
            return Ok(());
        };
        let count = h
            .with_metadata(|m| m.file_infos.len())
            .map_err(|e| engine_failure("reading the torrent's metadata", &e))?;
        let mut union: std::collections::HashSet<usize> = current.iter().copied().collect();
        match only {
            Some(more) => union.extend(more.iter().copied()),
            None => union.extend(0..count),
        }
        if union.len() == current.len() {
            return Ok(());
        }
        session
            .update_only_files(h, &union)
            .await
            .map_err(|e| engine_failure("selecting more files", &e))?;
        let hs = hash.to_string();
        let was_stopped: bool = self
            .store
            .with(move |c| {
                let stopped: bool = c.query_row(
                    "SELECT stopped_at_limit IS NOT NULL FROM embedded_torrents WHERE info_hash = ?1",
                    [&hs],
                    |r| r.get(0),
                )?;
                c.execute(
                    "UPDATE embedded_torrents SET verified_at = NULL, verify_error = NULL, verify_token = NULL, completed_at = NULL, stopped_at_limit = NULL, updated_at = ?2 WHERE info_hash = ?1",
                    params![hs, now_s()],
                )?;
                Ok(stopped)
            })
            .await
            .map_err(db_failure)?;
        self.forget_unread(hash);
        if was_stopped && h.is_paused() {
            session
                .unpause(h)
                .await
                .map_err(|e| engine_failure("resuming", &e))?;
        }
        Ok(())
    }

    /// The torrent serves (also) a grab with this seed goal: its limits are raised to it, and
    /// one that stopped at a lower limit goes on.
    pub async fn raise_limits(
        &self,
        hash: &str,
        ratio: Option<f64>,
        minutes: Option<i64>,
    ) -> Result<(), UpstreamError> {
        let hs = hash.to_ascii_lowercase();
        let (ratio, minutes) = (ratio.unwrap_or(-2.0), minutes.unwrap_or(-2));
        let (any_ratio, any_minutes) = (self.cfg.ratio_limit, self.cfg.seeding_time_limit_minutes);
        // (not between the reading of its limits and its stop at them)
        let ops = self.ops.lock().await;
        let stopped: Option<bool> = self
            .store
            .with(move |c| {
                let Some((own_ratio, own_minutes, stopped)) = c
                    .query_row(
                        "SELECT ratio_limit, seeding_time_limit, stopped_at_limit IS NOT NULL FROM embedded_torrents WHERE info_hash = ?1",
                        [&hs],
                        |r| Ok((r.get::<_, f64>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?)),
                    )
                    .optional()?
                else {
                    return Ok(None);
                };
                // (compared as they apply: -2 stands for the configured limit)
                let more_ratio = higher(
                    effective(ratio, any_ratio, -2.0),
                    effective(own_ratio, any_ratio, -2.0),
                );
                let more_minutes = higher(
                    effective(minutes, any_minutes, -2),
                    effective(own_minutes, any_minutes, -2),
                );
                if !more_ratio && !more_minutes {
                    return Ok(None);
                }
                c.execute(
                    "UPDATE embedded_torrents SET ratio_limit = ?2, seeding_time_limit = ?3, stopped_at_limit = NULL WHERE info_hash = ?1",
                    params![
                        hs,
                        if more_ratio { ratio } else { own_ratio },
                        if more_minutes { minutes } else { own_minutes }
                    ],
                )?;
                Ok(Some(stopped))
            })
            .await
            .map_err(db_failure)?;
        drop(ops);
        if stopped == Some(true) {
            self.resume(hash).await?;
        }
        Ok(())
    }

    /// Engine state and this app's records for the given hashes (absent hashes are omitted).
    pub async fn info(&self, hashes: &[String]) -> Result<Vec<TorrentInfo>, UpstreamError> {
        let session = self.start().await?;
        let _ops = self.ops.lock().await;
        // Once each: two grabs can share a torrent, and one reading must not stop it twice.
        let mut asked = HashSet::new();
        let torrents = hashes
            .iter()
            .map(|hash| hash.to_ascii_lowercase())
            .filter(|hash| asked.insert(hash.clone()))
            .filter_map(|hash| self.handle(&session, &hash).map(|h| (hash, h)))
            .collect();
        self.observe(&session, torrents).await
    }

    /// Observes every complete torrent that is seeding, so that its share limit holds also when
    /// no download is waiting to be cleaned up after it (clean-up off, or a download that was
    /// kept). An engine that has not started is left so.
    pub async fn enforce_share_limits(&self) -> Result<(), UpstreamError> {
        let Some(session) = self.session.get() else {
            return Ok(());
        };
        let _ops = self.ops.lock().await;
        let all: Vec<Arc<ManagedTorrent>> =
            session.with_torrents(|it| it.map(|(_, t)| t.clone()).collect());
        let seeding = all
            .into_iter()
            .filter(|h| {
                let stats = h.stats();
                stats.finished && matches!(stats.state, TorrentStatsState::Live)
            })
            .map(|h| (h.info_hash().as_string(), h))
            .collect();
        self.observe(session, seeding).await?;
        Ok(())
    }

    /// One observation of each torrent (callers hold `ops`): counters recorded from one reading
    /// of one live state, all in one commit, then the share limits enforced and the client
    /// views built.
    async fn observe(
        &self,
        session: &Arc<Session>,
        torrents: Vec<(String, Arc<ManagedTorrent>)>,
    ) -> Result<Vec<TorrentInfo>, UpstreamError> {
        let (readings, stats): (Vec<Reading>, Vec<TorrentStats>) = torrents
            .iter()
            .map(|(hash, h)| self.read_counters(hash, h))
            .unzip();
        let rows = self.record_counters(readings).await?;
        // One that fails does not keep the rest from their share limits.
        let mut out = vec![];
        for (((hash, h), stats), row) in torrents.iter().zip(stats).zip(rows) {
            out.push(self.settle(session, hash, h, &stats, row).await);
        }
        out.into_iter().collect()
    }

    /// One reading of the torrent's live state, and what it adds to the lifetime counters.
    fn read_counters(&self, hash: &str, h: &ManagedTorrent) -> (Reading, TorrentStats) {
        let stats = h.stats();
        // The counters come from this owned live state only, never paired with another one.
        let live = h.live();
        let now = Instant::now();
        let d = {
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            match &live {
                Some(l) => {
                    let s = l.stats_snapshot();
                    let cur = Sample {
                        uploaded: s.uploaded_bytes,
                        fetched: s.fetched_bytes,
                        finished: l.get_hns().is_some_and(|x| x.finished()),
                        at: now,
                    };
                    let any: Arc<dyn std::any::Any + Send + Sync> = l.clone();
                    let id = Arc::downgrade(&any);
                    let prev = seen
                        .get(hash)
                        .filter(|p| p.live.ptr_eq(&id))
                        .map(|p| (&p.sample, p.carry_ms));
                    let d = delta(prev, &cur);
                    seen.insert(
                        hash.to_string(),
                        Seen {
                            live: id,
                            sample: cur,
                            carry_ms: d.carry_ms,
                        },
                    );
                    d
                }
                None => {
                    seen.remove(hash);
                    delta(
                        None,
                        &Sample {
                            uploaded: 0,
                            fetched: 0,
                            finished: false,
                            at: now,
                        },
                    )
                }
            }
        };
        let reading = Reading {
            hash: hash.to_string(),
            delta: d,
            finished: stats.finished,
        };
        (reading, stats)
    }

    /// What follows from a recorded reading: the full piece check started, the share limit
    /// enforced, the client view built.
    async fn settle(
        &self,
        session: &Arc<Session>,
        hash: &str,
        h: &Arc<ManagedTorrent>,
        stats: &TorrentStats,
        row: Option<Row>,
    ) -> Result<TorrentInfo, UpstreamError> {
        if let Some(r) = &row
            && stats.finished
            && !r.verified
            && r.verify_error.is_none()
        {
            self.verify_later(hash, h, &r.output_folder).await;
        }
        let paused_by_limit = match &row {
            Some(r) if self.limit_reached(r, stats) => {
                session
                    .pause(h)
                    .await
                    .map_err(|e| engine_failure("pausing at the share limit", &e))?;
                let hs = hash.to_string();
                let _ = self
                    .store
                    .with(move |c| {
                        c.execute(
                            "UPDATE embedded_torrents SET stopped_at_limit = ?2, updated_at = ?2 WHERE info_hash = ?1",
                            params![hs, now_s()],
                        )?;
                        Ok(())
                    })
                    .await;
                self.seen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(hash);
                true
            }
            _ => false,
        };
        Ok(self.client_view(hash, h, stats, row.as_ref(), paused_by_limit))
    }

    fn forget_unread(&self, hash: &str) {
        self.unread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(hash);
    }

    /// Why a finished download is not complete yet, when its files could not be read for the
    /// piece check. The check runs again after a while.
    pub fn check_trouble(&self, hash: &str) -> Option<String> {
        let unread = self.unread.lock().unwrap_or_else(|e| e.into_inner());
        unread.get(&hash.to_ascii_lowercase()).map(|u| {
            format!(
                "the finished download could not be read to check it ({}); Arr tries again in a while",
                u.why
            )
        })
    }

    /// Starts the one full piece check of a completed torrent (one at a time per torrent;
    /// callers hold `ops`). Its token is issued and bound to the record here, before anything
    /// runs, so a check never binds itself later to a different lifecycle; the spawned task
    /// only reads the pieces and records its result if its token is still the record's.
    async fn verify_later(&self, hash: &str, h: &ManagedTorrent, output_folder: &str) {
        if self
            .verifying
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(hash)
        {
            return;
        }
        if self
            .unread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(hash)
            .is_some_and(|u| Instant::now() < u.again)
        {
            return;
        }
        let Ok(layout) = h.with_metadata(|m| Layout::of(&m.info)) else {
            return;
        };
        let layout = layout.with_selection(h.only_files().as_deref());
        let Some(token) = bind_check(&self.store, hash).await else {
            return;
        };
        self.verifying
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(hash.to_string());
        let (store, set, unread, hash, root, slots) = (
            self.store.clone(),
            self.verifying.clone(),
            self.unread.clone(),
            hash.to_string(),
            PathBuf::from(output_folder),
            self.check_slots.clone(),
        );
        #[cfg(test)]
        let gate = self.check_gate.clone();
        let handle = tokio::spawn(async move {
            #[cfg(test)]
            let _gate = gate.read().await;
            // Closed at shutdown: a check still waiting then records nothing, and the next
            // start checks again. One whose token went stale while it waited reads nothing.
            if let Ok(_slot) = slots.acquire_owned().await
                && check_is_current(&store, &hash, &token).await
            {
                let result = tokio::task::spawn_blocking(move || verify_pieces(&root, &layout))
                    .await
                    .unwrap_or_else(|_| {
                        Err(CheckFailure::Unread {
                            why: "the check did not finish".into(),
                            missing: false,
                        })
                    });
                let result = match result {
                    Ok(()) => Some(Ok(())),
                    Err(CheckFailure::Wrong(why)) => Some(Err(why)),
                    // Nothing is recorded against the download: it is checked again later.
                    Err(CheckFailure::Unread { why, missing }) => {
                        if check_is_current(&store, &hash, &token).await {
                            tracing::warn!(
                                "a finished download could not be read to check it ({why}); it is checked again later"
                            );
                            let mut unread = unread.lock().unwrap_or_else(|e| e.into_inner());
                            let tries = unread.get(&hash).map_or(0, |u| u.tries + 1);
                            let again = Instant::now() + Unread::wait(missing, tries);
                            unread.insert(
                                hash.clone(),
                                Unread {
                                    why,
                                    missing,
                                    tries,
                                    again,
                                },
                            );
                        }
                        None
                    }
                };
                if let Some(result) = result {
                    // (before the result, so that no download is seen complete with its trouble)
                    unread
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&hash);
                    finish_check(&store, &hash, &token, result).await;
                }
            }
            set.lock().unwrap_or_else(|e| e.into_inner()).remove(&hash);
        });
        let mut checks = self.checks.lock().unwrap_or_else(|e| e.into_inner());
        checks.retain(|c| !c.is_finished());
        checks.push(handle);
    }

    /// Adds the readings to the torrents' records in one commit, and returns the records.
    async fn record_counters(
        &self,
        readings: Vec<Reading>,
    ) -> Result<Vec<Option<Row>>, UpstreamError> {
        let n = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        self.store
            .with(move |c| {
                let now = now_s();
                let tx = c.transaction()?;
                let mut rows = vec![];
                for r in &readings {
                    let d = &r.delta;
                    tx.execute(
                        "UPDATE embedded_torrents SET uploaded = uploaded + ?2, downloaded = downloaded + ?3, seeding_secs = seeding_secs + ?4,
                           counters_valid = counters_valid AND ?5, completed_at = CASE WHEN ?6 THEN COALESCE(completed_at, ?7) ELSE completed_at END,
                           updated_at = ?7 WHERE info_hash = ?1 AND (?2 > 0 OR ?3 > 0 OR ?4 > 0 OR NOT ?5 OR (?6 AND completed_at IS NULL))",
                        params![r.hash, n(d.uploaded), n(d.fetched), n(d.seeding_secs), d.consistent, r.finished, now],
                    )?;
                    rows.push(read_row(&tx, &r.hash)?);
                }
                tx.commit()?;
                Ok(rows)
            })
            .await
            .map_err(db_failure)
    }

    fn ratio(r: &Row, stats: &TorrentStats) -> Option<f64> {
        // Never above a full download's ratio: the denominator is at least the content size.
        let denom = (r.downloaded.max(0) as u64).max(stats.total_bytes);
        (r.counters_valid && denom > 0).then(|| r.uploaded.max(0) as f64 / denom as f64)
    }

    fn limit_reached(&self, r: &Row, stats: &TorrentStats) -> bool {
        if !stats.finished || !matches!(stats.state, TorrentStatsState::Live) || !r.counters_valid {
            return false;
        }
        let ratio = effective(r.ratio_limit, self.cfg.ratio_limit, -2.0);
        let minutes = effective(
            r.seeding_time_limit,
            self.cfg.seeding_time_limit_minutes,
            -2,
        );
        let ratio_met = ratio
            .zip(Self::ratio(r, stats))
            .is_some_and(|(l, v)| v >= l);
        let time_met = minutes.is_some_and(|m| r.seeding_secs >= m.saturating_mul(60));
        ratio_met || time_met
    }

    fn client_view(
        &self,
        hash: &str,
        h: &ManagedTorrent,
        stats: &TorrentStats,
        row: Option<&Row>,
        paused_by_limit: bool,
    ) -> TorrentInfo {
        let total = stats.total_bytes;
        let have = stats.progress_bytes.min(total);
        let finished = stats.finished;
        let live = stats.live.as_ref();
        let dl = live.map(|l| l.download_speed.as_bytes()).unwrap_or(0);
        let peers = live.map(|l| l.snapshot.peer_stats.live).unwrap_or(0);
        // The qBittorrent state vocabulary, from the engine's real state.
        let unverified = finished && row.is_some_and(|r| !r.verified);
        let state = match stats.state {
            TorrentStatsState::Initializing { .. } => "checkingDL",
            TorrentStatsState::Error => "error",
            _ if row.is_some_and(|r| r.verify_error.is_some()) => "error",
            _ if unverified
                && self
                    .unread
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(hash)
                    .is_some_and(|u| u.missing) =>
            {
                "missingFiles"
            }
            _ if unverified => "checkingUP",
            _ if paused_by_limit => "pausedUP",
            TorrentStatsState::Paused if finished => "pausedUP",
            TorrentStatsState::Paused => "pausedDL",
            TorrentStatsState::Live if finished => "uploading",
            TorrentStatsState::Live if peers == 0 && dl == 0 => "stalledDL",
            TorrentStatsState::Live => "downloading",
        };
        let progress = if total > 0 {
            have as f64 / total as f64
        } else {
            0.0
        };
        let left = total - have;
        let name = row
            .map(|r| r.name.clone())
            .or_else(|| h.name())
            .unwrap_or_default();
        let save_path = row
            .map(|r| r.save_path.clone())
            .unwrap_or_else(|| self.cfg.save_path.clone());
        let content_path = row.map(|r| {
            if r.multi_file {
                r.output_folder.clone()
            } else {
                format!("{}/{}", r.save_path, r.name)
            }
        });
        let valid = row.filter(|r| r.counters_valid && !r.removed);
        let ratio_limit = row.map(|r| r.ratio_limit);
        let time_limit = row.map(|r| r.seeding_time_limit);
        TorrentInfo {
            hash: hash.to_string(),
            name,
            category: row.map(|r| r.category.clone()).unwrap_or_default(),
            tags: row.map(|r| r.tags.clone()).unwrap_or_default(),
            state: state.into(),
            progress,
            size: total as i64,
            amount_left: left as i64,
            save_path,
            dlspeed: dl as i64,
            eta: if finished {
                0
            } else if dl > 0 {
                (left / dl) as i64
            } else {
                8_640_000
            },
            content_path,
            ratio: valid.and_then(|r| Self::ratio(r, stats)),
            ratio_limit,
            max_ratio: ratio_limit
                .map(|l| effective(l, self.cfg.ratio_limit, -2.0).unwrap_or(-1.0)),
            seeding_time: valid.map(|r| r.seeding_secs),
            seeding_time_limit: time_limit,
            max_seeding_time: time_limit
                .map(|l| effective(l, self.cfg.seeding_time_limit_minutes, -2).unwrap_or(-1)),
            downloaded: valid.map(|r| r.downloaded),
            uploaded: valid.map(|r| r.uploaded),
        }
    }

    /// The torrent's files, named relative to the save path as qBittorrent names them
    /// (`<name>/<path>` for multi-file torrents). Padding entries are not content.
    pub async fn files(&self, hash: &str) -> Result<Option<Vec<TorrentFile>>, UpstreamError> {
        let session = self.start().await?;
        let hash = hash.to_ascii_lowercase();
        let Some(h) = self.handle(&session, &hash) else {
            return Ok(None);
        };
        let Some(row) = self.row(&hash).await? else {
            return Ok(None);
        };
        let stats = h.stats();
        let only = h.only_files();
        let infos = h
            .with_metadata(|m| m.file_infos.clone())
            .map_err(|e| engine_failure("reading the torrent's metadata", &e))?;
        let mut out = vec![];
        for (i, f) in infos.iter().enumerate() {
            if f.attrs.padding {
                continue;
            }
            let rel = paths::rel_string(&f.relative_filename)
                .unwrap_or_else(|| f.relative_filename.to_string_lossy().into_owned());
            let name = if row.multi_file {
                format!("{}/{rel}", row.name)
            } else {
                rel
            };
            let have = stats.file_progress.get(i).copied().unwrap_or(0);
            out.push(TorrentFile {
                index: Some(i as i64),
                name,
                size: f.len as i64,
                progress: if f.len == 0 {
                    1.0
                } else {
                    have.min(f.len) as f64 / f.len as f64
                },
                priority: i64::from(only.as_ref().is_none_or(|o| o.contains(&i))),
            });
        }
        Ok(Some(out))
    }

    async fn our_handle(
        &self,
        hash: &str,
    ) -> Result<(Arc<Session>, Arc<ManagedTorrent>), UpstreamError> {
        let session = self.start().await?;
        let h = self
            .handle(&session, &hash.to_ascii_lowercase())
            .ok_or_else(|| unavailable("no such torrent"))?;
        Ok((session, h))
    }

    pub async fn pause(&self, hash: &str) -> Result<(), UpstreamError> {
        let (session, h) = self.our_handle(hash).await?;
        let _ops = self.ops.lock().await;
        // Record what the live state counted before pausing ends it.
        self.observe(&session, vec![(hash.to_ascii_lowercase(), h.clone())])
            .await?;
        if h.is_paused() {
            return Ok(());
        }
        session
            .pause(&h)
            .await
            .map_err(|e| engine_failure("pausing", &e))?;
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&hash.to_ascii_lowercase());
        Ok(())
    }

    pub async fn resume(&self, hash: &str) -> Result<(), UpstreamError> {
        let (session, h) = self.our_handle(hash).await?;
        let _ops = self.ops.lock().await;
        if !h.is_paused() {
            return Ok(());
        }
        session
            .unpause(&h)
            .await
            .map_err(|e| engine_failure("resuming", &e))
    }

    /// Removes the torrent from the engine. Data is never deleted here, whatever
    /// `delete_files` says: the app's journaled removal deletes exactly the tracked files.
    pub async fn delete(&self, hash: &str, _delete_files: bool) -> Result<(), UpstreamError> {
        let hash = hash.to_ascii_lowercase();
        let session = self.start().await?;
        let _ops = self.ops.lock().await;
        let Some(h) = self.handle(&session, &hash) else {
            return Ok(());
        };
        self.observe(&session, vec![(hash.clone(), h.clone())])
            .await?;
        session
            .delete(TorrentIdOrHash::Hash(h.info_hash()), false)
            .await
            .map_err(|e| engine_failure("removing", &e))?;
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&hash);
        self.forget_unread(&hash);
        let hs = hash.clone();
        self.store
            .with(move |c| {
                c.execute(
                    "UPDATE embedded_torrents SET removed_at = ?2, verify_token = NULL, updated_at = ?2 WHERE info_hash = ?1",
                    params![hs, now_s()],
                )?;
                Ok(())
            })
            .await
            .map_err(db_failure)
    }

    pub async fn set_category(&self, hash: &str, category: &str) -> Result<(), UpstreamError> {
        let (h, cat) = (hash.to_ascii_lowercase(), category.to_string());
        self.store
            .with(move |c| {
                c.execute(
                    "UPDATE embedded_torrents SET category = ?2, updated_at = ?3 WHERE info_hash = ?1",
                    params![h, cat, now_s()],
                )?;
                Ok(())
            })
            .await
            .map_err(db_failure)
    }

    /// The configured share limits, in qBittorrent's global-preference shape.
    pub fn preferences(&self) -> Preferences {
        Preferences {
            max_ratio_enabled: Some(self.cfg.ratio_limit.is_some()),
            max_ratio: self.cfg.ratio_limit,
            max_seeding_time_enabled: Some(self.cfg.seeding_time_limit_minutes.is_some()),
            max_seeding_time: self.cfg.seeding_time_limit_minutes,
        }
    }

    pub async fn properties(&self, hash: &str) -> Result<Option<Properties>, UpstreamError> {
        let t = self.info(&[hash.to_string()]).await?;
        Ok(t.into_iter().next().map(|t| Properties {
            share_ratio: t.ratio,
            seeding_time: t.seeding_time,
            total_downloaded: t.downloaded,
            total_uploaded: t.uploaded,
            save_path: Some(t.save_path),
        }))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_engine_label_names_the_pinned_librqbit() {
        let version = super::ENGINE
            .strip_prefix("librqbit ")
            .expect("a librqbit label");
        let pin = format!("librqbit = {{ version = \"={version}\"");
        assert!(
            include_str!("../Cargo.toml").contains(&pin),
            "ENGINE says {version}, but Cargo.toml pins another librqbit"
        );
    }

    use super::*;

    #[test]
    fn listen_plan_goes_dual_stack_only_for_the_unspecified_ipv4_address() {
        let a = |t: &str| t.parse::<SocketAddr>().unwrap();
        let dual = listen_plan(a("0.0.0.0:50413"), true);
        assert_eq!((dual.addr, dual.dual_stack), (a("[::]:50413"), true));
        // No IPv6 on the host: as configured.
        let v4 = listen_plan(a("0.0.0.0:50413"), false);
        assert_eq!((v4.addr, v4.dual_stack), (a("0.0.0.0:50413"), false));
        // A specific address stays as given.
        for t in ["127.0.0.1:0", "192.168.1.5:6881"] {
            let p = listen_plan(a(t), true);
            assert_eq!((p.addr, p.dual_stack), (a(t), false), "{t}");
        }
        // An address configured as IPv6 is untouched (IPv6 stays on, as before).
        let p = listen_plan(a("[::]:6881"), false);
        assert_eq!((p.addr, p.dual_stack), (a("[::]:6881"), true));
    }
    use std::time::Duration;

    /// The check, with what it says as text.
    fn verify_pieces(root: &Path, layout: &Layout) -> Result<(), String> {
        super::verify_pieces(root, layout).map_err(|e| match e {
            CheckFailure::Wrong(why) | CheckFailure::Unread { why, .. } => why,
        })
    }

    #[cfg(unix)]
    fn layout(torrent: &[u8]) -> Layout {
        let t = librqbit::torrent_from_bytes(torrent).unwrap();
        Layout::of(&t.info.data.validate().unwrap())
    }

    #[cfg(unix)] // makes symlinks
    #[test]
    fn the_piece_check_accepts_exact_data_and_rejects_any_difference() {
        // Files spanning several pieces and a piece boundary between files.
        let a: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..9_000u32).map(|i| (i % 13) as u8).collect();
        let files = vec![
            ("Show S01/a.mkv".to_string(), a),
            ("Show S01/b.mkv".to_string(), b),
        ];
        let t = crate::fixture::build_torrent("Show S01", &files);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Show S01");
        std::fs::create_dir_all(root.join("Show S01")).unwrap();
        let l = layout(&t.torrent);
        let write = |name: &str, bytes: &[u8]| std::fs::write(root.join(name), bytes).unwrap();
        // The engine writes multi-file content below output_folder without the torrent name.
        for (rel, _, _) in &l.files {
            let src = &files
                .iter()
                .find(|(p, _)| p.ends_with(&*rel.to_string_lossy()))
                .unwrap()
                .1;
            write(&rel.to_string_lossy(), src);
        }
        verify_pieces(&root, &l).unwrap();
        // One flipped byte.
        let mut bad = files[0].1.clone();
        bad[20_000] ^= 1;
        write(&l.files[0].0.to_string_lossy(), &bad);
        assert!(
            verify_pieces(&root, &l)
                .unwrap_err()
                .contains("does not match")
        );
        // A longer file, even with an intact prefix.
        let mut longer = files[0].1.clone();
        longer.push(0);
        write(&l.files[0].0.to_string_lossy(), &longer);
        assert!(verify_pieces(&root, &l).unwrap_err().contains("bytes"));
        // A missing file.
        std::fs::remove_file(root.join(&l.files[0].0)).unwrap();
        assert!(verify_pieces(&root, &l).is_err());
        // A symlink in place of the file, even to the right bytes.
        let elsewhere = tmp.path().join("copy.mkv");
        std::fs::write(&elsewhere, &files[0].1).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join(&l.files[0].0)).unwrap();
        assert!(verify_pieces(&root, &l).is_err());
    }

    #[test]
    fn the_piece_check_of_a_selection_reads_only_the_pieces_of_selected_files() {
        use sha1::{Digest, Sha1};
        // Pieces larger than the read buffer; a selected file ending mid-piece before padding,
        // and a selected file sharing its first piece with an unselected neighbour.
        let piece = 300_000u64;
        let a: Vec<u8> = (0..450_000u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..700_000u32).map(|i| (i % 239) as u8).collect();
        let c: Vec<u8> = (0..250_000u32).map(|i| (i % 233) as u8).collect();
        let data: Vec<u8> = [&a[..], &[0; 150_000], &b, &c].concat();
        let pieces: Vec<u8> = data
            .chunks(piece as usize)
            .flat_map(|p| Sha1::digest(p).to_vec())
            .collect();
        let l = Layout {
            piece_length: piece,
            pieces,
            files: vec![
                ("a.mkv".into(), 450_000, false),
                (".pad/150000".into(), 150_000, true),
                ("b.mkv".into(), 700_000, false),
                ("c.mkv".into(), 250_000, false),
            ],
            selected: Some(vec![true, false, false, true]),
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let write = |name: &str, bytes: &[u8]| std::fs::write(root.join(name), bytes).unwrap();
        // The unselected file holds only the edge of the piece it shares with c.
        let mut edge = vec![0u8; b.len()];
        edge[600_000..].copy_from_slice(&b[600_000..]);
        write("a.mkv", &a);
        write("b.mkv", &edge);
        write("c.mkv", &c);
        verify_pieces(root, &l).unwrap();
        // A corrupt byte where a selected file ends mid-piece, before the padding.
        let mut bad = a.clone();
        bad[449_999] ^= 1;
        write("a.mkv", &bad);
        assert_eq!(
            verify_pieces(root, &l).unwrap_err(),
            "piece 1 does not match its hash"
        );
        write("a.mkv", &a);
        // A corrupt byte in the shared edge, and one in the selected file's last piece.
        let mut bad = edge.clone();
        bad[650_000] ^= 1;
        write("b.mkv", &bad);
        assert_eq!(
            verify_pieces(root, &l).unwrap_err(),
            "piece 4 does not match its hash"
        );
        write("b.mkv", &edge);
        let mut bad = c.clone();
        bad[249_999] ^= 1;
        write("c.mkv", &bad);
        assert_eq!(
            verify_pieces(root, &l).unwrap_err(),
            "piece 5 does not match its hash"
        );
        write("c.mkv", &c);
        // Bytes of pieces no selected file overlaps are not read.
        let mut other = edge.clone();
        other[10] ^= 1;
        write("b.mkv", &other);
        verify_pieces(root, &l).unwrap();
        // A selected file of the wrong length, and a missing neighbour sharing a needed piece.
        write("c.mkv", &c[1..]);
        assert!(verify_pieces(root, &l).unwrap_err().contains("bytes"));
        write("c.mkv", &c);
        std::fs::remove_file(root.join("b.mkv")).unwrap();
        assert!(verify_pieces(root, &l).is_err());
        // A neighbour shorter than the shared edge.
        write("b.mkv", &edge[..640_000]);
        assert!(verify_pieces(root, &l).unwrap_err().contains("b.mkv"));
    }

    #[test]
    fn readings_add_only_what_one_live_state_counted() {
        let t0 = Instant::now();
        let s = |uploaded, fetched, finished, ms| Sample {
            uploaded,
            fetched,
            finished,
            at: t0 + std::time::Duration::from_millis(ms),
        };
        // A live state not read before: everything it counted is new.
        assert_eq!(
            delta(None, &s(100, 50, true, 0)),
            Delta {
                uploaded: 100,
                fetched: 50,
                seeding_secs: 0,
                carry_ms: 0,
                consistent: true
            }
        );
        // The same live state: only its growth; seeding time adds up across sub-second
        // readings through the carry.
        let (a, b, c) = (
            s(100, 50, true, 0),
            s(130, 50, true, 600),
            s(130, 50, true, 1200),
        );
        let d1 = delta(Some((&a, 0)), &b);
        assert_eq!((d1.uploaded, d1.seeding_secs, d1.carry_ms), (30, 0, 600));
        let d2 = delta(Some((&b, d1.carry_ms)), &c);
        assert_eq!((d2.uploaded, d2.seeding_secs, d2.carry_ms), (0, 1, 200));
        // No seeding time unless both readings saw it complete.
        assert_eq!(
            delta(Some((&s(0, 0, false, 0), 0)), &s(0, 10, true, 5000)).seeding_secs,
            0
        );
        // A counter that went backwards is not trusted, and adds nothing.
        let d = delta(Some((&b, 0)), &s(10, 50, true, 2000));
        assert!(!d.consistent && d.uploaded == 0);
    }

    #[test]
    fn engine_failures_keep_only_stage_and_kind() {
        let canary = "CANARY-PASSKEY-41";
        let e = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
            .context(format!(
                "error announcing to http://tracker.example/{canary}/announce"
            ));
        let text = engine_failure("announcing", &e).describe();
        assert!(
            text.contains("announcing failed") && text.contains("ConnectionRefused"),
            "{text}"
        );
        assert!(
            !text.contains(canary) && !text.contains("tracker.example"),
            "{text}"
        );
        let opaque = anyhow::anyhow!("magnet:?xt=urn:btih:{canary}");
        assert!(
            !engine_failure("adding", &opaque)
                .describe()
                .contains(canary)
        );
    }

    #[test]
    fn unsafe_or_symlinked_torrents_are_refused_before_anything_is_written() {
        let ok = crate::fixture::build_torrent(
            "Film.2025.mkv",
            &[("Film.2025.mkv".into(), vec![1; 100])],
        );
        let i = inspect(&ok.torrent).unwrap();
        assert_eq!((i.hash.as_str(), i.multi), (ok.info_hash.as_str(), false));
        // Path traversal inside a multi-file torrent, and an unsafe directory name.
        let traversal = crate::fixture::build_torrent(
            "Pack",
            &[
                ("Pack/../../etc/x".into(), vec![1; 10]),
                ("Pack/b".into(), vec![2; 10]),
            ],
        );
        assert!(inspect(&traversal.torrent).is_err());
        let bad_name = crate::fixture::build_torrent(
            "..",
            &[("../a".into(), vec![1; 10]), ("../b".into(), vec![2; 10])],
        );
        assert!(inspect(&bad_name.torrent).is_err());
        // A BEP-47 symlink entry.
        let at = ok
            .torrent
            .windows(13)
            .position(|w| w == b"6:lengthi100e")
            .unwrap();
        let mut link = ok.torrent[..at].to_vec();
        link.extend_from_slice(b"4:attr1:l");
        link.extend_from_slice(&ok.torrent[at..]);
        assert!(inspect(&link).unwrap_err().contains("symlink"));
        assert!(inspect(b"not a torrent").is_err());
    }

    /// An engine over a fresh state directory, reached by nobody (no peers, trackers, DHT or
    /// local discovery).
    fn quiet_engine(root: &Path) -> (Embedded, Store, EmbeddedConfig) {
        let downloads = root.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let store = Store::open(&root.join("state.sqlite")).unwrap();
        let cfg = EmbeddedConfig {
            save_path: crate::paths::client_form(&downloads),
            download_dir: downloads,
            session_dir: root.join("embedded"),
            listen: "127.0.0.1:0".parse().unwrap(),
            trackers: false,
            dht: false,
            local_discovery: false,
            initial_peers: vec![],
            peer_limit: 50,
            upload_bps: None,
            download_bps: None,
            max_active_downloads: 3,
            ratio_limit: None,
            seeding_time_limit_minutes: None,
            metadata_timeout: Duration::from_secs(5),
            upnp: false,
            movie_category: None,
            tv_category: None,
        };
        (Embedded::new(cfg.clone(), store.clone()), store, cfg)
    }

    #[tokio::test]
    async fn readings_recorded_together_are_each_added_to_their_own_record() {
        let tmp = tempfile::tempdir().unwrap();
        let (e, store, _) = quiet_engine(tmp.path());
        store
            .blocking(|c| {
                for h in ["a", "b"] {
                    c.execute(
                        "INSERT INTO embedded_torrents (info_hash, name, category, tags, save_path, output_folder, multi_file, ratio_limit, seeding_time_limit, uploaded, added_at, updated_at)
                         VALUES (?1, ?1, 'c', 't', '/', '/', 0, -2.0, -2, 100, 'x', 'x')",
                        [h],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        let reading = |hash: &str, n: u64, consistent: bool| Reading {
            hash: hash.into(),
            delta: Delta {
                uploaded: n,
                fetched: 2 * n,
                seeding_secs: 3 * n,
                carry_ms: 0,
                consistent,
            },
            finished: false,
        };
        // A torrent without a record is left out of the sums, not of the answer.
        let readings = vec![
            reading("b", 5, true),
            reading("gone", 9, true),
            reading("a", 7, false),
        ];
        let rows = e.record_counters(readings).await.unwrap();
        let got: Vec<_> = rows
            .iter()
            .map(|r| {
                r.as_ref().map(|r| {
                    let sums = (r.uploaded, r.downloaded, r.seeding_secs);
                    (r.name.as_str(), sums, r.counters_valid)
                })
            })
            .collect();
        let want = [
            Some(("b", (105, 10, 15), true)),
            None,
            Some(("a", (107, 14, 21), false)),
        ];
        assert_eq!(got, want);
    }

    #[tokio::test]
    async fn a_torrent_that_cannot_be_stopped_does_not_keep_the_others_from_their_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let (e, store, cfg) = quiet_engine(tmp.path());
        let mut hashes = vec![];
        for name in ["One.2025.1080p.WEB-DL.mkv", "Two.2025.1080p.WEB-DL.mkv"] {
            let data: Vec<u8> = name.bytes().cycle().take(60_000).collect();
            let t = crate::fixture::build_torrent(name, &[(name.into(), data.clone())]);
            let (h, save) = (t.info_hash.clone(), cfg.save_path.clone());
            let out = cfg.download_dir.to_string_lossy().into_owned();
            store
                .blocking(|c| {
                    c.execute(
                        "INSERT INTO embedded_torrents (info_hash, name, category, tags, save_path, output_folder, multi_file, ratio_limit, seeding_time_limit, admitted_at, added_at, updated_at)
                         VALUES (?1, ?2, 'um-movies', 'unified-media', ?3, ?4, 0, -2.0, -2, 'x', 'x', 'x')",
                        params![h, name, save, out],
                    )?;
                    Ok(())
                })
                .unwrap();
            std::fs::write(cfg.download_dir.join(name), &data).unwrap();
            let req = AddRequest {
                payload: Payload::Torrent(t.torrent.clone()),
                save_path: cfg.save_path.clone(),
                category: "um-movies".into(),
                tags: "unified-media".into(),
                paused: false,
                ratio_limit: None,
                seeding_time_limit_minutes: None,
                sequential: false,
                first_last_piece: false,
                content_layout: None,
                select: None,
            };
            assert!(e.add(&req).await.unwrap());
            hashes.push(t.info_hash);
        }
        let started = Instant::now();
        while e
            .info(&hashes)
            .await
            .unwrap()
            .iter()
            .any(|t| t.state != "uploading")
        {
            assert!(started.elapsed() < Duration::from_secs(30), "never seeding");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        store
            .blocking(|c| {
                c.execute("UPDATE embedded_torrents SET seeding_time_limit = 0", [])?;
                Ok(())
            })
            .unwrap();
        // The first is read as running twice, so stopping it the second time fails.
        let session = e.session().unwrap().clone();
        let of = |h: &String| (h.clone(), e.handle(&session, h).unwrap());
        let (one, two) = (&hashes[0], &hashes[1]);
        let _ops = e.ops.lock().await;
        let seen = e.observe(&session, vec![of(one), of(one), of(two)]).await;
        let text = seen.unwrap_err().describe();
        assert!(text.contains("pausing at the share limit"), "{text}");
        assert!(
            of(two).1.is_paused(),
            "the next one still stops at its limit"
        );
    }

    /// `(verify_token, verified, verify_error)` of a record.
    fn check_of(store: &Store, hash: &str) -> (Option<String>, bool, Option<String>) {
        let h = hash.to_string();
        store
            .blocking(|c| {
                Ok(c.query_row(
                    "SELECT verify_token, verified_at IS NOT NULL, verify_error FROM embedded_torrents WHERE info_hash = ?1",
                    [h],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .unwrap()
    }

    #[tokio::test]
    async fn a_torrent_seeds_until_the_goals_of_all_its_downloads_are_met() {
        // (without configured limits: a torrent stops at either of its own, so it may keep only
        // a limit that both downloads have)
        let (two, one) = ((Some(2.0), None), (Some(1.0), Some(60)));
        for (first, second, want) in [
            (two, one, (2.0, -2)),
            (one, two, (2.0, -2)),
            (one, one, (1.0, 60)),
            (one, (None, None), (-2.0, -2)),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (e, store, _) = quiet_engine(tmp.path());
            store
                .blocking(move |c| {
                    c.execute(
                        "INSERT INTO embedded_torrents (info_hash, name, category, tags, save_path, output_folder, multi_file, ratio_limit, seeding_time_limit, admitted_at, added_at, updated_at)
                         VALUES ('aa', 'n', 'c', 't', 's', 'o', 0, ?1, ?2, 'x', 'x', 'x')",
                        params![first.0.unwrap_or(-2.0), first.1.unwrap_or(-2)],
                    )?;
                    Ok(())
                })
                .unwrap();
            e.raise_limits("aa", second.0, second.1).await.unwrap();
            let got: (f64, i64) = store
                .blocking(|c| {
                    Ok(c.query_row(
                        "SELECT ratio_limit, seeding_time_limit FROM embedded_torrents",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?)
                })
                .unwrap();
            assert_eq!(got, want, "{first:?} then {second:?}");
        }
    }

    #[tokio::test]
    async fn a_second_goal_never_lowers_the_configured_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let (_, store, mut cfg) = quiet_engine(tmp.path());
        cfg.ratio_limit = Some(2.0);
        cfg.seeding_time_limit_minutes = Some(60);
        let e = Embedded::new(cfg, store.clone());
        store
            .blocking(|c| {
                c.execute(
                    "INSERT INTO embedded_torrents (info_hash, name, category, tags, save_path, output_folder, multi_file, ratio_limit, seeding_time_limit, admitted_at, added_at, updated_at)
                     VALUES ('aa', 'n', 'c', 't', 's', 'o', 0, -2.0, -2, 'x', 'x', 'x')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        // (-2: the configured limit)
        for (ratio, minutes, want) in [
            (Some(1.0), Some(30), (-2.0, -2)),
            (Some(3.0), Some(30), (3.0, -2)),
            (None, Some(90), (3.0, 90)),
            (None, None, (3.0, 90)),
        ] {
            e.raise_limits("AA", ratio, minutes).await.unwrap();
            let got: (f64, i64) = store
                .blocking(|c| {
                    Ok(c.query_row(
                        "SELECT ratio_limit, seeding_time_limit FROM embedded_torrents",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?)
                })
                .unwrap();
            assert_eq!(got, want, "{ratio:?} {minutes:?}");
        }
        // A limit below the configured one gives way to a download that has none of its own.
        store
            .blocking(|c| {
                c.execute("UPDATE embedded_torrents SET ratio_limit = 1.0", [])?;
                Ok(())
            })
            .unwrap();
        e.raise_limits("aa", None, None).await.unwrap();
        let ratio: f64 = store
            .blocking(|c| {
                Ok(
                    c.query_row("SELECT ratio_limit FROM embedded_torrents", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(ratio, -2.0);
    }

    #[tokio::test]
    async fn a_check_is_bound_before_it_runs_and_a_superseded_one_records_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (e, store, cfg) = quiet_engine(tmp.path());
        let name = "Bound.Check.2025.1080p.WEB-DL.x264-UM.mkv";
        let data: Vec<u8> = (0..60_000u32).map(|i| (i % 241) as u8).collect();
        let t = crate::fixture::build_torrent(name, &[(name.into(), data.clone())]);
        let hash = t.info_hash.clone();
        // An admitted, active record of this torrent with its complete file in place, as the
        // engine itself left them: the engine finds every piece and the transfer completes.
        // The save path is client-style; the output folder is the real folder (they differ
        // on Windows: /C:/x and C:\x).
        let (h, save) = (hash.clone(), cfg.save_path.clone());
        let out = cfg.download_dir.to_string_lossy().into_owned();
        store
            .blocking(|c| {
                c.execute(
                    "INSERT INTO embedded_torrents (info_hash, name, category, tags, save_path, output_folder, multi_file, ratio_limit, seeding_time_limit, admitted_at, added_at, updated_at)
                     VALUES (?1, ?2, 'um-movies', 'unified-media', ?3, ?4, 0, -2.0, -2, 'x', 'x', 'x')",
                    params![h, name, save, out],
                )?;
                Ok(())
            })
            .unwrap();
        std::fs::write(cfg.download_dir.join(name), &data).unwrap();
        let mut req = AddRequest {
            payload: Payload::Torrent(t.torrent.clone()),
            save_path: cfg.save_path.clone(),
            category: "um-movies".into(),
            tags: "unified-media".into(),
            paused: false,
            ratio_limit: None,
            seeding_time_limit_minutes: None,
            sequential: false,
            first_last_piece: false,
            content_layout: None,
            select: None,
        };
        // Spawned checks wait for this gate, so nothing below can race them.
        let gate = e.check_gate.clone().write_owned().await;
        assert!(e.add(&req).await.unwrap());
        // Observations before the engine reports the transfer finished bind nothing, even when
        // its initial check has already counted every byte (`checkingDL` at progress 1.0). The
        // observation that first sees it finished (`checkingUP`: finished, unverified) has
        // bound its check by the time it returns, and the check's task has not run.
        let started = Instant::now();
        loop {
            let i = e.info(std::slice::from_ref(&hash)).await.unwrap();
            if i[0].state == "checkingUP" {
                assert!(i[0].progress >= 1.0, "{:?}", i[0]);
                break;
            }
            assert_eq!(check_of(&store, &hash), (None, false, None), "{:?}", i[0]);
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "never completed: {:?}",
                i[0]
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (first, verified, error) = check_of(&store, &hash);
        let first = first.expect("bound before its task ran");
        assert!(!verified && error.is_none());
        let pending: Vec<_> = std::mem::take(&mut *e.checks.lock().unwrap());
        assert_eq!(pending.len(), 1, "one check, started once");
        assert!(e.verifying.lock().unwrap().contains(&hash));
        // Observed again while it waits: still one check, the same token, nothing recorded.
        e.info(std::slice::from_ref(&hash)).await.unwrap();
        assert!(e.checks.lock().unwrap().is_empty(), "no second check");
        assert_eq!(check_of(&store, &hash), (Some(first.clone()), false, None));
        // Released, the check reads the pieces and records its result under its own token.
        drop(gate);
        for h in pending {
            h.await.unwrap();
        }
        assert_eq!(check_of(&store, &hash), (Some(first.clone()), true, None));
        assert!(!e.verifying.lock().unwrap().contains(&hash));
        // Removal invalidates the check: a result arriving afterwards records nothing.
        e.delete(&hash, false).await.unwrap();
        assert_eq!(check_of(&store, &hash).0, None);
        assert!(!finish_check(&store, &hash, &first, Ok(())).await);
        // Acquired again (its data went with the journaled removal): a new lifecycle, not
        // complete. The old check can neither bless nor fail it, and nothing binds a new
        // check before this transfer completes.
        std::fs::remove_file(cfg.download_dir.join(name)).unwrap();
        req.paused = true;
        assert!(e.add(&req).await.unwrap());
        e.info(std::slice::from_ref(&hash)).await.unwrap();
        assert!(!finish_check(&store, &hash, &first, Ok(())).await);
        assert!(!finish_check(&store, &hash, &first, Err("stale".into())).await);
        assert_eq!(check_of(&store, &hash), (None, false, None));
        assert!(bind_check(&store, &hash).await.is_none());
        e.shutdown().await;
    }

    /// A single-file torrent of `data`, complete on disk with an admitted record, added to the
    /// engine and seen finished while `gate` holds its piece check back.
    #[cfg(unix)]
    async fn finished_unchecked(
        e: &Embedded,
        store: &Store,
        cfg: &EmbeddedConfig,
        name: &str,
        data: &[u8],
    ) -> String {
        let t = crate::fixture::build_torrent(name, &[(name.into(), data.to_vec())]);
        let (h, n, save) = (t.info_hash.clone(), name.to_string(), cfg.save_path.clone());
        let out = cfg.download_dir.to_string_lossy().into_owned();
        store
            .blocking(|c| {
                c.execute(
                    "INSERT INTO embedded_torrents (info_hash, name, category, tags, save_path, output_folder, multi_file, ratio_limit, seeding_time_limit, admitted_at, added_at, updated_at)
                     VALUES (?1, ?2, 'um-movies', 'unified-media', ?3, ?4, 0, -2.0, -2, 'x', 'x', 'x')",
                    params![h, n, save, out],
                )?;
                Ok(())
            })
            .unwrap();
        std::fs::write(cfg.download_dir.join(name), data).unwrap();
        let req = AddRequest {
            payload: Payload::Torrent(t.torrent.clone()),
            save_path: cfg.save_path.clone(),
            category: "um-movies".into(),
            tags: "unified-media".into(),
            paused: false,
            ratio_limit: None,
            seeding_time_limit_minutes: None,
            sequential: false,
            first_last_piece: false,
            content_layout: None,
            select: None,
        };
        assert!(e.add(&req).await.unwrap());
        let started = Instant::now();
        while state(e, &t.info_hash).await != "checkingUP" {
            assert!(started.elapsed() < Duration::from_secs(30), "not finished");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        t.info_hash
    }

    #[cfg(unix)]
    async fn state(e: &Embedded, hash: &str) -> String {
        e.info(&[hash.to_string()]).await.unwrap()[0].state.clone()
    }

    /// Lets every check started so far finish.
    #[cfg(unix)]
    async fn checks_done(e: &Embedded) -> usize {
        let pending = std::mem::take(&mut *e.checks.lock().unwrap());
        let n = pending.len();
        for h in pending {
            h.await.unwrap();
        }
        n
    }

    #[cfg(unix)] // (a file the engine has open is removed)
    #[tokio::test]
    async fn a_file_that_cannot_be_read_is_checked_again_later_and_a_wrong_piece_is_final() {
        let tmp = tempfile::tempdir().unwrap();
        let (e, store, cfg) = quiet_engine(tmp.path());
        let name = "Lost.Drive.2025.1080p.WEB-DL.x264-UM.mkv";
        let data: Vec<u8> = (0..60_000u32).map(|i| (i % 239) as u8).collect();
        let gate = e.check_gate.clone().write_owned().await;
        let hash = finished_unchecked(&e, &store, &cfg, name, &data).await;
        // The drive goes away before the check, and the file with it.
        std::fs::remove_file(cfg.download_dir.join(name)).unwrap();
        drop(gate);
        assert_eq!(checks_done(&e).await, 1);
        let (_, verified, error) = check_of(&store, &hash);
        assert!(!verified);
        assert_eq!(error, None, "nothing is held against the download");
        assert_eq!(state(&e, &hash).await, "missingFiles");
        assert!(e.check_trouble(&hash).unwrap().contains("not found"));
        // Observed again and again, the payload is not read at every poll.
        for _ in 0..3 {
            e.info(std::slice::from_ref(&hash)).await.unwrap();
        }
        assert_eq!(checks_done(&e).await, 0);
        // The drive is back, and the wait over: the next check passes.
        std::fs::write(cfg.download_dir.join(name), &data).unwrap();
        e.unread.lock().unwrap().get_mut(&hash).unwrap().again = Instant::now();
        e.info(std::slice::from_ref(&hash)).await.unwrap();
        assert_eq!(checks_done(&e).await, 1);
        assert!(check_of(&store, &hash).1, "verified");
        assert_eq!(state(&e, &hash).await, "uploading");
        assert_eq!(e.check_trouble(&hash), None);

        // Data that can be read and is not the torrent's is the download's fault, for good.
        let gate = e.check_gate.clone().write_owned().await;
        let name = "Wrong.Piece.2025.1080p.WEB-DL.x264-UM.mkv";
        let hash = finished_unchecked(&e, &store, &cfg, name, &data).await;
        let mut wrong = data.clone();
        wrong[40_000] ^= 0xff;
        std::fs::write(cfg.download_dir.join(name), &wrong).unwrap();
        drop(gate);
        assert_eq!(checks_done(&e).await, 1);
        let error = check_of(&store, &hash).2.unwrap();
        assert!(error.contains("does not match its hash"), "{error}");
        assert_eq!(state(&e, &hash).await, "error");
        assert_eq!(checks_done(&e).await, 0, "not checked again");
        e.shutdown().await;
    }

    #[test]
    fn unreadable_downloads_are_checked_again_less_and_less_often() {
        let mins = |missing, tries| Unread::wait(missing, tries).as_secs() / 60;
        assert_eq!(
            [0, 1, 2, 3, 4, 50].map(|n| mins(false, n)),
            [5, 10, 20, 40, 60, 60]
        );
        assert_eq!([0, 5, 6].map(|n| mins(true, n)), [5, 5, 60]);
    }
}
