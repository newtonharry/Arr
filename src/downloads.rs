//! Downloads: the durable grab outbox, qBittorrent submission and reconciliation, polling and
//! status mapping, failure classification with blocklisting, user actions, and the
//! completed/failed download cleanup policy.
//!
//! Identity: every grab records the torrent info-hash before anything is sent. A grab is
//! `unconfirmed` while an add is in flight; any later attempt first looks the hash up, so a
//! timeout, an ambiguous answer or a crash never produces a duplicate. Ownership: a torrent is
//! ours only if its hash belongs to an active (or cleanup-tracked) grab, its category is the
//! grab's category and it carries the `unified-media` tag. Anything else is foreign and is
//! never paused, resumed, removed or deleted.
//!
//! Cleanup (native `removeCompletedDownloads` / `removeFailedDownloads`): after a verified,
//! committed import, a download is removed with its data only when qBittorrent has stopped it
//! at a share limit that is actually met (per-torrent, global or none, evaluated explicitly)
//! and the indexer seed goal recorded at grab time is met. Unknown or unmet criteria keep it
//! seeding. The removal is journaled (state `removing` plus the exact file list) before the
//! client is asked, so a crash after deletion is finished on restart and never mistaken for a
//! vanished download. Library files are separate links or copies and are never touched.

use crate::api::AppState;
use crate::client::Client;
use crate::ids::MediaId;
use crate::import::rfc3339;
use crate::library;
use crate::paths;
use crate::prowlarr::Payload;
use crate::qbit::{AddRequest, ClientState, Preferences, TorrentInfo};
use crate::quality::Quality;
use crate::release::Revision;
use crate::settings::{MediaKind, Settings};
use crate::upstream::UpstreamError;
use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// Tag on every torrent this server submits.
pub const TAG: &str = "unified-media";
/// Submission attempts before a grab fails.
pub const MAX_SUBMIT_ATTEMPTS: i64 = 6;
/// A torrent missing from the client for this long is treated as removed.
pub const ABSENT_GRACE: Duration = Duration::from_secs(10 * 60);
/// A client error or missing-files state lasting this long fails the download.
pub const ERROR_GRACE: Duration = Duration::from_secs(30 * 60);
/// Automatic searches for cancelled targets wait this long.
pub const CANCEL_COOLDOWN: Duration = Duration::from_secs(24 * 3600);
/// Our own unlink fallback starts this long after the client was asked to delete.
const CLIENT_DELETE_GRACE: Duration = Duration::from_secs(60);

pub const ACTIVE_STATES: &[&str] = &[
    "queued",
    "unconfirmed",
    "downloading",
    "completed",
    "importing",
    "import_blocked",
];

pub fn ts(t: OffsetDateTime) -> String {
    rfc3339(t)
}

fn parse_ts(s: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(s, &Rfc3339).ok()
}

fn since(s: Option<&str>, now: OffsetDateTime) -> Option<Duration> {
    let t = parse_ts(s?)?;
    Some(Duration::try_from(now - t).unwrap_or(Duration::ZERO))
}

// ------------------------------------------------------------------ release links

/// Private link material for a search result, persisted so a plan or an interactive grab can
/// be executed later. Never serialised into API responses.
#[derive(Debug, Clone)]
pub struct ReleaseLink {
    pub release_ref: String,
    pub target: MediaId,
    pub media_id: MediaId,
    pub info_hash: Option<String>,
    pub magnet: Option<String>,
    pub download_url: Option<String>,
    pub title: String,
    pub size: Option<i64>,
    pub indexer_id: Option<i64>,
    pub quality: Quality,
    pub revision: Revision,
    pub full_season: bool,
    pub covers: Vec<MediaId>,
    pub replaces: Vec<MediaId>,
    /// Episodes of a season pack that the decision took over from idle, unconfirmed or
    /// unsent single-episode grabs (a subset of `covers`). Re-checked when the pack is grabbed.
    pub supersedes: Vec<MediaId>,
    pub interactive: bool,
}

/// Whether any of `targets` is covered by no active grab (the coverage the outbox guards).
pub fn any_uncovered(c: &Connection, targets: &[String]) -> Result<bool> {
    let mut stmt = c.prepare(
        "SELECT 1 FROM grab_targets t JOIN grabs g ON g.id = t.grab_id WHERE g.active = 1 AND t.target = ?1",
    )?;
    for t in targets {
        if !stmt.exists([t])? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Link material for every approved candidate of a search run.
pub fn links_for(
    run: &crate::search::SearchRun,
    target: &crate::target::Target,
    interactive: bool,
) -> Vec<ReleaseLink> {
    run.candidates
        .iter()
        .filter(|c| c.decision.approved)
        .filter_map(|c| link_for(c, target, interactive))
        .collect()
}

pub fn link_for(
    c: &crate::search::Candidate,
    target: &crate::target::Target,
    interactive: bool,
) -> Option<ReleaseLink> {
    use crate::target::Target;
    if c.release.magnet_url.is_none() && c.release.download_url.is_none() {
        return None;
    }
    let (media_id, covers, replaces, supersedes) = match target {
        Target::Movie(m) => (
            m.id,
            vec![m.id],
            if c.decision.replacement {
                vec![m.id]
            } else {
                vec![]
            },
            vec![],
        ),
        Target::Season(s) | Target::Episode { season: s, .. } => {
            let ep = |n: &u16| library::episode_id(s.series.id, s.season, *n);
            let replaces = if c.decision.replacement {
                c.decision.owned_overlap.iter().map(ep).collect()
            } else {
                vec![]
            };
            (
                s.series.id,
                c.decision.covered_episodes.iter().map(ep).collect(),
                replaces,
                c.decision.supersedes.iter().map(ep).collect(),
            )
        }
    };
    if covers.is_empty() {
        return None;
    }
    Some(ReleaseLink {
        release_ref: c.release_ref.clone(),
        target: crate::plan::canonical_id(target),
        media_id,
        info_hash: c
            .release
            .info_hash
            .as_deref()
            .map(|h| h.trim().to_ascii_lowercase()),
        magnet: c
            .release
            .magnet_url
            .as_ref()
            .map(|l| l.expose().to_string()),
        download_url: c
            .release
            .download_url
            .as_ref()
            .map(|l| l.expose().to_string()),
        title: c
            .release
            .title
            .clone()
            .unwrap_or_default()
            .chars()
            .take(300)
            .collect(),
        size: c.release.size,
        indexer_id: c.release.indexer_id,
        quality: c.parsed.quality,
        revision: c.parsed.revision,
        full_season: c.decision.full_season,
        covers,
        replaces,
        supersedes,
        interactive,
    })
}

fn ids_json(ids: &[MediaId]) -> String {
    serde_json::to_string(&ids.iter().map(|i| i.to_string()).collect::<Vec<_>>())
        .unwrap_or_else(|_| "[]".into())
}

fn ids_parse(s: &str) -> Vec<MediaId> {
    serde_json::from_str::<Vec<String>>(s)
        .unwrap_or_default()
        .iter()
        .filter_map(|i| i.parse().ok())
        .collect()
}

pub fn save_links(c: &Connection, links: &[ReleaseLink], now: OffsetDateTime) -> Result<()> {
    for l in links {
        c.execute(
            "INSERT INTO release_links (release_ref, target, media_id, info_hash, magnet, download_url, title, size, indexer_id, quality, revision_version, revision_real, full_season, covers, replaces, interactive, seen_at, supersedes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
             ON CONFLICT (release_ref, target) DO UPDATE SET info_hash = excluded.info_hash, magnet = excluded.magnet, download_url = excluded.download_url,
               title = excluded.title, size = excluded.size, indexer_id = excluded.indexer_id, quality = excluded.quality, revision_version = excluded.revision_version,
               revision_real = excluded.revision_real, full_season = excluded.full_season, covers = excluded.covers, replaces = excluded.replaces,
               interactive = MAX(interactive, excluded.interactive), seen_at = excluded.seen_at, supersedes = excluded.supersedes",
            params![
                l.release_ref, l.target.to_string(), l.media_id.to_string(), l.info_hash, l.magnet, l.download_url, l.title, l.size, l.indexer_id,
                l.quality.as_str(), i64::from(l.revision.version), i64::from(l.revision.real), l.full_season, ids_json(&l.covers), ids_json(&l.replaces),
                l.interactive, ts(now), ids_json(&l.supersedes)
            ],
        )?;
    }
    Ok(())
}

/// Link material for `release_ref`, preferring the row recorded for `target`. A sport event's
/// links and every other title's never answer for each other: a request for an event's link
/// finds only event links, and a request for any other target finds none of them.
pub fn load_link(
    c: &Connection,
    release_ref: &str,
    target: Option<MediaId>,
) -> Result<Option<ReleaseLink>> {
    let mut stmt = c.prepare(
        "SELECT release_ref, target, media_id, info_hash, magnet, download_url, title, size, indexer_id, quality, revision_version, revision_real, full_season, covers, replaces, interactive, supersedes
         FROM release_links WHERE release_ref = ?1 AND ((target LIKE 'event:%') = (COALESCE(?2, '') LIKE 'event:%'))
         ORDER BY CASE WHEN target = ?2 THEN 0 ELSE 1 END, seen_at DESC LIMIT 1",
    )?;
    let row = stmt
        .query_row(params![release_ref, target.map(|t| t.to_string())], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<i64>>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<i64>>(10)?,
                r.get::<_, Option<i64>>(11)?,
                r.get::<_, bool>(12)?,
                r.get::<_, String>(13)?,
                r.get::<_, String>(14)?,
                r.get::<_, bool>(15)?,
                r.get::<_, String>(16)?,
            ))
        })
        .optional()?;
    let Some(r) = row else { return Ok(None) };
    Ok(Some(ReleaseLink {
        release_ref: r.0,
        target: r
            .1
            .parse()
            .map_err(|_| anyhow!("stored target is invalid"))?,
        media_id: r
            .2
            .parse()
            .map_err(|_| anyhow!("stored media id is invalid"))?,
        info_hash: r.3,
        magnet: r.4,
        download_url: r.5,
        title: r.6,
        size: r.7,
        indexer_id: r.8,
        quality: r
            .9
            .and_then(|q| serde_json::from_value(json!(q)).ok())
            .unwrap_or(Quality::Unknown),
        revision: Revision {
            version: r.10.and_then(|v| u8::try_from(v).ok()).unwrap_or(1),
            real: r.11.and_then(|v| u8::try_from(v).ok()).unwrap_or(0),
        },
        full_season: r.12,
        covers: ids_parse(&r.13),
        replaces: ids_parse(&r.14),
        supersedes: ids_parse(&r.16),
        interactive: r.15,
    }))
}

// ------------------------------------------------------------------ grabs

#[derive(Debug, Clone, Serialize)]
pub struct GrabTarget {
    pub target: MediaId,
    pub replaces: bool,
}

#[derive(Debug, Clone)]
pub struct Grab {
    pub id: String,
    pub media_id: MediaId,
    pub target: MediaId,
    pub plan_id: Option<String>,
    pub release_ref: String,
    /// Raw info-hash: internal identity only, never in API views or history.
    pub info_hash: String,
    pub title: String,
    pub indexer_id: Option<i64>,
    pub size: Option<i64>,
    pub quality: Option<String>,
    pub revision: Option<Revision>,
    pub full_season: bool,
    pub category: String,
    pub save_path: String,
    pub seed_ratio: Option<f64>,
    pub seed_time_minutes: Option<i64>,
    pub remove_completed: bool,
    pub remove_failed: bool,
    pub origin: String,
    pub state: String,
    pub active: bool,
    pub attempts: i64,
    pub next_attempt_at: String,
    pub progress: Option<f64>,
    pub client_state: Option<String>,
    pub client_name: Option<String>,
    pub last_error: Option<String>,
    pub user_paused: bool,
    pub stalled_since: Option<String>,
    pub problem_since: Option<String>,
    pub absent_since: Option<String>,
    pub last_progress: Option<f64>,
    pub failure: Option<String>,
    pub retry: Option<String>,
    pub cleanup: String,
    pub cleanup_detail: Option<String>,
    pub cleanup_at: Option<String>,
    /// Journaled local paths of a removal in progress (private).
    pub cleanup_files: Option<String>,
    pub imported_files: i64,
    pub created_at: String,
    pub updated_at: String,
    pub submitted_at: Option<String>,
    pub completed_at: Option<String>,
    pub imported_at: Option<String>,
    pub targets: Vec<GrabTarget>,
    /// Ids of grabs this one took over when it was enqueued (a season pack replacing idle or
    /// unsent single-episode downloads). Set by `enqueue` only.
    pub replaced: Vec<String>,
}

impl Grab {
    /// What it was grabbed for, each by itself (its target, when that is not known).
    pub fn units(&self) -> Vec<MediaId> {
        if self.targets.is_empty() {
            return vec![self.target];
        }
        self.targets.iter().map(|t| t.target).collect()
    }
}

const GRAB_COLUMNS: &str = "id, media_id, target, plan_id, release_ref, info_hash, title, indexer_id, size, quality, revision_version, revision_real, full_season, category, save_path, seed_ratio, seed_time_minutes, remove_completed, remove_failed, origin, state, active, attempts, next_attempt_at, progress, client_state, client_name, last_error, user_paused, stalled_since, problem_since, absent_since, last_progress, failure, retry, cleanup, cleanup_detail, cleanup_at, imported_files, created_at, updated_at, submitted_at, completed_at, imported_at, cleanup_files";

fn grab_row(r: &rusqlite::Row) -> rusqlite::Result<Grab> {
    let id_of = |s: String| {
        s.parse::<MediaId>().map_err(|_| {
            rusqlite::Error::InvalidColumnType(0, "media id".into(), rusqlite::types::Type::Text)
        })
    };
    Ok(Grab {
        id: r.get(0)?,
        media_id: id_of(r.get(1)?)?,
        target: id_of(r.get(2)?)?,
        plan_id: r.get(3)?,
        release_ref: r.get(4)?,
        info_hash: r.get(5)?,
        title: r.get(6)?,
        indexer_id: r.get(7)?,
        size: r.get(8)?,
        quality: r.get(9)?,
        revision: match (r.get::<_, Option<i64>>(10)?, r.get::<_, Option<i64>>(11)?) {
            (Some(v), real) => Some(Revision {
                version: u8::try_from(v).unwrap_or(1),
                real: u8::try_from(real.unwrap_or(0)).unwrap_or(0),
            }),
            _ => None,
        },
        full_season: r.get(12)?,
        category: r.get(13)?,
        save_path: r.get(14)?,
        seed_ratio: r.get(15)?,
        seed_time_minutes: r.get(16)?,
        remove_completed: r.get(17)?,
        remove_failed: r.get(18)?,
        origin: r.get(19)?,
        state: r.get(20)?,
        active: r.get(21)?,
        attempts: r.get(22)?,
        next_attempt_at: r.get(23)?,
        progress: r.get(24)?,
        client_state: r.get(25)?,
        client_name: r.get(26)?,
        last_error: r.get(27)?,
        user_paused: r.get(28)?,
        stalled_since: r.get(29)?,
        problem_since: r.get(30)?,
        absent_since: r.get(31)?,
        last_progress: r.get(32)?,
        failure: r.get(33)?,
        retry: r.get(34)?,
        cleanup: r.get(35)?,
        cleanup_detail: r.get(36)?,
        cleanup_at: r.get(37)?,
        imported_files: r.get(38)?,
        created_at: r.get(39)?,
        updated_at: r.get(40)?,
        submitted_at: r.get(41)?,
        completed_at: r.get(42)?,
        imported_at: r.get(43)?,
        cleanup_files: r.get(44)?,
        targets: vec![],
        replaced: vec![],
    })
}

fn with_targets(c: &Connection, mut g: Grab) -> Result<Grab> {
    let mut stmt =
        c.prepare("SELECT target, replaces FROM grab_targets WHERE grab_id = ?1 ORDER BY target")?;
    g.targets = stmt
        .query_map([&g.id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
        })?
        .filter_map(|r| r.ok())
        .filter_map(|(t, replaces)| t.parse().ok().map(|target| GrabTarget { target, replaces }))
        .collect();
    Ok(g)
}

pub fn get(c: &Connection, id: &str) -> Result<Option<Grab>> {
    let g = c
        .query_row(
            &format!("SELECT {GRAB_COLUMNS} FROM grabs WHERE id = ?1"),
            [id],
            grab_row,
        )
        .optional()?;
    g.map(|g| with_targets(c, g)).transpose()
}

/// Grabs matching an SQL condition (trusted, static fragments only).
pub fn select(c: &Connection, condition: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Vec<Grab>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {GRAB_COLUMNS} FROM grabs WHERE {condition}"
    ))?;
    let rows: Vec<Grab> = stmt
        .query_map(args, grab_row)?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter().map(|g| with_targets(c, g)).collect()
}

fn payload(c: &Connection, id: &str) -> Result<Payload> {
    let (kind, bytes): (String, Vec<u8>) = c.query_row(
        "SELECT payload_kind, payload FROM grabs WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(match kind.as_str() {
        "magnet" => {
            Payload::Magnet(String::from_utf8(bytes).context("stored magnet is not UTF-8")?)
        }
        _ => Payload::Torrent(bytes),
    })
}

/// User-facing status combining the grab state, the client state and cleanup.
pub fn status(g: &Grab) -> &'static str {
    match g.state.as_str() {
        "queued" => "pending_submission",
        "unconfirmed" => "submitting",
        "downloading" if g.user_paused => "paused",
        "downloading" => match g.client_state.as_deref() {
            Some("stalled") => "stalled",
            Some("fetching_metadata") => "fetching_metadata",
            Some("error") => "client_error",
            Some("missing_files") => "missing_files",
            Some("queued") => "queued_in_client",
            Some("checking") => "checking",
            Some("paused") => "paused",
            Some("moving") => "moving",
            _ => "downloading",
        },
        "completed" => "import_pending",
        "importing" => "importing",
        "import_blocked" => "import_blocked",
        "imported" | "failed" => match g.cleanup.as_str() {
            "seeding" => "seeding",
            "pending" | "removing" => "cleanup_pending",
            "blocked" => "cleanup_blocked",
            "cleaned" => "cleaned",
            _ if g.state == "failed" => "failed",
            _ => "imported",
        },
        "cancelled" => "cancelled",
        "released" => "released",
        _ => "unknown",
    }
}

/// A row's text as a client may read it: unchanged for a movie or a series, and for a sport
/// event only if it is a sentence the code built.
pub fn sport_read(media: MediaId, text: Option<&str>) -> Option<String> {
    sport_read_for(media, text, crate::sport::reason::THIS_EVENT)
}

/// As `sport_read`, with the stored event's own name where a sentence names the event.
pub fn sport_read_for(media: MediaId, text: Option<&str>, display: &str) -> Option<String> {
    let t = text?;
    match media {
        // (a stored reason is rendered where it is shown; anything else is the generic sentence)
        MediaId::Event(_) => Some(crate::sport::reason::render_stored_for(
            &crate::sport::reason::classify(t),
            display,
        )),
        MediaId::Movie { .. } | MediaId::Series(_) | MediaId::Season(..) | MediaId::Episode(..) => {
            Some(t.to_string())
        }
    }
}

/// What is stored for an error from the download client or the engine: for a sport grab the typed
/// reason (its text never kept), for any other the label and the error as before.
fn client_text(g: &Grab, label: &str, e: &crate::upstream::UpstreamError) -> String {
    match g.media_id {
        MediaId::Event(_) => {
            tracing::warn!(grab = %g.id, "client error: {} {}", label, e.describe());
            crate::sport::reason::Reason::from_upstream(e).encode()
        }
        MediaId::Movie { .. } | MediaId::Series(_) | MediaId::Season(..) | MediaId::Episode(..) => {
            format!("{label} {}", e.describe())
        }
    }
}

pub fn view(g: &Grab) -> serde_json::Value {
    view_named(g, None)
}

/// `view`, with the stored event's own name (an event grab's reasons name the event with it).
pub fn view_named(g: &Grab, display: Option<&str>) -> serde_json::Value {
    let display = display.unwrap_or(crate::sport::reason::THIS_EVENT);
    json!({
        "id": g.id,
        "media_id": g.media_id,
        "target": g.target,
        "plan_id": g.plan_id,
        "release_ref": g.release_ref,
        "title": g.title,
        // (a sport download shows the event's name only: the torrent's own name is release text)
        "client_name": match g.media_id {
            MediaId::Event(_) => None,
            MediaId::Movie { .. } | MediaId::Series(_) | MediaId::Season(..) | MediaId::Episode(..) => {
                g.client_name.clone()
            }
        },
        "size_bytes": g.size,
        "quality": g.quality,
        "revision": g.revision,
        "full_season": g.full_season,
        "origin": g.origin,
        "state": g.state,
        "status": status(g),
        "active": g.active,
        "progress": g.progress,
        "client_state": g.client_state,
        "user_paused": g.user_paused,
        "category": g.category,
        "attempts": g.attempts,
        "next_attempt_at": g.active.then_some(&g.next_attempt_at),
        // (for a sport grab only a sentence the code built is returned, whatever the row holds)
        "last_error": sport_read_for(g.media_id, g.last_error.as_deref(), display),
        "failure": g.failure,
        "retry": g.retry,
        "seed_goal": { "ratio": g.seed_ratio, "seeding_time_minutes": g.seed_time_minutes },
        "cleanup": {
            "state": g.cleanup,
            "detail": sport_read_for(g.media_id, g.cleanup_detail.as_deref(), display),
            "at": g.cleanup_at,
            "policy": { "remove_completed": g.remove_completed, "remove_failed": g.remove_failed },
        },
        "imported_files": g.imported_files,
        "targets": g.targets,
        "created_at": g.created_at,
        "updated_at": g.updated_at,
        "submitted_at": g.submitted_at,
        "completed_at": g.completed_at,
        "imported_at": g.imported_at,
    })
}

// ------------------------------------------------------------------ enqueue

#[derive(Debug)]
pub enum EnqueueError {
    /// Code (machine-readable) and message.
    Refused(&'static str, String),
    Upstream(crate::upstream::UpstreamError),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for EnqueueError {
    fn from(e: anyhow::Error) -> Self {
        EnqueueError::Internal(e)
    }
}

fn refused(code: &'static str, msg: impl Into<String>) -> EnqueueError {
    EnqueueError::Refused(code, msg.into())
}

/// The settings a grab runs under. Sport has none of its own: it uses the shows' download
/// client, category, indexers, seed goals and import settings.
#[deny(clippy::wildcard_enum_match_arm)]
pub fn policy_kind(id: MediaId) -> MediaKind {
    match id {
        MediaId::Movie { .. } => MediaKind::Movie,
        MediaId::Series(_) | MediaId::Season(..) | MediaId::Episode(..) | MediaId::Event(_) => {
            MediaKind::Series
        }
    }
}

/// Client parameters from the imported download client (with config overrides).
pub struct ClientPolicy {
    pub category: String,
    pub paused: bool,
    pub force_start: bool,
    pub sequential: bool,
    pub first_last: bool,
    pub content_layout: Option<&'static str>,
    pub remove_completed: bool,
    pub remove_failed: bool,
    pub post_import_category: Option<String>,
}

pub fn client_policy(
    st: &AppState,
    settings: &Settings,
    media: MediaKind,
) -> Result<ClientPolicy, String> {
    let Some(key) = st.cfg.download_backend() else {
        return Err("no download client ([qbittorrent] or [embedded]) is configured".into());
    };
    let embedded = key == "embedded";
    let dc = settings.download_client(media).ok_or_else(|| {
        format!(
            "the imported {} configuration has no enabled torrent download client",
            media.label()
        )
    })?;
    // An imported qBittorrent client's policy, or managed setup's own download policy.
    if !dc.implementation.eq_ignore_ascii_case("QBittorrent")
        && dc.implementation != crate::setup::MANAGED_CLIENT
    {
        return Err(format!(
            "the imported download client is {}, not qBittorrent",
            dc.implementation
        ));
    }
    let category = st
        .cfg
        .category_override(media)
        .map(str::to_string)
        .or_else(|| dc.category.clone().filter(|c| !c.trim().is_empty()))
        .ok_or_else(|| {
            format!("the download client has no category; set {key}.movie_category / tv_category")
        })?;
    let content_layout = match dc.content_layout {
        None | Some(0) => None,
        Some(1) => Some("Original"),
        Some(2) if !embedded => Some("Subfolder"),
        Some(2) => {
            return Err(
                "the imported client uses the Subfolder content layout, which the embedded engine does not implement (it lays files out as the Original layout)".into(),
            );
        }
        Some(other) => {
            return Err(format!(
                "download client content layout {other} is not supported"
            ));
        }
    };
    if embedded && dc.sequential_order == Some(true) {
        return Err("the imported client downloads in sequential order, which the embedded engine does not implement".into());
    }
    if embedded && dc.first_and_last == Some(true) {
        return Err("the imported client prioritises first and last pieces, which the embedded engine does not implement".into());
    }
    let (paused, force_start) = match dc.initial_state {
        None | Some(0) => (false, false),
        Some(1) => (false, true),
        Some(2) => (true, false),
        Some(other) => {
            return Err(format!(
                "download client initial state {other} is not supported"
            ));
        }
    };
    let cleanup = st.cfg.download_cleanup;
    Ok(ClientPolicy {
        category,
        paused,
        force_start,
        sequential: dc.sequential_order.unwrap_or(false),
        first_last: dc.first_and_last.unwrap_or(false),
        content_layout,
        remove_completed: cleanup && dc.remove_completed_downloads == Some(true),
        remove_failed: cleanup && dc.remove_failed_downloads == Some(true),
        // The native post-import category belongs to a native app (no longer supported);
        // our downloads stay in their dedicated category.
        post_import_category: None,
    })
}

/// Why this server may not acquire these targets: they are not adopted and monitored here.
/// `None` when every target is adopted and monitored.
/// This is the one acquisition gate: every grab goes through `enqueue`, whatever started it
/// (a plan, an interactive grab, RSS, a worker search or a request retry).
pub fn not_adopted(st: &AppState, targets: &[MediaId]) -> Option<String> {
    let index = st.index();
    targets.iter().find_map(|t| not_adopted_one(&index, *t))
}

fn not_adopted_one(index: &crate::catalog::CatalogIndex, target: MediaId) -> Option<String> {
    let hint = "add and monitor it with POST /api/v1/library";
    let series = |k| index.series(k);
    let state = |a: &Option<String>| a.clone().unwrap_or_else(|| "unknown".into());
    match target {
        MediaId::Movie { tmdb } => match index.movie(tmdb) {
            Some(m) if m.monitored => None,
            Some(m) => Some(format!(
                "{target} is not adopted and monitored here ({}); {hint}",
                state(&m.acquisition)
            )),
            None => Some(format!(
                "{target} is not in the managed catalog; add it with POST /api/v1/library"
            )),
        },
        // A sport event is not in the catalogue. Whether it exists and has started is checked
        // against the stored event, in the grab's transaction (`sport::pick`).
        MediaId::Event(_) => None,
        MediaId::Series(k) | MediaId::Season(k, _) | MediaId::Episode(k, _, _) => {
            let Some(s) = series(k) else {
                return Some(format!(
                    "{target} is not in the managed catalog; add it with POST /api/v1/library"
                ));
            };
            if !s.monitored {
                return Some(format!(
                    "{target} is not adopted and monitored here ({}); {hint}",
                    state(&s.acquisition)
                ));
            }
            let unmonitored: Vec<String> = s
                .episodes
                .iter()
                .flatten()
                .filter(|e| e.season > 0 && !e.monitored)
                .filter(|e| match target {
                    MediaId::Season(_, n) => e.season == n,
                    MediaId::Episode(_, n, x) => e.season == n && e.number == x,
                    MediaId::Series(_) | MediaId::Movie { .. } | MediaId::Event(_) => true,
                })
                .map(|e| format!("S{:02}E{:02}", e.season, e.number))
                .collect();
            let season_flag = match target {
                MediaId::Season(_, n) if s.episodes.is_none() => {
                    s.seasons.iter().any(|x| x.number == n && x.monitored)
                }
                MediaId::Season(..)
                | MediaId::Series(_)
                | MediaId::Episode(..)
                | MediaId::Movie { .. }
                | MediaId::Event(_) => true,
            };
            if unmonitored.is_empty() && season_flag {
                None
            } else {
                Some(format!(
                    "{target} includes episodes that are not adopted here ({}); adopt the scope first: {hint}",
                    if unmonitored.is_empty() {
                        "the season".to_string()
                    } else {
                        unmonitored
                            .into_iter()
                            .take(10)
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                ))
            }
        }
    }
}

/// Whether execution is possible for a media kind; the reason when not.
pub fn execution_blocker(st: &AppState, media: MediaKind) -> Option<(&'static str, String)> {
    execution_blocker_with(
        st,
        media,
        |lib| crate::ingest::root_for(lib, media).is_some(),
        media.label(),
    )
}

/// As `execution_blocker`, for a media id: an event needs the sport root, not a TV root.
#[deny(clippy::wildcard_enum_match_arm)]
pub fn execution_blocker_for(st: &AppState, id: MediaId) -> Option<(&'static str, String)> {
    match id {
        MediaId::Event(_) => execution_blocker_with(
            st,
            policy_kind(id),
            |lib| crate::ingest::sport_root(lib).is_some(),
            "sport",
        ),
        MediaId::Movie { .. } | MediaId::Series(_) | MediaId::Season(..) | MediaId::Episode(..) => {
            execution_blocker(st, policy_kind(id))
        }
    }
}

fn execution_blocker_with(
    st: &AppState,
    media: MediaKind,
    root_ok: impl Fn(&crate::config::LibraryConfig) -> bool,
    what: &str,
) -> Option<(&'static str, String)> {
    if !st.cfg.execution_enabled {
        return Some((
            "execution_disabled",
            "execution is disabled ([execution] enabled = false); plans are shadow-only".into(),
        ));
    }
    let Some(l) = st.current() else {
        return Some((
            "catalog_not_imported",
            "no configuration import is active".into(),
        ));
    };
    if st.client.is_none() {
        return Some((
            "client_not_configured",
            "no download client ([qbittorrent] or [embedded]) is configured".into(),
        ));
    }
    if !st.cfg.library.as_ref().is_some_and(root_ok) {
        return Some((
            "client_not_configured",
            format!("no [library] root is configured for {what}"),
        ));
    }
    if l.settings.media_management(media).is_none() {
        return Some((
            "import_unsupported",
            format!(
                "the active import has no {} media-management settings (made by an earlier build); re-import the snapshot to enable file import",
                media.label()
            ),
        ));
    }
    let blockers = l.settings.import_blockers(media);
    if !blockers.is_empty() {
        let codes: Vec<&str> = blockers.iter().map(|b| b.code.as_str()).collect();
        return Some((
            "import_unsupported",
            format!(
                "imported {} settings block file import ({}); nothing is downloaded that could not be imported",
                media.label(),
                codes.join(", ")
            ),
        ));
    }
    if let Err(e) = client_policy(st, &l.settings, media) {
        return Some(("client_not_configured", e));
    }
    None
}

/// What one link field holds, judged by its content rather than the field it came in.
#[derive(Debug, PartialEq, Eq)]
pub enum LinkKind {
    /// A magnet URI with a valid BitTorrent info-hash: used as-is, never fetched.
    Magnet,
    /// An HTTP(S) URL: only ever fetched through `ProwlarrClient::fetch_release`, which
    /// accepts nothing but the configured origin's download proxy paths.
    Http,
    /// Anything else (another scheme, an invalid magnet, not a URL). The reason never quotes
    /// the link.
    Unusable(&'static str),
}

pub fn link_kind(raw: &str) -> LinkKind {
    let raw = raw.trim();
    if raw.len() > 16 * 1024 {
        return LinkKind::Unusable("the link is too long");
    }
    if raw
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("magnet:"))
    {
        return match crate::torrent::magnet_hash(raw) {
            Ok(_) => LinkKind::Magnet,
            Err(_) => LinkKind::Unusable("not a valid magnet URI with a BitTorrent info-hash"),
        };
    }
    match reqwest::Url::parse(raw) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => LinkKind::Http,
        Ok(_) => LinkKind::Unusable("unsupported link scheme"),
        Err(_) => LinkKind::Unusable("not a URL"),
    }
}

/// Resolves a release's payload from its link fields. Prowlarr's search API may put its HTTP
/// download proxy (which serves a `.torrent` or redirects to a magnet) in `magnetUrl`, with
/// or without a `downloadUrl`, so each field is classified by content (`link_kind`):
///
/// 1. a literal magnet URI (from `magnetUrl`, else `downloadUrl`) is used without a fetch
///    (native The Pirate Bay releases are always magnets built from their info-hash);
/// 2. otherwise each distinct HTTP link, `downloadUrl` first and then an HTTP `magnetUrl`,
///    is fetched through the backend that produced the release: the configured Prowlarr's
///    download proxy (`fetch_release`), or the native indexer with the release's id, which
///    accepts only its own origin and explicitly configured download origins (bounded
///    size, at most one checked redirect or a redirect to a valid magnet, validated
///    `.torrent`, never its API key on another origin). The first usable payload wins.
///
/// An unusable field never hides a usable one. Nothing is rebuilt from the advertised
/// info-hash. When every fetch failed, a transient error is returned in preference (so
/// callers defer instead of rejecting), else the first error; when nothing could even be
/// tried the release is refused. Errors never quote a link.
async fn resolve_payload(st: &AppState, link: &ReleaseLink) -> Result<Payload, EnqueueError> {
    let fields = [
        ("magnetUrl", link.magnet.as_deref()),
        ("downloadUrl", link.download_url.as_deref()),
    ];
    let mut problems: Vec<String> = vec![];
    let mut http: Vec<&str> = vec![];
    for (field, raw) in fields {
        let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
            continue;
        };
        match link_kind(raw) {
            LinkKind::Magnet => return Ok(Payload::Magnet(raw.to_string())),
            LinkKind::Http => http.push(raw),
            LinkKind::Unusable(why) => problems.push(format!("{field}: {why}")),
        }
    }
    // `downloadUrl` is the canonical link; an HTTP `magnetUrl` is tried after it.
    http.reverse();
    http.dedup();
    if http.is_empty() {
        return Err(if problems.is_empty() {
            refused("no_download_link", "the release has no download link")
        } else {
            refused(
                "invalid_payload",
                format!("no usable download link ({})", problems.join("; ")),
            )
        });
    }
    let backend = st.search.as_ref().ok_or_else(|| {
        refused(
            "provider_not_configured",
            "no release search backend ([[indexer]] or [prowlarr]) is configured",
        )
    })?;
    let mut errors = vec![];
    for url in http {
        match backend.fetch(link.indexer_id, url).await {
            Ok(payload) => return Ok(payload),
            Err(e) => errors.push(e),
        }
    }
    let transient = errors.iter().position(UpstreamError::transient);
    Err(EnqueueError::Upstream(
        errors.swap_remove(transient.unwrap_or(0)),
    ))
}

/// With the embedded engine: why `payload` could not find any peer (`None` when it can).
/// Peers come from the payload's trackers (when `[embedded] trackers` is on), the DHT (when
/// on, and never for a torrent marked private) or the configured initial peers. A payload
/// with none of these would sit in the queue forever, so it is refused instead.
pub fn peer_discovery_problem(st: &AppState, payload: &Payload) -> Option<String> {
    let e = st
        .cfg
        .embedded
        .as_ref()
        .filter(|_| st.cfg.qbittorrent.is_none())?;
    if !e.initial_peers.is_empty() {
        return None;
    }
    let (trackers, private) = match payload {
        Payload::Magnet(m) => (
            reqwest::Url::parse(m)
                .map(|u| u.query_pairs().filter(|(k, _)| k == "tr").count())
                .unwrap_or(0),
            false,
        ),
        Payload::Torrent(t) => {
            let private = crate::torrent::parse(t).ok().is_some_and(|d| {
                d.get("info")
                    .and_then(|(i, _)| i.get("private"))
                    .is_some_and(|(v, _)| matches!(v, crate::torrent::Bencode::Int(1)))
            });
            (crate::torznab::torrent_urls(t).len(), private)
        }
    };
    let via_trackers = e.trackers && trackers > 0;
    let via_dht = e.dht && !private;
    if via_trackers || via_dht {
        return None;
    }
    Some(match (trackers, private) {
        (0, false) => "the payload names no tracker and the embedded engine has DHT off and no initial peers: it could never find a peer. Enable [embedded] dht (public torrents), add trusted magnet_trackers, or configure initial_peers".into(),
        (0, true) => "the torrent is private and names no tracker, and no initial peers are configured: it could never find a peer".into(),
        (_, true) => "the torrent is private (no DHT) and [embedded] trackers is off, with no initial peers: it could never find a peer".into(),
        (_, false) => "[embedded] trackers is off and DHT is off, with no initial peers: the payload could never find a peer".into(),
    })
}

pub struct EnqueueRequest {
    pub link: ReleaseLink,
    pub plan_id: Option<String>,
    pub origin: &'static str,
}

/// Validates, fetches the payload (through the release's own backend), computes identity and
/// inserts the grab atomically with coverage, blocklist and duplicate checks.
pub async fn enqueue(st: &AppState, req: EnqueueRequest) -> Result<Grab, EnqueueError> {
    let media = policy_kind(req.link.media_id);
    if let Some((code, msg)) = execution_blocker_for(st, req.link.media_id) {
        return Err(refused(code, msg));
    }
    let loaded = st.current().expect("checked");
    let settings = &loaded.settings;
    let policy =
        client_policy(st, settings, media).map_err(|e| refused("client_not_configured", e))?;
    let link = &req.link;
    if let Some(why) = not_adopted(st, &link.covers) {
        return Err(refused("not_adopted", why));
    }
    let grab_limit = match (
        st.search.as_ref().and_then(|b| b.native()),
        link.indexer_id.and_then(|i| u32::try_from(i).ok()),
    ) {
        (Some(r), Some(id)) => r.grab_limit(id),
        _ => None,
    };
    if let Some(limit) = grab_limit.clone()
        && let Some(why) = st.store.with(move |c| limit.used_up(c)).await?
    {
        return Err(refused("indexer_limit_reached", why));
    }
    let payload = resolve_payload(st, link).await?;
    if let Some(why) = peer_discovery_problem(st, &payload) {
        return Err(refused("no_peer_discovery", why));
    }
    let hash = match &payload {
        Payload::Magnet(m) => crate::torrent::magnet_hash(m),
        Payload::Torrent(t) => crate::torrent::info_hash(t),
    }
    .map_err(|e| refused("invalid_payload", format!("{e:#}")))?;
    if let Some(h) = link
        .info_hash
        .as_deref()
        .filter(|h| crate::torrent::is_info_hash(h))
        && h != hash
    {
        return Err(refused(
            "invalid_payload",
            "the downloaded torrent's info-hash does not match the search result",
        ));
    }
    // The payload's own names must not contradict the item, whatever the search title said.
    // (what is said, and what is stored: an event's reason is a typed value)
    let contradiction: Option<(String, String)> = match link.media_id {
        MediaId::Event(e) => event_contradiction(st, e, &payload)
            .await
            .map(|r| (r.render(), r.encode())),
        MediaId::Movie { .. } | MediaId::Series(_) | MediaId::Season(..) | MediaId::Episode(..) => {
            payload_contradiction(st, link.media_id, &payload).map(|w| (w.clone(), w))
        }
    };
    if let Some((why, stored)) = contradiction {
        let (media_s, release_ref, title, h) = (
            link.media_id.to_string(),
            link.release_ref.clone(),
            link.title.clone(),
            hash.clone(),
        );
        let now_s = ts(OffsetDateTime::now_utc());
        let why2 = if matches!(link.media_id, MediaId::Event(_)) {
            stored
        } else {
            format!("{title}: {why}")
        };
        st.store
            .with(move |c| {
                c.execute(
                    "INSERT OR IGNORE INTO blocklist (media_id, release_ref, info_hash, title, reason, grab_id, created_at) VALUES (?1, ?2, ?3, ?4, 'wrong_payload', NULL, ?5)",
                    params![media_s, release_ref, h, title, now_s],
                )?;
                library::event(c, &now_s, "release_rejected", Some(&media_s), None, None, &why2, Some(&json!({ "reason": "wrong_payload" })))?;
                Ok(())
            })
            .await?;
        return Err(refused(
            "wrong_payload",
            format!("{why}; the release is blocklisted"),
        ));
    }
    let native = st.search.as_ref().is_some_and(|b| b.native().is_some());
    let (seed_ratio, seed_time) = link
        .indexer_id
        .and_then(|i| u32::try_from(i).ok())
        .and_then(|i| settings.indexer(media, i))
        .map(|ix| {
            let (ratio, time, pack) = crate::indexer::seed_goals(ix, native);
            let time = if link.full_season {
                pack.or(time)
            } else {
                time
            };
            (ratio.filter(|r| *r >= 0.0), time.filter(|t| *t >= 0))
        })
        .unwrap_or((None, None));
    let save_path = st.client.as_ref().expect("checked").save_path();
    let now = OffsetDateTime::now_utc();
    let id = format!(
        "grb_{}",
        crate::fsutil::random_hex(12).map_err(EnqueueError::Internal)?
    );
    let (kind, bytes) = match &payload {
        Payload::Magnet(m) => ("magnet", m.as_bytes().to_vec()),
        Payload::Torrent(t) => ("torrent", t.clone()),
    };
    let link = link.clone();
    let plan_id = req.plan_id.clone();
    let origin = req.origin;
    let id2 = id.clone();
    let category = policy.category.clone();
    let loaded = loaded.clone();
    // Serialised with submission, cancellation and cleanup: a pack that takes over other
    // grabs must not interleave with the worker submitting one of them.
    let _guard = st.worker.grabs.lock().await;
    let result = st
        .store
        .with(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // A plan cancelled or replaced while the payload was fetched gets nothing. This
            // transaction and the cancel are ordered: either the plan is cancelled first and
            // nothing is recorded, or this grab is first and the cancel is refused.
            if let Some(p) = &plan_id {
                let state: Option<String> = tx
                    .query_row("SELECT state FROM plans WHERE id = ?1", [p], |r| r.get(0))
                    .optional()?;
                if let Some(s) = state.filter(|s| s != "shadow_planned" && s != "shadow_partial") {
                    return Ok(Err((
                        "plan_not_active",
                        format!("the plan became {s} while the release was being fetched"),
                    )));
                }
            }
            // The adoption check above ran before the payload fetch. Repeat it on the stored
            // rows in this transaction, which a release cannot interleave with: either the
            // release committed first and nothing is recorded, or this grab is recorded first
            // and the release is refused as an active download.
            if let Some(why) = library::not_adopted_now(&tx, link.media_id, &link.covers)? {
                return Ok(Err(("not_adopted", why)));
            }
            // The grab limit too: other grabs may have been recorded during the fetch.
            if let Some(why) = grab_limit.as_ref().map(|l| l.used_up(&tx)).transpose()?.flatten() {
                return Ok(Err(("indexer_limit_reached", why)));
            }
            // Sport: a part that is already filed is not fetched again, and the event is
            // checked on the stored row (a cancel racing the fetch wins).
            if let MediaId::Event(e) = link.media_id {
                if let Some(why) = crate::sport::get::gate_now(&tx, e, now)? {
                    return Ok(Err(("not_played_yet", why)));
                }
                if crate::sport::files::present(
                    &tx,
                    &e.event_id(),
                    &e.part.slug().unwrap_or_default(),
                )? {
                    return Ok(Err((
                        "already_have",
                        "Arr already has a file for this part of the event; nothing is overwritten".to_string(),
                    )));
                }
            }
            // The copy's quality must be one the title's profile allows now. A list of
            // copies can be older than a change of quality level; profile changes are
            // writes, so none can slip in between this check and the insert below.
            let stored: Option<String> = tx
                .query_row(
                    "SELECT data FROM media WHERE id = ?1",
                    [link.media_id.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            let profile = stored
                .and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok())
                .and_then(|v| v["quality_profile"].as_str().map(str::to_string))
                .and_then(|id| loaded.settings.profile(&id).cloned());
            let quality: Option<Quality> = serde_json::from_value(json!(link.quality.as_str()))
                .ok()
                .filter(|q| *q != Quality::Unknown);
            if let (Some(p), Some(q)) = (&profile, quality)
                && p.tier_of(q).is_none()
            {
                return Ok(Err((
                    "quality_changed",
                    format!(
                        "this copy is {q}, which the title's quality level no longer allows; look for copies again"
                    ),
                )));
            }
            // Coverage, decided on the stored rows in this transaction. An episode with no
            // active grab joins the grab. One the decision marked as taken over (`supersedes`)
            // is taken over if its grab is still idle, unconfirmed or unsent, automatic and
            // not paused; if it has started making progress since, that grab is kept and the
            // episode is left out of this one. If that grab has finished since (imported, or
            // gone), the episode is left out too: it may be owned now, and a later search
            // looks again. Anything else already downloading refuses.
            let mut covers: Vec<MediaId> = vec![];
            let mut taken: Vec<String> = vec![];
            let mut left_out: Vec<MediaId> = vec![];
            for t in &link.covers {
                let active = active_covers(&tx, now, Some(&t.to_string()))?;
                match active.as_slice() {
                    [] if link.supersedes.contains(t) => left_out.push(*t),
                    [] => covers.push(*t),
                    [a] if link.supersedes.contains(t) && a.replaceable => {
                        if !taken.contains(&a.grab_id) {
                            taken.push(a.grab_id.clone());
                        }
                        covers.push(*t);
                    }
                    [_] if link.supersedes.contains(t) => left_out.push(*t),
                    [a, ..] => {
                        return Ok(Err((
                            "covers_queued",
                            format!("{t} is already being downloaded by {}", a.grab_id),
                        )));
                    }
                }
            }
            if covers.is_empty() {
                return Ok(Err((
                    "covers_queued",
                    "every episode this pack was chosen for is already being downloaded".to_string(),
                )));
            }
            let now_s = ts(now);
            for old in &taken {
                let Some(og) = get(&tx, old)? else { continue };
                let unsent = og.state == "queued" && og.submitted_at.is_none();
                let why = format!("replaced by a healthier season pack {}", link.title);
                tx.execute(
                    "UPDATE grabs SET state = 'cancelled', active = 0, updated_at = ?2, lease_owner = NULL, lease_until = NULL,
                       cleanup = ?3, cleanup_detail = ?4, cleanup_at = ?2 WHERE id = ?1 AND active = 1",
                    params![
                        og.id,
                        now_s,
                        if unsent { "kept" } else { "seeding" },
                        if unsent {
                            format!("{why}; it had not been sent to the download client")
                        } else {
                            format!("{why}; its torrent and incomplete data are removed")
                        }
                    ],
                )?;
                // Not blocklisted, and no search is held back: the pack now owns its episodes.
                library::event(
                    &tx,
                    &now_s,
                    "download_cancelled",
                    Some(&og.media_id.to_string()),
                    Some(&og.target.to_string()),
                    Some(&og.id),
                    &format!("{}: {why}", og.title),
                    Some(&json!({ "blocklisted": false, "superseded_by": link.release_ref, "reason": "replaced_by_season_pack" })),
                )?;
            }
            let blocked: Option<i64> = tx
                .query_row(
                    "SELECT id FROM blocklist WHERE media_id = ?1 AND (release_ref = ?2 OR info_hash = ?3)",
                    params![link.media_id.to_string(), link.release_ref, hash],
                    |r| r.get(0),
                )
                .optional()?;
            if blocked.is_some() {
                return Ok(Err(("blocklisted", "the release is on the blocklist for this item".to_string())));
            }
            let dup: Option<String> = tx
                .query_row("SELECT id FROM grabs WHERE active = 1 AND info_hash = ?1", [&hash], |r| r.get(0))
                .optional()?;
            if let Some(g) = dup {
                return Ok(Err(("duplicate_torrent", format!("the torrent is already tracked by {g}"))));
            }
            // A torrent that only cancelled downloads left in the client is this one's now, to
            // clean up like any other. One kept beside a finished download stays kept.
            tx.execute(
                "UPDATE grabs SET cleanup = 'none', cleanup_detail = 'grabbed again; that download has the torrent now'
                 WHERE info_hash = ?1 AND state = 'cancelled' AND cleanup = 'kept'
                   AND NOT EXISTS (SELECT 1 FROM grabs WHERE info_hash = ?1 AND state IN ('imported', 'failed')
                                   AND cleanup IN ('seeding', 'disabled', 'blocked', 'kept'))",
                [&hash],
            )?;
            tx.execute(
                "INSERT INTO grabs (id, media_id, target, plan_id, release_ref, info_hash, title, indexer_id, size, quality, revision_version, revision_real, full_season, category, save_path, seed_ratio, seed_time_minutes, remove_completed, remove_failed, origin, payload_kind, payload, state, active, attempts, next_attempt_at, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, 'queued', 1, 0, ?23, ?23, ?23)",
                params![
                    id2, link.media_id.to_string(), link.target.to_string(), plan_id, link.release_ref, hash, link.title, link.indexer_id, link.size,
                    link.quality.as_str(), i64::from(link.revision.version), i64::from(link.revision.real), link.full_season, category, save_path,
                    seed_ratio, seed_time, policy.remove_completed, policy.remove_failed, origin, kind, bytes, now_s
                ],
            )?;
            for t in &covers {
                tx.execute(
                    "INSERT INTO grab_targets (grab_id, target, replaces) VALUES (?1, ?2, ?3)",
                    params![id2, t.to_string(), link.replaces.contains(t)],
                )?;
            }
            library::event(
                &tx,
                &now_s,
                "grabbed",
                Some(&link.media_id.to_string()),
                Some(&link.target.to_string()),
                Some(&id2),
                &format!("grabbed {} ({origin})", link.title),
                Some(&json!({ "release_ref": link.release_ref, "covers": covers, "replaces": link.replaces, "quality": link.quality.as_str(), "revision": link.revision, "left_out": left_out, "replaced_grabs": taken })),
            )?;
            tx.commit()?;
            Ok(Ok(taken))
        })
        .await?;
    let taken = match result {
        Ok(t) => t,
        Err((code, msg)) => return Err(refused(code, msg)),
    };
    for old in &taken {
        remove_superseded(st, old).await;
    }
    drop(_guard);
    st.reload_index().await?;
    st.worker.notify.notify_one();
    let id3 = id.clone();
    let mut grab = st
        .store
        .with(move |c| get(c, &id3))
        .await?
        .expect("just inserted");
    grab.replaced = taken;
    Ok(grab)
}

/// A season pack's grab for fewer episodes than the season: the episodes whose files the
/// embedded engine fetches. `None` for everything else (all files, as before).
fn pack_selection(st: &AppState, g: &Grab) -> Option<crate::qbit::FileSelection> {
    if !g.full_season || g.targets.is_empty() {
        return None;
    }
    let targets: Vec<MediaId> = g.targets.iter().map(|t| t.target).collect();
    let (known, titles) = match g.media_id {
        MediaId::Series(key) => st
            .index()
            .series(key)
            .map(|s| {
                let known = s
                    .episodes
                    .iter()
                    .flatten()
                    .map(|e| library::episode_id(g.media_id, e.season, e.number))
                    .collect();
                (known, crate::ingest::titles_of(s))
            })
            .unwrap_or_default(),
        MediaId::Movie { .. } | MediaId::Season(..) | MediaId::Episode(..) | MediaId::Event(_) => {
            Default::default()
        }
    };
    targets
        .iter()
        .all(|t| matches!(t, MediaId::Episode(..)))
        .then_some(crate::qbit::FileSelection {
            series: g.media_id,
            targets,
            known,
            titles,
        })
}

/// A season pack that is in the embedded engine for this grab (just added, or already there
/// for an earlier grab of the same torrent): its files for this grab's episodes are selected,
/// and an episode the pack has no file for is dropped from the grab (see `drop_targets`).
/// `Ok(false)`: the grab was failed (no file of the pack is for it) or the engine could not
/// be asked; nothing is confirmed.
async fn settle_pack(st: &AppState, qb: &Client, g: &Grab, now: OffsetDateTime) -> Result<bool> {
    let Some(sel) = pack_selection(st, g) else {
        return Ok(true);
    };
    let missing = match qb.settle_selection(&g.info_hash, &sel).await {
        Ok(m) => m,
        Err(crate::upstream::UpstreamError::BadResponse { reason })
            if reason.contains("invalid") =>
        {
            // The release is not picked again for this item; the torrent is not touched.
            fail(
                st,
                g,
                "invalid_torrent",
                &format!("{} {reason}", qb.label()),
                true,
                now,
            )
            .await?;
            return Ok(false);
        }
        Err(e) => {
            let next = ts(now + backoff(g.attempts));
            update(st, &g.id, "UPDATE grabs SET last_error = ?2, next_attempt_at = ?3, updated_at = ?4 WHERE id = ?1", vec![text(client_text(g, qb.label(), &e)), text(next), text(ts(now))]).await?;
            return Ok(false);
        }
    };
    if missing.is_empty() {
        return Ok(true);
    }
    let research = research_for_dropped(st, g, &missing, now);
    let (g2, now_s) = (g.clone(), ts(now));
    st.store
        .with(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            drop_targets(&tx, &g2, &missing, &research, &now_s)?;
            tx.commit()?;
            Ok(())
        })
        .await?;
    st.reload_index().await?;
    st.worker.notify.notify_one();
    Ok(true)
}

/// Whether the episodes of `g` that cannot be had from it are searched for again: the choice
/// `fail` makes for a failed download.
fn redownload(st: &AppState, g: &Grab) -> bool {
    let loaded = st.current();
    let policy = loaded
        .as_deref()
        .and_then(|l| l.settings.policy(policy_kind(g.media_id)));
    match g.origin.as_str() {
        "interactive" => policy.is_some_and(|p| p.redownload_failed_interactive),
        _ => policy.is_some_and(|p| p.redownload_failed),
    }
}

/// What to search for after `dropped` episodes left `g` (see `drop_targets`): per episode what
/// `research_target` picks for a failure, once each; nothing when failures are not searched
/// for again.
pub fn research_for_dropped(
    st: &AppState,
    g: &Grab,
    dropped: &[MediaId],
    now: OffsetDateTime,
) -> Vec<MediaId> {
    if dropped.is_empty() || !redownload(st, g) {
        return vec![];
    }
    let index = st.index();
    let mut out: Vec<MediaId> = vec![];
    for d in dropped {
        let mut one = g.clone();
        one.target = *d;
        let t = research_target(&index, &one, now);
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// Takes episodes out of a grab because the download has no file for them: they stop counting
/// as covered (so they are wanted again, and the web app no longer shows them on their way),
/// the history says so, and the release is blocklisted for the series so that no search picks
/// it again for them, then `research` is queued. The blocklist is keyed by the series, and
/// there is no narrower key; that is harmless here because every episode the download can
/// supply is already part of this grab or owned, and an entry can be removed
/// (`DELETE /api/v1/blocklist/{id}`). Part of the caller's transaction.
pub fn drop_targets(
    tx: &Connection,
    g: &Grab,
    dropped: &[MediaId],
    research: &[MediaId],
    now_s: &str,
) -> Result<()> {
    if dropped.is_empty() {
        return Ok(());
    }
    for d in dropped {
        tx.execute(
            "DELETE FROM grab_targets WHERE grab_id = ?1 AND target = ?2",
            params![g.id, d.to_string()],
        )?;
    }
    let (media_s, target_s) = (g.media_id.to_string(), g.target.to_string());
    let list = dropped
        .iter()
        .map(|d| match d {
            MediaId::Episode(_, s, n) => format!("S{s:02}E{n:02}"),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    tx.execute(
        "INSERT OR IGNORE INTO blocklist (media_id, release_ref, info_hash, title, reason, grab_id, created_at) VALUES (?1, ?2, ?3, ?4, 'no_episode_file', ?5, ?6)",
        params![media_s, g.release_ref, g.info_hash, g.title, g.id, now_s],
    )?;
    library::event(
        tx,
        now_s,
        "target_dropped",
        Some(&media_s),
        Some(&target_s),
        Some(&g.id),
        &format!(
            "{}: {list} isn't in this download's files; Arr will look for it elsewhere",
            g.title
        ),
        Some(&json!({ "dropped": dropped, "research": research, "blocklisted": true })),
    )?;
    for r in research {
        crate::worker::queue_command(tx, "search", Some(*r), now_s)?;
    }
    Ok(())
}

/// Right after a season pack took over `id`: removes its torrent and incomplete data the way
/// a cancel with removal does (journaled, never touching library files). Best effort: a
/// failure leaves the grab with `cleanup = 'seeding'`, and the cleanup pass tries again.
/// Called with the grab lock held.
async fn remove_superseded(st: &AppState, id: &str) {
    let Ok(g) = load(st, id).await else { return };
    if g.cleanup != "seeding" || st.client.is_none() {
        return;
    }
    let Ok(Some(t)) = our_torrent(st, &g).await else {
        return;
    };
    // (complete by now: its seed goal is the cleanup pass's to judge)
    if t.progress >= 1.0 {
        return;
    }
    // (shared with another download: the cleanup pass looks at it again)
    if !matches!(other_use(st, &g, Some(&t), None).await, Ok(None)) {
        return;
    }
    if let Ok(files) = prepare_removal(st, &g, &t).await {
        let _ = journal_removal(
            st,
            &g,
            &files,
            "replaced by a healthier season pack; removing the torrent and its incomplete data",
            OffsetDateTime::now_utc(),
        )
        .await;
    }
}

/// Identity of a managed item (movie or series) from the current index.
#[deny(clippy::wildcard_enum_match_arm)]
pub fn identity_of(st: &AppState, media: MediaId) -> Option<crate::identity::Identity> {
    let index = st.index();
    match media {
        MediaId::Movie { tmdb } => index.movie(tmdb).map(crate::identity::Identity::movie),
        MediaId::Series(k) | MediaId::Season(k, _) | MediaId::Episode(k, _, _) => {
            index.series(k).map(crate::identity::Identity::series)
        }
        // A sport event has no catalogue identity; its payload is judged by the sport
        // matcher (`sport::pick::payload_contradiction`).
        MediaId::Event(_) => None,
    }
}

/// The sport counterpart of `payload_contradiction`: the payload's own names judged by the sport
/// matcher against the stored event. Only a positive contradiction counts.
async fn event_contradiction(
    st: &AppState,
    e: crate::ids::EventRef,
    payload: &Payload,
) -> Option<crate::sport::reason::Reason> {
    // (the torrent's own name and every file; the sport check counts the videos too)
    let (torrent_name, all_files): (Option<String>, Vec<String>) = match payload {
        Payload::Torrent(t) => {
            let (name, files) = crate::torrent::names(t).ok()?;
            (Some(name), files)
        }
        Payload::Magnet(m) => {
            let url = reqwest::Url::parse(m).ok()?;
            (
                url.query_pairs()
                    .find(|(k, _)| k == "dn")
                    .map(|(_, v)| v.into_owned()),
                vec![],
            )
        }
    };
    let id = e.event_id();
    let league = e.league;
    let _ = league;
    let (ev, known) = st
        .store
        .with(move |c| {
            let ev = crate::sport::data::event(c, &id)?;
            let known = match &ev {
                Some(ev) => crate::sport::get::known_for(c, ev)?,
                None => Default::default(),
            };
            Ok((ev, known))
        })
        .await
        .ok()?;
    let ev = ev?;
    match crate::sport::get::judge_payload(&ev, &known, torrent_name.as_deref(), &all_files, e.part)
    {
        crate::sport::get::PayloadCheck::Fine => None,
        crate::sport::get::PayloadCheck::Contradicts(why) => Some(why),
        crate::sport::get::PayloadCheck::SeveralVideos => {
            Some(crate::sport::reason::Reason::SeveralVideos)
        }
    }
}

/// A contradiction between the payload's own names (torrent name and video files, or a
/// magnet's display name) and the item.
fn payload_contradiction(st: &AppState, media: MediaId, payload: &Payload) -> Option<String> {
    let id = identity_of(st, media)?;
    match payload {
        Payload::Torrent(t) => {
            let (name, files) = crate::torrent::names(t).ok()?;
            if let Some(why) = id.contradiction([name.as_str()]) {
                return Some(why);
            }
            files
                .iter()
                .filter(|f| {
                    f.rsplit_once('.').is_some_and(|(_, e)| {
                        crate::ingest::VIDEO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str())
                    })
                })
                .find_map(|f| id.contradiction(f.split('/')))
        }
        Payload::Magnet(m) => {
            let url = reqwest::Url::parse(m).ok()?;
            let dn = url
                .query_pairs()
                .find(|(k, _)| k == "dn")
                .map(|(_, v)| v.into_owned())?;
            id.contradiction([dn.as_str()])
        }
    }
}

// ------------------------------------------------------------------ submission

/// How messages name the configured download client.
fn client_name(st: &AppState) -> &'static str {
    match st.client.as_deref() {
        Some(c) if c.embedded_semantics() => "the embedded engine",
        _ => "qBittorrent",
    }
}

fn ours(t: &TorrentInfo, g: &Grab, post_import: Option<&str>) -> bool {
    (t.category == g.category || post_import.is_some_and(|p| t.category == p)) && t.has_tag(TAG)
}

async fn update(
    st: &AppState,
    id: &str,
    sql: &'static str,
    args: Vec<rusqlite::types::Value>,
) -> Result<()> {
    let id = id.to_string();
    st.store
        .with(move |c| {
            let mut all: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(id.clone())];
            all.extend(args);
            c.execute(sql, rusqlite::params_from_iter(all))?;
            // Every write of a grab's `last_error` or clean-up detail goes through here: for a
            // sport grab whatever was written is swapped for event-safe text (the real text is
            // logged), because it can carry what a client or the engine said about the
            // torrent's own names.
            if sql.contains("last_error = ?") || sql.contains("cleanup_detail = ?") {
                let seen: Option<(Option<String>, Option<String>)> = c
                    .query_row(
                        "SELECT last_error, cleanup_detail FROM grabs WHERE id = ?1 AND media_id LIKE 'event:%'",
                        [&id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                if let Some((err, detail)) = seen {
                    tracing::debug!(grab = %id, ?err, ?detail, "sport grab text written");
                    if let Some(e) = err.filter(|_| sql.contains("last_error = ?")) {
                        c.execute(
                            "UPDATE grabs SET last_error = ?2 WHERE id = ?1",
                            params![id, crate::sport::reason::classify(&e)],
                        )?;
                    }
                    if let Some(d) = detail.filter(|_| sql.contains("cleanup_detail = ?")) {
                        c.execute(
                            "UPDATE grabs SET cleanup_detail = ?2 WHERE id = ?1",
                            params![id, crate::sport::reason::classify(&d)],
                        )?;
                    }
                }
            }
            Ok(())
        })
        .await
}

fn text(s: impl Into<String>) -> rusqlite::types::Value {
    rusqlite::types::Value::Text(s.into())
}

fn opt_text(s: Option<String>) -> rusqlite::types::Value {
    s.map(rusqlite::types::Value::Text)
        .unwrap_or(rusqlite::types::Value::Null)
}

fn backoff(attempts: i64) -> Duration {
    Duration::from_secs((30u64 << attempts.clamp(0, 8) as u32).min(3600))
}

async fn record_event(
    st: &AppState,
    g: &Grab,
    kind: &'static str,
    message: String,
    data: Option<serde_json::Value>,
) -> Result<()> {
    let (media, target, id) = (g.media_id.to_string(), g.target.to_string(), g.id.clone());
    let now = ts(OffsetDateTime::now_utc());
    st.store
        .with(move |c| {
            library::event(
                c,
                &now,
                kind,
                Some(&media),
                Some(&target),
                Some(&id),
                &message,
                data.as_ref(),
            )
        })
        .await
}

/// How long a download makes no progress before it stops holding an active-download slot.
/// It is also how long a download must be idle before a season pack may replace it.
pub const IDLE_SLOT_AFTER: Duration = Duration::from_secs(300);

/// Whether a season pack may replace this active grab. Only an automatic, single-episode
/// grab qualifies, and only while it has nothing to lose: it is still in the outbox
/// (`queued`), waiting for magnet metadata (`unconfirmed`), or downloading with no progress
/// for `IDLE_SLOT_AFTER`. A grab the user paused or chose, another pack, or one that is
/// making progress or finishing (`completed`, `importing`, `import_blocked`) is kept.
fn replaceable_by_pack(g: &GrabFacts, now: OffsetDateTime) -> bool {
    g.origin == "automatic"
        && !g.full_season
        && !g.user_paused
        && g.target_count == 1
        && match g.state {
            "queued" | "unconfirmed" => true,
            "downloading" => {
                g.client_state != Some("paused")
                    && since(g.stalled_since, now).is_some_and(|d| d >= IDLE_SLOT_AFTER)
            }
            _ => false,
        }
}

/// What the pack rule needs to know about an active grab.
struct GrabFacts<'a> {
    origin: &'a str,
    state: &'a str,
    user_paused: bool,
    full_season: bool,
    target_count: i64,
    stalled_since: Option<&'a str>,
    client_state: Option<&'a str>,
}

/// An active grab covering a target: its id, and whether a season pack may replace it.
#[derive(Debug, Clone)]
pub struct ActiveCover {
    pub target: String,
    pub grab_id: String,
    pub replaceable: bool,
}

/// Every active grab's targets (or just `target`'s), each with its replaceable verdict.
pub fn active_covers(
    c: &Connection,
    now: OffsetDateTime,
    target: Option<&str>,
) -> Result<Vec<ActiveCover>> {
    let mut stmt = c.prepare(
        "SELECT t.target, g.id, g.origin, g.state, g.user_paused, g.full_season, g.stalled_since, g.client_state,
                (SELECT COUNT(*) FROM grab_targets x WHERE x.grab_id = g.id)
         FROM grab_targets t JOIN grabs g ON g.id = t.grab_id
         WHERE g.active = 1 AND (?1 IS NULL OR t.target = ?1)",
    )?;
    let rows = stmt.query_map([target], |r| {
        let (origin, state, paused, full, stalled, client, n) = (
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, bool>(4)?,
            r.get::<_, bool>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<String>>(7)?,
            r.get::<_, i64>(8)?,
        );
        Ok(ActiveCover {
            target: r.get(0)?,
            grab_id: r.get(1)?,
            replaceable: replaceable_by_pack(
                &GrabFacts {
                    origin: &origin,
                    state: &state,
                    user_paused: paused,
                    full_season: full,
                    target_count: n,
                    stalled_since: stalled.as_deref(),
                    client_state: client.as_deref(),
                },
                now,
            ),
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// Whether the embedded engine has room to start one more queued grab. `rows` are the active
/// grabs in `downloading` or `unconfirmed` that do not have everything yet (one waiting for its
/// piece check has: it downloads nothing), as `(state, stalled_since, paused)`.
///
/// A download that has made no progress for `IDLE_SLOT_AFTER` (dead swarm, no peers), a paused
/// one and a grab still waiting for its magnet metadata (`unconfirmed`) do not use one of the
/// `cap` slots, so one dead release no longer blocks the queue. A hard ceiling of `2 * cap`
/// torrents that are not complete (idle, paused and unconfirmed ones included) keeps the engine
/// from collecting an unbounded number. Only grabs already chosen are ever submitted.
fn slot_free(rows: &[(String, Option<String>, bool)], cap: usize, now: OffsetDateTime) -> bool {
    let counted = rows
        .iter()
        .filter(|(state, stalled, paused)| {
            state == "downloading"
                && !paused
                && since(stalled.as_deref(), now).is_none_or(|d| d < IDLE_SLOT_AFTER)
        })
        .count();
    counted < cap && rows.len() < cap.saturating_mul(2)
}

/// Submits due grabs (`queued`, or `unconfirmed` awaiting reconciliation). Returns how many
/// were confirmed in the client.
pub async fn submit_due(st: &AppState, now: OffsetDateTime) -> Result<usize> {
    let Some(qb) = st.client.clone() else {
        return Ok(0);
    };
    // The embedded engine has no queue of its own: grabs beyond its active-download limit
    // wait in the outbox (no attempt is counted).
    let cap = st
        .cfg
        .embedded
        .as_ref()
        .filter(|_| qb.embedded_semantics())
        .map(|e| e.max_active_downloads);
    let now_s = ts(now);
    let due = st
        .store
        // (those awaiting an answer first: they can hold the slots the queued ones wait for)
        .with(move |c| select(c, "active = 1 AND state IN ('queued', 'unconfirmed') AND next_attempt_at <= ?1 ORDER BY state = 'queued', created_at, rowid LIMIT 20", &[&now_s]))
        .await?;
    retry_late_adds(st, &qb, now).await?;
    let mut confirmed = 0;
    for g in due {
        let (g, add) = {
            let _guard = st.worker.grabs.lock().await;
            // Re-read under the lock: a user action may have changed it.
            let id = g.id.clone();
            let Some(g) = st.store.with(move |c| get(c, &id)).await? else {
                continue;
            };
            if !matches!(g.state.as_str(), "queued" | "unconfirmed") {
                continue;
            }
            if g.state == "queued"
                && let Some(cap) = cap
            {
                let rows: Vec<(String, Option<String>, bool)> = st
                    .store
                    .with(|c| {
                        let mut stmt = c.prepare(
                            "SELECT state, stalled_since, user_paused OR client_state IS 'paused' FROM grabs WHERE active = 1 AND state IN ('downloading', 'unconfirmed') AND COALESCE(last_progress, 0) < 1.0",
                        )?;
                        let rows = stmt
                            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        Ok(rows)
                    })
                    .await?;
                if !slot_free(&rows, cap, now) {
                    continue;
                }
            }
            match prepare_submit(st, &qb, &g, now).await? {
                Submit::Done(done) => {
                    confirmed += usize::from(done);
                    continue;
                }
                Submit::Add(add) => (g, add),
            }
        };
        // The add can wait minutes (a magnet's metadata), so the grab lock is not held for it:
        // pausing, cancelling and the other actions go on meanwhile. The grab is leased to this
        // submission, and its outcome is applied only if the grab is still leased afterwards.
        let answer = qb.add(&add.req).await;
        // 3. Verify by hash whatever the answer was.
        let verified = lookup(&qb, &g.info_hash).await;
        let found = verified.clone().flatten();
        let _guard = st.worker.grabs.lock().await;
        if !still_submitting(st, &g.id).await? {
            // Only an add the client turned down is known to have left nothing behind: one it
            // took, or whose outcome is unknown, may still show up later.
            let nothing_added = match &answer {
                Ok(false) => true,
                Ok(true) => false,
                Err(e) => {
                    let text = e.describe();
                    text.contains("invalid") || crate::upstream::describes_missing_metadata(&text)
                }
            };
            if !taken_by_another(st, &g).await?
                && !abandon_add(&qb, &g, verified, add.post.as_deref(), nothing_added).await
            {
                // Checked and removed again on a later pass (see `retry_late_adds`); a torrent
                // still not there counts as never added once the grace period is over.
                // The grace period starts now, not when this pass began (a slow pass, a slow add).
                let start = now.max(OffsetDateTime::now_utc());
                let (id, until) = (g.id.clone(), ts(start + LATE_ADD_GRACE));
                st.store
                    .with(move |c| {
                        c.execute(
                            "UPDATE grabs SET lease_owner = ?2, lease_until = ?3 WHERE id = ?1",
                            params![id, LATE_ADD, until],
                        )?;
                        Ok(())
                    })
                    .await?;
            }
            continue;
        }
        if finish_submit(st, &qb, &g, add, answer, found, now).await? {
            confirmed += 1;
        }
    }
    Ok(confirmed)
}

/// What a submission does next: nothing more (confirmed or not), or an add to send.
enum Submit {
    Done(bool),
    Add(Box<PendingAdd>),
}

struct PendingAdd {
    req: AddRequest,
    policy: ClientPolicy,
    post: Option<String>,
}

/// Whether the grab is still `unconfirmed` and leased to this process's submission (a cancel
/// or other change while the add was in flight clears the lease).
async fn still_submitting(st: &AppState, id: &str) -> Result<bool> {
    let (id, me) = (id.to_string(), st.worker.instance.clone());
    st.store
        .with(move |c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM grabs WHERE id = ?1 AND state = 'unconfirmed' AND lease_owner = ?2)",
                params![id, me],
                |r| r.get(0),
            )?)
        })
        .await
}

/// Marks a grab whose add finished after it was cancelled (or otherwise taken off it) while
/// the torrent the add may have left in the client is not yet known to be gone.
const LATE_ADD: &str = "late_add";

/// How long an add the client took (or may have taken) can stay out of sight before its
/// absence counts as nothing having been added (a magnet's metadata can take minutes).
const LATE_ADD_GRACE: Duration = Duration::from_secs(30 * 60);

/// Whether another active download of the same torrent owns it now (it is left to that one).
async fn taken_by_another(st: &AppState, g: &Grab) -> Result<bool> {
    let (hash, gid) = (g.info_hash.clone(), g.id.clone());
    st.store
        .with(move |c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM grabs WHERE info_hash = ?1 AND active = 1 AND id != ?2)",
                params![hash, gid],
                |r| r.get(0),
            )?)
        })
        .await
}

/// What another download still wants a torrent for (see `other_use`).
enum OtherUse {
    /// It is going: waiting to be sent, downloading or importing. `unsent`: nothing of it is in
    /// the client yet (the embedded engine has added a torrent once the add answers).
    Going { unsent: bool },
    /// It is finished, and its torrent is still seeding or kept on purpose.
    Finished,
}

/// Why a torrent stays when one of the downloads that share it is done with it.
const OTHER_USE: &str =
    "another download of the same torrent still uses it, so the torrent and its data are kept";

/// Whether another download needs `g`'s torrent: one torrent can serve several items (a season
/// pack grabbed again for other episodes, the parts of a sport event). One that is going always
/// does. A finished one does while its clean-up is off, blocked or was declined, and while its
/// own share limit and seed goal are not known to be met; one that failed (its import) or was
/// replaced owes that seeding too, unless it was incomplete. So does one that was cancelled and
/// kept, until the torrent is grabbed again with nothing else using it (`enqueue`). `t` is the torrent as the
/// client reports it, `None` when the client no longer has it (then nothing is left to seed).
async fn other_use(
    st: &AppState,
    g: &Grab,
    t: Option<&TorrentInfo>,
    prefs: Option<&Preferences>,
) -> Result<Option<OtherUse>> {
    let (hash, gid) = (g.info_hash.clone(), g.id.clone());
    let others = st
        .store
        .with(move |c| {
            select(
                c,
                "info_hash = ?1 AND id != ?2 AND (active = 1 OR cleanup = 'seeding' OR (state IN ('imported', 'failed') AND cleanup IN ('disabled', 'blocked', 'kept')) OR (state = 'cancelled' AND cleanup = 'kept' AND submitted_at IS NOT NULL)) ORDER BY active DESC",
                &[&hash, &gid],
            )
        })
        .await?;
    let engine = st.client.as_ref().is_some_and(|qb| qb.embedded_semantics());
    for o in others {
        if o.active {
            return Ok(Some(OtherUse::Going {
                unsent: o.state == "queued" || (engine && o.state == "unconfirmed"),
            }));
        }
        // (a download that failed incomplete owes nothing)
        if o.state == "failed" && o.completed_at.is_none() && o.progress.is_none_or(|p| p < 1.0) {
            continue;
        }
        if o.cleanup != "seeding" {
            return Ok(Some(OtherUse::Finished));
        }
        if let Some(t) = t
            && (o.state != "cancelled" || t.progress >= 1.0)
        {
            let secs = seeding_secs(st, t).await;
            let goal = (o.seed_ratio, o.seed_time_minutes);
            if !matches!(
                seed_criteria(t, secs, prefs, goal.0, goal.1, false),
                Seed::Met { .. }
            ) {
                return Ok(Some(OtherUse::Finished));
            }
        }
    }
    Ok(None)
}

/// The client's torrent with this hash: `None` when the client did not answer.
async fn lookup(qb: &Client, hash: &str) -> Option<Option<TorrentInfo>> {
    let list = qb.info(&[hash.to_string()]).await.ok()?;
    Some(list.into_iter().find(|t| t.hash.eq_ignore_ascii_case(hash)))
}

/// An add that finished after its grab was cancelled (or otherwise taken off it): a torrent
/// it left in the client is removed again (its data is kept: nothing about it was checked for
/// removal), and nothing about it is recorded on the grab. Returns whether that is settled
/// (the torrent is gone or not ours); otherwise it is tried again on a later pass. A torrent
/// not there settles it only when `absent_settles` (the add left nothing, or the grace period
/// for one to show up is over).
async fn abandon_add(
    qb: &Client,
    g: &Grab,
    verified: Option<Option<TorrentInfo>>,
    post: Option<&str>,
    absent_settles: bool,
) -> bool {
    let t = match verified {
        None => {
            tracing::warn!(grab = %g.id, "the download changed while it was being added; {} did not answer, so the added torrent is checked again later", qb.label());
            return false;
        }
        Some(None) if !absent_settles => {
            tracing::info!(grab = %g.id, "the download changed while it was being added; the added torrent is not in {} yet, so it is checked again later", qb.label());
            return false;
        }
        Some(found) => match found.filter(|t| ours(t, g, post)) {
            Some(t) => t,
            None => {
                tracing::info!(grab = %g.id, "the download changed while it was being added; nothing was left to remove");
                return true;
            }
        },
    };
    match qb.delete(&t.hash, false).await {
        Ok(()) => {
            tracing::info!(grab = %g.id, "the download changed while it was being added; the added torrent was removed again");
            true
        }
        Err(e) => {
            tracing::warn!(grab = %g.id, "the download changed while it was being added; removing the added torrent failed ({} {}); tried again later", qb.label(), e.describe());
            false
        }
    }
}

/// Retries removing the torrents of adds that finished after their grab was cancelled.
async fn retry_late_adds(st: &AppState, qb: &Client, now: OffsetDateTime) -> Result<()> {
    let late = st
        .store
        .with(|c| select(c, "lease_owner = ?1", &[&LATE_ADD]))
        .await?;
    let now_s = ts(now);
    for g in late {
        let _guard = st.worker.grabs.lock().await;
        let (gid, now_s) = (g.id.clone(), now_s.clone());
        let grace_over: bool = st
            .store
            .with(move |c| {
                Ok(c.query_row(
                    "SELECT lease_until IS NULL OR lease_until <= ?2 FROM grabs WHERE id = ?1",
                    params![gid, now_s],
                    |r| r.get(0),
                )?)
            })
            .await?;
        // A download of the same torrent started since owns it now: it is left to that one.
        if taken_by_another(st, &g).await?
            || abandon_add(
                qb,
                &g,
                lookup(qb, &g.info_hash).await,
                post_category(st, &g).as_deref(),
                grace_over,
            )
            .await
        {
            update(
                st,
                &g.id,
                "UPDATE grabs SET lease_owner = NULL, lease_until = NULL WHERE id = ?1 AND lease_owner = ?2",
                vec![text(LATE_ADD)],
            )
            .await?;
        }
    }
    Ok(())
}

/// Reconciles by hash and, when an add is needed, marks the grab `unconfirmed` and leased to
/// this submission (under the grab lock).
async fn prepare_submit(
    st: &AppState,
    qb: &Client,
    g: &Grab,
    now: OffsetDateTime,
) -> Result<Submit> {
    let name = client_name(st);
    let loaded = st.current();
    let settings = match loaded.as_deref() {
        Some(l) => &l.settings,
        None => return Ok(Submit::Done(false)),
    };
    let media = policy_kind(g.media_id);
    let post = client_policy(st, settings, media)
        .ok()
        .and_then(|p| p.post_import_category);
    // 1. Reconcile by hash before any add.
    let present = match qb.info(std::slice::from_ref(&g.info_hash)).await {
        Ok(list) => list
            .into_iter()
            .find(|t| t.hash.eq_ignore_ascii_case(&g.info_hash)),
        Err(e) => {
            let next = ts(now + backoff(g.attempts));
            update(st, &g.id, "UPDATE grabs SET last_error = ?2, next_attempt_at = ?3, updated_at = ?4 WHERE id = ?1", vec![text(client_text(g, qb.label(), &e)), text(next), text(ts(now))]).await?;
            return Ok(Submit::Done(false));
        }
    };
    if let Some(t) = present {
        if ours(&t, g, post.as_deref()) {
            if !settle_pack(st, qb, g, now).await? {
                return Ok(Submit::Done(false));
            }
            confirm(st, g, &t, now).await?;
            return Ok(Submit::Done(true));
        }
        // Same hash, not ours: never touch or adopt it.
        fail(st, g, "foreign_torrent", &format!("the torrent already exists in {name} under another category or without the unified-media tag; it is left untouched"), false, now).await?;
        return Ok(Submit::Done(false));
    }
    if g.attempts >= MAX_SUBMIT_ATTEMPTS {
        // A magnet whose metadata never arrived has no one sharing it: that is the release's
        // fault, so it is blocklisted. Any other reason (the client down, refusing, failing)
        // is not the release's fault and never blocklists.
        let dead = g
            .last_error
            .as_deref()
            .is_some_and(crate::upstream::describes_missing_metadata);
        let (code, blocklist) = if dead {
            ("no_metadata", true)
        } else {
            ("submission_failed", false)
        };
        fail(
            st,
            g,
            code,
            &format!(
                "{name} did not accept the torrent after {} attempts ({})",
                g.attempts,
                g.last_error.as_deref().unwrap_or("no detail")
            ),
            blocklist,
            now,
        )
        .await?;
        return Ok(Submit::Done(false));
    }
    // 2. Durable "in flight" marker before the add call, leased to this submission.
    update(
        st,
        &g.id,
        "UPDATE grabs SET state = 'unconfirmed', attempts = attempts + 1, next_attempt_at = ?2, updated_at = ?3, lease_owner = ?4, lease_until = ?2 WHERE id = ?1",
        vec![text(ts(now + backoff(g.attempts))), text(ts(now)), text(st.worker.instance.clone())],
    )
    .await?;
    let policy = match client_policy(st, settings, media) {
        Ok(p) => p,
        Err(e) => {
            update(
                st,
                &g.id,
                "UPDATE grabs SET last_error = ?2, lease_owner = NULL, lease_until = NULL WHERE id = ?1",
                vec![text(e)],
            )
            .await?;
            return Ok(Submit::Done(false));
        }
    };
    let id = g.id.clone();
    let payload = st.store.with(move |c| payload(c, &id)).await?;
    let req = AddRequest {
        payload,
        save_path: g.save_path.clone(),
        category: g.category.clone(),
        tags: TAG.into(),
        paused: policy.paused,
        ratio_limit: g.seed_ratio,
        seeding_time_limit_minutes: g.seed_time_minutes,
        sequential: policy.sequential,
        first_last_piece: policy.first_last,
        content_layout: policy.content_layout,
        select: pack_selection(st, g),
    };
    Ok(Submit::Add(Box::new(PendingAdd { req, policy, post })))
}

/// Applies an add's outcome (under the grab lock, the grab still leased to the submission).
async fn finish_submit(
    st: &AppState,
    qb: &Client,
    g: &Grab,
    add: Box<PendingAdd>,
    answer: Result<bool, UpstreamError>,
    found: Option<TorrentInfo>,
    now: OffsetDateTime,
) -> Result<bool> {
    let name = client_name(st);
    let PendingAdd { policy, post, .. } = *add;
    update(
        st,
        &g.id,
        "UPDATE grabs SET lease_owner = NULL, lease_until = NULL WHERE id = ?1",
        vec![],
    )
    .await?;
    match (answer, found) {
        (_, Some(t)) if ours(&t, g, post.as_deref()) => {
            if !settle_pack(st, qb, g, now).await? {
                return Ok(false);
            }
            if policy.force_start {
                let _ = qb.set_force_start(&g.info_hash).await;
            }
            confirm(st, g, &t, now).await?;
            Ok(true)
        }
        (_, Some(_)) => {
            fail(st, g, "foreign_torrent", "a torrent with this hash appeared under another category or without the unified-media tag; it is left untouched", false, now).await?;
            Ok(false)
        }
        (Ok(true), None) => {
            // Accepted but not visible yet (magnet metadata or a slow client): reconcile later.
            update(
                st,
                &g.id,
                "UPDATE grabs SET last_error = ?3, next_attempt_at = ?2 WHERE id = ?1",
                vec![
                    text(ts(now + Duration::from_secs(15))),
                    text(format!("accepted by {name}; waiting for it to appear")),
                ],
            )
            .await?;
            Ok(false)
        }
        (Ok(false), None) => {
            update(
                st,
                &g.id,
                "UPDATE grabs SET last_error = 'qBittorrent answered Fails.' WHERE id = ?1",
                vec![],
            )
            .await?;
            Ok(false)
        }
        (Err(e), None) => {
            let invalid = matches!(&e, crate::upstream::UpstreamError::BadResponse { reason } if reason.contains("invalid"));
            if invalid {
                fail(
                    st,
                    g,
                    "invalid_torrent",
                    &client_text(g, qb.label(), &e),
                    true,
                    now,
                )
                .await?;
            } else {
                update(
                    st,
                    &g.id,
                    "UPDATE grabs SET last_error = ?2 WHERE id = ?1",
                    vec![text(format!(
                        "add outcome unknown: {} {}; reconciling by hash",
                        qb.label(),
                        e.describe()
                    ))],
                )
                .await?;
            }
            Ok(false)
        }
    }
}

async fn confirm(st: &AppState, g: &Grab, t: &TorrentInfo, now: OffsetDateTime) -> Result<()> {
    if let Some(engine) = st.client.as_ref().and_then(|qb| qb.embedded()) {
        engine
            .raise_limits(&g.info_hash, g.seed_ratio, g.seed_time_minutes)
            .await
            .map_err(|e| anyhow::anyhow!("raising the share limits: {}", e.describe()))?;
    }
    update(
        st,
        &g.id,
        "UPDATE grabs SET state = 'downloading', submitted_at = COALESCE(submitted_at, ?2), updated_at = ?2, last_error = NULL, client_state = ?3, client_name = ?4, progress = ?5 WHERE id = ?1 AND state IN ('queued', 'unconfirmed')",
        vec![text(ts(now)), text(t.state().as_str()), text(t.name.chars().take(300).collect::<String>()), rusqlite::types::Value::Real(t.progress)],
    )
    .await?;
    record_event(
        st,
        g,
        "download_started",
        format!("{} accepted {}", client_name(st), g.title),
        None,
    )
    .await
}

// ------------------------------------------------------------------ failure

/// Marks a grab failed: inactive (coverage released), optionally blocklisted, the re-search
/// choice recorded from the imported policy, the torrent stopped if ours and incomplete, and
/// cleanup scheduled per `removeFailedDownloads` (never when files were imported).
pub async fn fail(
    st: &AppState,
    g: &Grab,
    code: &str,
    message: &str,
    blocklist: bool,
    now: OffsetDateTime,
) -> Result<()> {
    let media = policy_kind(g.media_id);
    let loaded = st.current();
    let policy = loaded.as_deref().and_then(|l| l.settings.policy(media));
    let research = (match g.origin.as_str() {
        "interactive" => policy.is_some_and(|p| p.redownload_failed_interactive),
        _ => policy.is_some_and(|p| p.redownload_failed),
    } && code != "foreign_torrent"
        && !crate::upstream::describes_files_in_the_way(message)
        // A payload that was not what it claimed (wrong item or quality) is replaced
        // automatically: the request still stands.
        || matches!(code, "wrong_payload" | "wrong_quality" | "wrong_language"))
        // Nothing is searched for a sport event automatically in this phase: the person is
        // offered "Find another copy".
        && !matches!(g.media_id, MediaId::Event(_));
    let cleanup = if code == "foreign_torrent"
        || code == "submission_failed"
        || code == "no_metadata"
        || g.submitted_at.is_none()
    {
        ("none", None)
    } else if g.imported_files > 0 {
        (
            "kept",
            Some("files from this download were imported; its data is kept".to_string()),
        )
    } else if g.remove_failed {
        (
            "seeding",
            Some(
                "removeFailedDownloads: removal pending the ownership and seeding checks"
                    .to_string(),
            ),
        )
    } else {
        ("disabled", Some("removeFailedDownloads is off (or [execution] download_cleanup = false); the download is kept".to_string()))
    };
    let (id, media_s, target_s, release_ref, hash, title) = (
        g.id.clone(),
        g.media_id.to_string(),
        g.target.to_string(),
        g.release_ref.clone(),
        g.info_hash.clone(),
        g.title.clone(),
    );
    // A sport download's reasons are shown from the event and the code, never from what a client
    // or the engine said (it can carry the torrent's own names). The codes the import raises
    // itself carry sentences built from the stored event and are kept.
    let message = match g.media_id {
        MediaId::Event(_) => {
            // An event's reason is a typed value: the import's own is kept, the rest is the one
            // its failure code stands for. What a client or the engine said goes to the log.
            if crate::sport::reason::Reason::decode(message).is_none() {
                tracing::warn!(grab = %g.id, code, "sport download failed: {message}");
                crate::sport::reason::Reason::from_code(code).encode()
            } else {
                message.to_string()
            }
        }
        MediaId::Movie { .. } | MediaId::Series(_) | MediaId::Season(..) | MediaId::Episode(..) => {
            message.to_string()
        }
    };
    let is_event = matches!(g.media_id, MediaId::Event(_));
    let (code_s, message_s) = (code.to_string(), message);
    let target = research_target(&st.index(), g, now);
    let now_s = ts(now);
    st.store
        .with(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let n = tx.execute(
                "UPDATE grabs SET state = 'failed', active = 0, failure = ?2, last_error = ?3, retry = ?4, cleanup = ?5, cleanup_detail = ?6, updated_at = ?7, lease_owner = NULL, lease_until = NULL WHERE id = ?1 AND active = 1",
                params![id, code_s, message_s, if research { "research" } else { "none" }, cleanup.0, cleanup.1, now_s],
            )?;
            if n == 0 {
                return Ok(());
            }
            if blocklist {
                tx.execute(
                    "INSERT OR IGNORE INTO blocklist (media_id, release_ref, info_hash, title, reason, grab_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![media_s, release_ref, hash, title, code_s, id, now_s],
                )?;
            }
            library::event(&tx, &now_s, "download_failed", Some(&media_s), Some(&target_s), Some(&id), &if is_event { message_s.clone() } else { format!("{title}: {message_s}") }, Some(&json!({ "failure": code_s, "blocklisted": blocklist, "research": research })))?;
            if research {
                crate::worker::queue_command(&tx, "search", Some(target), &now_s)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
    if let Some(qb) = &st.client
        && g.submitted_at.is_some()
        && code != "foreign_torrent"
        && let Ok(list) = qb.info(std::slice::from_ref(&g.info_hash)).await
        && let Some(t) = list
            .into_iter()
            .find(|t| t.hash.eq_ignore_ascii_case(&g.info_hash))
        && ours(&t, g, None)
        && t.progress < 1.0
    {
        let _ = qb.pause(&g.info_hash).await;
    }
    st.reload_index().await?;
    st.worker.notify.notify_one();
    Ok(())
}

// ------------------------------------------------------------------ polling

/// Polls the client for every active grab and maps states; completes, fails or releases.
/// A client outage changes nothing (no absence or stall is inferred without an answer), and
/// time without an answer does not count as time without progress.
pub async fn poll(
    st: &AppState,
    now: OffsetDateTime,
    stall_timeout: Duration,
) -> Result<PollReport> {
    let mut report = PollReport::default();
    let Some(qb) = st.client.clone() else {
        return Ok(report);
    };
    let grabs = st
        .store
        .with(|c| select(c, "active = 1 AND state IN ('downloading', 'completed', 'import_blocked') ORDER BY created_at", &[]))
        .await?;
    let ids: Vec<String> = grabs.iter().map(|g| g.id.clone()).collect();
    st.worker.keep_rates(&ids);
    if grabs.is_empty() {
        return Ok(report);
    }
    let hashes: Vec<String> = grabs.iter().map(|g| g.info_hash.clone()).collect();
    let mut infos: HashMap<String, TorrentInfo> = HashMap::new();
    for chunk in hashes.chunks(50) {
        match qb.info(chunk).await {
            Ok(list) => infos.extend(list.into_iter().map(|t| (t.hash.to_ascii_lowercase(), t))),
            Err(e) => {
                st.worker.client_unanswered();
                report.client_error = Some(format!("{} {}", qb.label(), e.describe()));
                return Ok(report);
            }
        }
    }
    let clocks = grabs
        .iter()
        .any(|g| g.stalled_since.is_some() || g.problem_since.is_some());
    let unobserved = unanswered_time(st, now, clocks).await?;
    let post = st.current().map(|l| {
        let m = client_policy(st, &l.settings, MediaKind::Movie)
            .ok()
            .and_then(|p| p.post_import_category);
        let s = client_policy(st, &l.settings, MediaKind::Series)
            .ok()
            .and_then(|p| p.post_import_category);
        (m, s)
    });
    for g in grabs {
        let _guard = st.worker.grabs.lock().await;
        let gid = g.id.clone();
        let Some(g) = st.store.with(move |c| get(c, &gid)).await? else {
            continue;
        };
        if !g.active {
            continue;
        }
        report.polled += 1;
        let post_cat = post
            .as_ref()
            .and_then(|(m, s)| match policy_kind(g.media_id) {
                MediaKind::Movie => m.clone(),
                MediaKind::Series => s.clone(),
            });
        let Some(t) = infos.get(&g.info_hash) else {
            match since(g.absent_since.as_deref(), now) {
                None => {
                    update(
                        st,
                        &g.id,
                        "UPDATE grabs SET absent_since = ?2, problem_since = NULL, updated_at = ?2 WHERE id = ?1",
                        vec![text(ts(now))],
                    )
                    .await?;
                }
                Some(d) if d >= ABSENT_GRACE => {
                    fail(
                        st,
                        &g,
                        "removed_from_client",
                        &format!(
                            "the torrent was removed from {} outside arr",
                            client_name(st)
                        ),
                        false,
                        now,
                    )
                    .await?;
                    report.failed += 1;
                }
                Some(_) => {}
            }
            continue;
        };
        if !ours(t, &g, post_cat.as_deref()) {
            release(st, &g, &format!("the torrent's category or unified-media tag was changed in {}; it is no longer managed", client_name(st)), now).await?;
            report.released += 1;
            continue;
        }
        let state = t.state();
        // The time left on a download is worked out from its rate, only while it is moving.
        if state == ClientState::Downloading && !g.user_paused && t.dlspeed > 0 {
            st.worker.note_rate(&g.id, t.dlspeed, t.amount_left);
        } else {
            st.worker.clear_rate(&g.id);
        }
        // Progress since the previous poll (the first observation has no baseline).
        let progressed = g.last_progress.is_some_and(|p| t.progress > p + 1e-9);
        // (time without an answer counts neither as no progress nor as a lasting problem)
        let observed = |since: &Option<String>| {
            if unobserved.is_zero() {
                return since.clone();
            }
            since
                .as_deref()
                .and_then(parse_ts)
                .map(|t| ts((t + unobserved).min(now)))
        };
        let mut stalled_since = observed(&g.stalled_since);
        // (a problem that went away, or became another one, starts from zero)
        let mut problem_since = observed(&g.problem_since).filter(|_| {
            matches!(state, ClientState::Error | ClientState::MissingFiles)
                && g.client_state.as_deref() == Some(state.as_str())
        });
        match state {
            // No progress while downloading, whatever the label: connected peers that deliver
            // no data (or none that completes a piece) are not progress. Pause, queueing,
            // checking, moving and completion reset the clock below; progress resets it.
            ClientState::Downloading | ClientState::Stalled | ClientState::FetchingMetadata
                if !progressed =>
            {
                stalled_since.get_or_insert_with(|| ts(now));
            }
            ClientState::Error | ClientState::MissingFiles => {
                stalled_since = None;
                problem_since.get_or_insert_with(|| ts(now));
            }
            _ => stalled_since = None,
        }
        if progressed {
            stalled_since = None;
        }
        update(
            st,
            &g.id,
            "UPDATE grabs SET progress = ?2, client_state = ?3, client_name = ?4, last_progress = ?2, stalled_since = ?5, problem_since = ?6, absent_since = NULL, updated_at = ?7 WHERE id = ?1
             AND (progress, client_state, client_name, last_progress, stalled_since, problem_since, absent_since) IS NOT (?2, ?3, ?4, ?2, ?5, ?6, NULL)",
            vec![
                rusqlite::types::Value::Real(t.progress),
                text(state.as_str()),
                text(t.name.chars().take(300).collect::<String>()),
                opt_text(stalled_since.clone()),
                opt_text(problem_since.clone()),
                text(ts(now)),
            ],
        )
        .await?;
        if g.state == "downloading" {
            // (the engine's check of the finished files waits for a drive that cannot be read)
            if let Some(trouble) = qb.embedded().map(|e| e.check_trouble(&g.info_hash))
                && trouble != g.last_error
            {
                update(
                    st,
                    &g.id,
                    "UPDATE grabs SET last_error = ?2 WHERE id = ?1",
                    vec![opt_text(trouble)],
                )
                .await?;
            }
            if let Some(d) = since(problem_since.as_deref(), now)
                && d >= ERROR_GRACE
            {
                let (code, blocklist) = if state == ClientState::MissingFiles {
                    ("missing_files", false)
                } else {
                    ("client_error", true)
                };
                fail(
                    st,
                    &g,
                    code,
                    &format!(
                        "{} reported {} for {} min",
                        client_name(st),
                        state.as_str(),
                        d.as_secs() / 60
                    ),
                    blocklist,
                    now,
                )
                .await?;
                report.failed += 1;
                continue;
            }
            if let Some(d) = since(stalled_since.as_deref(), now)
                && d >= stall_timeout
                && !g.user_paused
            {
                fail(
                    st,
                    &g,
                    "stalled",
                    &format!(
                        "no download progress for {} min ({})",
                        d.as_secs() / 60,
                        state.as_str()
                    ),
                    true,
                    now,
                )
                .await?;
                report.failed += 1;
                continue;
            }
            if state.complete() && t.progress >= 1.0 && t.amount_left == 0 {
                update(st, &g.id, "UPDATE grabs SET state = 'completed', completed_at = ?2, next_attempt_at = ?2, updated_at = ?2 WHERE id = ?1 AND state = 'downloading'", vec![text(ts(now))]).await?;
                record_event(
                    st,
                    &g,
                    "download_completed",
                    format!("{} finished downloading", g.title),
                    None,
                )
                .await?;
                report.completed += 1;
            }
        }
    }
    st.refresh_index().await?;
    Ok(report)
}

/// Records this answered poll. When answers were missing since the previous answered poll
/// (an outage, or this process not running, which for the embedded engine means no engine
/// either), returns how long: running stall clocks move forward by it, so that time never
/// counts as time without progress. Zero otherwise.
///
/// The time of a poll is only needed later by a clock that runs already (`clocks`). One that
/// starts in this poll has nothing to lose yet: counted from an older time, it starts again after
/// the gap, as it should. So that there is an older time, a process keeps its first answer.
async fn unanswered_time(st: &AppState, now: OffsetDateTime, clocks: bool) -> Result<Duration> {
    let missed = st.worker.client_answered();
    if !missed && !clocks {
        return Ok(Duration::ZERO);
    }
    let at = ts(now);
    let prev = st
        .store
        .with(move |c| {
            let prev: Option<String> = c
                .query_row(
                    "SELECT value FROM meta WHERE key = 'downloads_answered_at'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            c.execute(
                "INSERT INTO meta (key, value) VALUES ('downloads_answered_at', ?1) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                [at],
            )?;
            Ok(prev)
        })
        .await;
    match prev {
        Ok(prev) if missed => Ok(since(prev.as_deref(), now).unwrap_or(Duration::ZERO)),
        Ok(_) => Ok(Duration::ZERO),
        Err(e) => {
            if missed {
                st.worker.client_unanswered();
            }
            Err(e)
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct PollReport {
    pub polled: usize,
    pub completed: usize,
    pub failed: usize,
    pub released: usize,
    pub client_error: Option<String>,
}

async fn release(st: &AppState, g: &Grab, message: &str, now: OffsetDateTime) -> Result<()> {
    update(
        st,
        &g.id,
        "UPDATE grabs SET state = 'released', active = 0, cleanup = 'kept', cleanup_detail = ?2, updated_at = ?3 WHERE id = ?1",
        vec![text(message), text(ts(now))],
    )
    .await?;
    record_event(st, g, "download_released", message.to_string(), None).await?;
    st.reload_index().await
}

// ------------------------------------------------------------------ user actions

#[derive(Debug)]
pub enum ActionError {
    NotFound,
    Conflict(&'static str, String),
    Upstream(crate::upstream::UpstreamError),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for ActionError {
    fn from(e: anyhow::Error) -> Self {
        ActionError::Internal(e)
    }
}

async fn load(st: &AppState, id: &str) -> Result<Grab, ActionError> {
    let id = id.to_string();
    st.store
        .with(move |c| get(c, &id))
        .await?
        .ok_or(ActionError::NotFound)
}

async fn our_torrent(st: &AppState, g: &Grab) -> Result<Option<TorrentInfo>, ActionError> {
    let qb = st.client.as_ref().ok_or_else(|| {
        ActionError::Conflict(
            "client_not_configured",
            "no download client ([qbittorrent] or [embedded]) is configured".into(),
        )
    })?;
    let list = qb
        .info(std::slice::from_ref(&g.info_hash))
        .await
        .map_err(ActionError::Upstream)?;
    match list
        .into_iter()
        .find(|t| t.hash.eq_ignore_ascii_case(&g.info_hash))
    {
        None => Ok(None),
        Some(t) if ours(&t, g, post_category(st, g).as_deref()) => Ok(Some(t)),
        Some(_) => Err(ActionError::Conflict(
            "foreign_torrent",
            format!(
                "the torrent in {} is not owned by arr (category or tag differs); refusing to touch it",
                client_name(st)
            ),
        )),
    }
}

fn post_category(st: &AppState, g: &Grab) -> Option<String> {
    let l = st.current()?;
    client_policy(st, &l.settings, policy_kind(g.media_id))
        .ok()?
        .post_import_category
}

pub async fn pause(st: &AppState, id: &str, pause: bool) -> Result<Grab, ActionError> {
    let _guard = st.worker.grabs.lock().await;
    let g = load(st, id).await?;
    if !matches!(
        g.state.as_str(),
        "downloading" | "completed" | "import_blocked"
    ) {
        return Err(ActionError::Conflict(
            "grab_state",
            format!(
                "a {} download cannot be {}",
                g.state,
                if pause { "paused" } else { "resumed" }
            ),
        ));
    }
    let t = our_torrent(st, &g).await?.ok_or_else(|| {
        ActionError::Conflict(
            "grab_state",
            format!("the torrent is not in {}", client_name(st)),
        )
    })?;
    let qb = st.client.as_ref().expect("checked");
    let r = if pause {
        qb.pause(&t.hash).await
    } else {
        qb.resume(&t.hash).await
    };
    r.map_err(ActionError::Upstream)?;
    update(
        st,
        &g.id,
        "UPDATE grabs SET user_paused = ?2, client_state = NULLIF(client_state, 'paused'), stalled_since = NULL, updated_at = ?3 WHERE id = ?1",
        vec![
            rusqlite::types::Value::Integer(pause.into()),
            text(ts(OffsetDateTime::now_utc())),
        ],
    )
    .await?;
    record_event(
        st,
        &g,
        if pause {
            "download_paused"
        } else {
            "download_resumed"
        },
        format!("{} {}", g.title, if pause { "paused" } else { "resumed" }),
        None,
    )
    .await?;
    load(st, id).await
}

/// What a cancel does with the client side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Removal {
    /// Leave the torrent and its data in qBittorrent (an incomplete one is stopped).
    Keep,
    /// Remove our torrent entry; downloaded data stays on disk.
    Torrent,
    /// Remove our torrent and its tracked download data (never library files).
    TorrentAndData,
}

pub struct CancelOptions {
    pub blocklist: bool,
    pub removal: Removal,
    pub ignore_seed_criteria: bool,
    pub research: bool,
    /// Cancel only while the download is still being fetched (queued, unconfirmed or
    /// downloading); one that has all its data is left to import (`Conflict("finishing")`).
    /// Decided under the grab lock, so the worker cannot complete it in between.
    pub only_unfinished: bool,
}

pub async fn cancel(st: &AppState, id: &str, o: CancelOptions) -> Result<Grab, ActionError> {
    let _guard = st.worker.grabs.lock().await;
    cancel_locked(st, id, o).await
}

/// `cancel` for a caller that already holds `st.worker.grabs`.
pub async fn cancel_locked(st: &AppState, id: &str, o: CancelOptions) -> Result<Grab, ActionError> {
    let g = load(st, id).await?;
    if o.only_unfinished && !matches!(g.state.as_str(), "queued" | "unconfirmed" | "downloading") {
        return Err(ActionError::Conflict(
            "finishing",
            format!("the download is {}; it is left to finish", g.state),
        ));
    }
    if !g.active && !matches!(g.state.as_str(), "imported" | "failed" | "cancelled") {
        return Err(ActionError::Conflict(
            "grab_state",
            format!(
                "the download is {} ({}); nothing to cancel",
                g.state,
                status(&g)
            ),
        ));
    }
    if g.cleanup == "removing" {
        return Err(ActionError::Conflict(
            "grab_state",
            "removal is already in progress".into(),
        ));
    }
    let now = OffsetDateTime::now_utc();
    let submitted = g.submitted_at.is_some() || g.state == "unconfirmed";
    let torrent = if submitted && st.client.is_some() {
        our_torrent(st, &g).await?
    } else {
        None
    };
    let qb = st.client.clone();
    let cname = client_name(st);
    let mut detail = format!("cancelled; the torrent and its data are left in {cname}");
    let other = match (&torrent, &qb) {
        (Some(t), Some(qb)) => {
            let prefs = qb.preferences().await.ok();
            other_use(st, &g, Some(t), prefs.as_ref()).await?
        }
        _ => None,
    };
    let shared = other.is_some();
    // (also when another download keeps the torrent: this one's goal goes with it)
    if o.removal == Removal::TorrentAndData
        && !o.ignore_seed_criteria
        && let Some(t) = &torrent
        && t.progress >= 1.0
    {
        let prefs = st.client.as_ref().expect("client").preferences().await.ok();
        let secs = seeding_secs(st, t).await;
        if let Seed::Unmet { reason } | Seed::Unknown { reason } = seed_criteria(
            t,
            secs,
            prefs.as_ref(),
            g.seed_ratio,
            g.seed_time_minutes,
            true,
        ) {
            return Err(ActionError::Conflict(
                "seed_criteria_unmet",
                format!("{reason}; pass ignore_seed_criteria = true to remove it anyway"),
            ));
        }
    }
    match (o.removal, &torrent, &qb) {
        // Another download uses the torrent: only this one is cancelled. An incomplete torrent
        // is still stopped when no other download is waiting for the rest of it.
        (_, Some(t), Some(qb)) if shared => {
            detail = match other {
                Some(OtherUse::Finished) if t.progress < 1.0 => {
                    qb.pause(&t.hash).await.map_err(ActionError::Upstream)?;
                    format!("{OTHER_USE}; this one is cancelled and the incomplete torrent stopped")
                }
                _ => format!("{OTHER_USE}; this one is cancelled"),
            };
        }
        (Removal::Keep, Some(t), Some(qb)) if t.progress < 1.0 => {
            qb.pause(&t.hash).await.map_err(ActionError::Upstream)?;
            detail = format!("cancelled; the incomplete torrent is stopped and left in {cname}");
        }
        (Removal::Torrent, Some(t), Some(qb)) => {
            qb.delete(&t.hash, false)
                .await
                .map_err(ActionError::Upstream)?;
            detail = format!(
                "cancelled; the torrent was removed from {cname} and its data kept on disk"
            );
        }
        (Removal::TorrentAndData, Some(t), Some(_)) => match prepare_removal(st, &g, t).await {
            Ok(files) => {
                journal_removal(
                    st,
                    &g,
                    &files,
                    "explicit removal requested with cancel",
                    now,
                )
                .await?;
                detail = "cancelled; removing the torrent and its download data".into();
            }
            Err(why) => return Err(ActionError::Conflict("cleanup_blocked", why)),
        },
        _ => {}
    }
    let blocklist = o.blocklist;
    let research = o.research;
    let was_active = g.active;
    let (gid, media_s, target_s, release_ref, hash, title) = (
        g.id.clone(),
        g.media_id.to_string(),
        g.target.to_string(),
        g.release_ref.clone(),
        g.info_hash.clone(),
        g.title.clone(),
    );
    let targets: Vec<MediaId> = g.targets.iter().map(|t| t.target).collect();
    let (target, units) = (g.target, g.units());
    let removal = o.removal;
    let detail2 = detail.clone();
    // Asked to go, but shared: this grab no longer holds on to the torrent ('none'), so that
    // it can go with the last one that does.
    let kept = if shared && removal != Removal::Keep {
        "none"
    } else {
        "kept"
    };
    // (an event's reason is stored as a typed value)
    let stored = match g.media_id {
        MediaId::Event(_) if shared => crate::sport::reason::classify(&detail),
        _ => detail.clone(),
    };
    st.store
        .with(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now_s = ts(now);
            if was_active {
                tx.execute(
                    "UPDATE grabs SET state = 'cancelled', active = 0, updated_at = ?2, lease_owner = NULL, lease_until = NULL WHERE id = ?1",
                    params![gid, now_s],
                )?;
            }
            if shared || removal != Removal::TorrentAndData {
                tx.execute("UPDATE grabs SET cleanup = ?3, cleanup_detail = ?2 WHERE id = ?1 AND cleanup != 'removing'", params![gid, stored, kept])?;
            }
            if blocklist {
                tx.execute(
                    "INSERT OR IGNORE INTO blocklist (media_id, release_ref, info_hash, title, reason, grab_id, created_at) VALUES (?1, ?2, ?3, ?4, 'cancelled', ?5, ?6)",
                    params![media_s, release_ref, hash, title, gid, now_s],
                )?;
            }
            if was_active {
                if research {
                    crate::worker::ask_for_another(&tx, target, &units, &now_s)?;
                } else {
                    library::hold_search(&tx, &targets, now + CANCEL_COOLDOWN)?;
                }
            }
            library::event(&tx, &now_s, "download_cancelled", Some(&media_s), Some(&target_s), Some(&gid), &format!("{title}: {detail2}"), Some(&json!({ "blocklisted": blocklist, "removal": removal, "research": research })))?;
            tx.commit()?;
            Ok(())
        })
        .await?;
    st.reload_index().await?;
    st.worker.notify.notify_one();
    load(st, id).await
}

/// Retry: re-import (`import_blocked`), resubmit now (`queued`/`unconfirmed`), re-evaluate
/// cleanup (`cleanup_blocked`/`client_removed`), or search for an alternative (`failed`).
pub async fn retry(st: &AppState, id: &str) -> Result<(Grab, &'static str), ActionError> {
    let _guard = st.worker.grabs.lock().await;
    let g = load(st, id).await?;
    let now = ts(OffsetDateTime::now_utc());
    let action = match (g.state.as_str(), g.cleanup.as_str()) {
        ("import_blocked", _) => {
            // (it stays `import_blocked`, so that a torrent in trouble is waited for)
            update(
                st,
                &g.id,
                "UPDATE grabs SET next_attempt_at = ?2 WHERE id = ?1",
                vec![text(now)],
            )
            .await?;
            "reimport"
        }
        ("queued" | "unconfirmed", _) => {
            update(
                st,
                &g.id,
                "UPDATE grabs SET next_attempt_at = ?2, updated_at = ?2 WHERE id = ?1",
                vec![text(now)],
            )
            .await?;
            "resubmit"
        }
        (_, "blocked") => {
            update(st, &g.id, "UPDATE grabs SET cleanup = 'seeding', cleanup_detail = 'cleanup re-evaluation requested', updated_at = ?2 WHERE id = ?1", vec![text(now)]).await?;
            "cleanup"
        }
        ("failed" | "cancelled", _) => {
            let target = research_target(&st.index(), &g, OffsetDateTime::now_utc());
            let (now2, units) = (now.clone(), g.units());
            st.store
                .with(move |c| {
                    crate::worker::ask_for_another(c, target, &units, &now2)?;
                    Ok(())
                })
                .await?;
            "search"
        }
        _ => {
            return Err(ActionError::Conflict(
                "grab_state",
                format!(
                    "nothing to retry for a {} download ({})",
                    g.state,
                    status(&g)
                ),
            ));
        }
    };
    record_event(
        st,
        &g,
        "download_retry",
        format!("retry requested: {action}"),
        None,
    )
    .await?;
    st.worker.notify.notify_one();
    Ok((load(st, id).await?, action))
}

// ------------------------------------------------------------------ cleanup

/// Seed-criteria verdict for a completed download.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Seed {
    Met { reason: String },
    Unmet { reason: String },
    Unknown { reason: String },
}

fn limit_ratio(t: &TorrentInfo, prefs: Option<&Preferences>) -> Result<Option<f64>, String> {
    match t.ratio_limit {
        Some(l) if l >= 0.0 => Ok(Some(l)),
        Some(l) if (l + 2.0).abs() < 1e-9 => match prefs {
            None => Err("the global share ratio limit could not be read".into()),
            Some(p) => match (p.max_ratio_enabled, p.max_ratio) {
                (Some(false), _) => Ok(None),
                (Some(true), Some(r)) if r >= 0.0 => Ok(Some(r)),
                _ => Err("the global share ratio limit is not reported".into()),
            },
        },
        Some(l) if (l + 1.0).abs() < 1e-9 => Ok(None),
        _ => Err("the torrent's ratio limit is not reported".into()),
    }
}

fn limit_minutes(t: &TorrentInfo, prefs: Option<&Preferences>) -> Result<Option<i64>, String> {
    match t.seeding_time_limit {
        Some(l) if l >= 0 => Ok(Some(l)),
        Some(-2) => match prefs {
            None => Err("the global seeding time limit could not be read".into()),
            Some(p) => match (p.max_seeding_time_enabled, p.max_seeding_time) {
                (Some(false), _) => Ok(None),
                (Some(true), Some(m)) if m >= 0 => Ok(Some(m)),
                _ => Err("the global seeding time limit is not reported".into()),
            },
        },
        Some(-1) => Ok(None),
        _ => Err("the torrent's seeding time limit is not reported".into()),
    }
}

/// Whether a completed download may be removed. Requires: complete, stopped by the client
/// (`pausedUP`/`stoppedUP`, unless `require_stopped` is false for an explicit removal), a
/// share limit that applies and is met, and the indexer seed goal recorded at grab time met.
/// A stopped state alone is never enough: a manually paused torrent may still owe seeding.
pub fn seed_criteria(
    t: &TorrentInfo,
    seeding_secs: Option<i64>,
    prefs: Option<&Preferences>,
    goal_ratio: Option<f64>,
    goal_minutes: Option<i64>,
    explicit: bool,
) -> Seed {
    if t.progress < 1.0 || t.amount_left > 0 {
        return Seed::Unmet {
            reason: "the download is incomplete".into(),
        };
    }
    let state = t.state();
    if !explicit && state != ClientState::CompletedPaused {
        return Seed::Unmet {
            reason: if state == ClientState::Seeding {
                "still seeding (the client has not stopped it at a share limit)".into()
            } else {
                format!("client state is {}", state.as_str())
            },
        };
    }
    let Some(ratio) = t.ratio else {
        return Seed::Unknown {
            reason: "the share ratio is not reported".into(),
        };
    };
    let (lr, lm) = match (limit_ratio(t, prefs), limit_minutes(t, prefs)) {
        (Ok(r), Ok(m)) => (r, m),
        (Err(e), _) | (_, Err(e)) => return Seed::Unknown { reason: e },
    };
    let time_met = |m: i64| seeding_secs.map(|s| s >= m.saturating_mul(60));
    let ratio_met = lr.map(|l| ratio >= l);
    let minutes_met = lm.and_then(time_met);
    if !explicit {
        if lr.is_none() && lm.is_none() {
            return Seed::Unmet { reason: "no share limit applies (unlimited ratio and seeding time); the download keeps seeding".into() };
        }
        if ratio_met != Some(true) && minutes_met != Some(true) {
            if lm.is_some() && minutes_met.is_none() && ratio_met != Some(true) {
                return Seed::Unknown {
                    reason: "the seeding time is not reported".into(),
                };
            }
            return Seed::Unmet {
                reason: format!(
                    "share limit not reached (ratio {ratio:.2}{}, seeding {} min{})",
                    lr.map(|l| format!(" of {l:.2}")).unwrap_or_default(),
                    seeding_secs.map(|s| s / 60).unwrap_or(0),
                    lm.map(|m| format!(" of {m}")).unwrap_or_default()
                ),
            };
        }
    }
    if goal_ratio.is_some() || goal_minutes.is_some() {
        let goal_met = goal_ratio.is_some_and(|r| ratio >= r)
            || goal_minutes.is_some_and(|m| time_met(m) == Some(true));
        if !goal_met {
            return Seed::Unmet {
                reason: format!(
                    "the indexer seed goal is not met (ratio {ratio:.2}{}{})",
                    goal_ratio
                        .map(|r| format!(" of {r:.2}"))
                        .unwrap_or_default(),
                    goal_minutes
                        .map(|m| format!(", seeding {} of {m} min", seeding_secs.unwrap_or(0) / 60))
                        .unwrap_or_default()
                ),
            };
        }
    }
    Seed::Met {
        reason: format!(
            "ratio {ratio:.2}, seeding {} min; share limit and seed goal met",
            seeding_secs.unwrap_or(0) / 60
        ),
    }
}

async fn seeding_secs(st: &AppState, t: &TorrentInfo) -> Option<i64> {
    if t.seeding_time.is_some() {
        return t.seeding_time;
    }
    st.client
        .as_ref()?
        .properties(&t.hash)
        .await
        .ok()
        .flatten()?
        .seeding_time
}

/// A file journaled for removal: local path, size and inode at journal time.
#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
pub struct TrackedFile {
    pub path: PathBuf,
    pub size: u64,
    pub ino: u64,
}

/// Ownership, confinement, library and journal checks before removing a download's data.
/// Returns the existing tracked files.
async fn prepare_removal(
    st: &AppState,
    g: &Grab,
    t: &TorrentInfo,
) -> Result<Vec<TrackedFile>, String> {
    let r = prepare_removal_checked(st, g, t).await;
    match (&r, g.media_id) {
        // A sport grab's reasons are shown; the file names that caused them are not.
        (Err(why), MediaId::Event(_)) => {
            tracing::warn!(grab = %g.id, "not removing a sport download's files: {why}");
            Err("a file of the download could not be checked for removal; it is left alone".into())
        }
        _ => r,
    }
}

async fn prepare_removal_checked(
    st: &AppState,
    g: &Grab,
    t: &TorrentInfo,
) -> Result<Vec<TrackedFile>, String> {
    let (save_root, local_root) = st
        .cfg
        .client_paths()
        .ok_or("no download client is configured")?;
    if !ours(t, g, post_category(st, g).as_deref()) {
        return Err("the torrent is not owned by arr (category or tag differs)".into());
    }
    if paths::normalize_client(&t.save_path).as_deref() != Some(g.save_path.trim_end_matches('/')) {
        return Err(format!(
            "the torrent was moved (save path is no longer {}); its data is left alone",
            g.save_path
        ));
    }
    let local_save = paths::client_to_local(save_root, local_root, &t.save_path)
        .ok_or("the torrent's save path is outside the mapped download directory")?;
    // Imported library copies must be committed and present before their source goes.
    // (also those of every other download of the torrent, which would lose their source too;
    // one that was cancelled is 'none' or 'kept')
    let (gid, hash) = (g.id.clone(), g.info_hash.clone());
    let (pending, committed, own) = st
        .store
        .with(move |c| {
            const GRABS: &str = "(grab_id = ?1 OR grab_id IN (SELECT id FROM grabs WHERE info_hash = ?2 AND cleanup IN ('seeding', 'none', 'kept')))";
            let pending: i64 = c.query_row(
                &format!("SELECT COUNT(*) FROM import_journal WHERE {GRABS} AND state NOT IN ('committed', 'backup_removed', 'rolled_back')"),
                [&gid, &hash],
                |r| r.get(0),
            )?;
            let own: i64 = c.query_row(
                "SELECT COUNT(*) FROM import_journal WHERE grab_id = ?1 AND state IN ('committed', 'backup_removed')",
                [&gid],
                |r| r.get(0),
            )?;
            let mut stmt = c.prepare(&format!("SELECT root, dest, size, deleted_at IS NOT NULL FROM import_journal WHERE {GRABS} AND state IN ('committed', 'backup_removed')"))?;
            let rows: Vec<(String, String, i64, bool)> = stmt.query_map([&gid, &hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((pending, rows, own))
        })
        .await
        .map_err(|e| format!("{e:#}"))?;
    if pending > 0 {
        return Err("an import of this download is not finalised yet".into());
    }
    if g.state == "imported" && own == 0 {
        return Err("no committed library file is recorded for this download".into());
    }
    for (root, dest, size, deleted) in &committed {
        // Arr's own delete moved this copy to its bin on purpose (restoring clears the mark).
        if *deleted {
            continue;
        }
        let p = Path::new(root).join(dest);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_file() && m.len() == *size as u64 => {}
            Ok(_) => {
                return Err(format!(
                    "the imported library file {dest} changed; refusing to remove its source"
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "the imported library file {dest} is missing; refusing to remove its source"
                ));
            }
            Err(e) => {
                return Err(format!(
                    "the imported library file {dest} cannot be checked ({}); refusing to remove its source",
                    e.kind()
                ));
            }
        }
    }
    let qb = st.client.as_ref().ok_or("no client")?;
    let files = qb
        .files(&t.hash)
        .await
        .map_err(|e| {
            format!(
                "cannot list the torrent's files: {} {}",
                qb.label(),
                e.describe()
            )
        })?
        .ok_or("the torrent disappeared while checking")?;
    // (every library root, the sport root included: a torrent's files must never be removed
    // from, or written into, a file Arr filed)
    let library_roots: Vec<PathBuf> = st.cfg.library.iter().flat_map(|l| l.roots()).collect();
    let mut out = vec![];
    for f in &files {
        let rel = paths::safe_rel(&f.name).ok_or_else(|| {
            format!(
                "unsafe file name in torrent: {:?}",
                f.name.chars().take(80).collect::<String>()
            )
        })?;
        let abs = local_save.join(&rel);
        // (by where the file really is: a link in its path does not hide a library root)
        let sport = st.cfg.library.as_ref().and_then(|l| l.sport_root());
        let mut inside = library_roots.iter().any(|r| abs.starts_with(r));
        if !inside && let Some(s) = &sport {
            // (the sport root is also compared by where it and the file really are; a path
            // that cannot be resolved stops the removal rather than being guessed at)
            inside = paths::resolved(&abs)?.starts_with(paths::resolved(s)?);
        }
        if inside {
            return Err("a torrent file maps into a library root".into());
        }
        match paths::check_no_symlinks(local_root, &abs) {
            Ok(()) => {}
            Err(e) => return Err(format!("{}: {e}", rel.display())),
        }
        // qBittorrent deletes its own files, and can name an incomplete one `<name>.!qB`: what
        // is at the plain name then may be someone else's, so neither is tracked.
        if qb.qbit().is_some() && f.progress < 1.0 {
            continue;
        }
        match std::fs::symlink_metadata(&abs) {
            Ok(m) if m.file_type().is_file() => {
                let ino = crate::fsutil::file_id(&abs)
                    .map_err(|e| format!("{}: {}", rel.display(), e.kind()))?
                    .1;
                out.push(TrackedFile {
                    path: abs,
                    size: m.len(),
                    ino,
                });
            }
            Ok(_) => return Err(format!("{} is not a regular file", rel.display())),
            Err(_) => {}
        }
    }
    Ok(out)
}

async fn journal_removal(
    st: &AppState,
    g: &Grab,
    files: &[TrackedFile],
    why: &str,
    now: OffsetDateTime,
) -> Result<()> {
    let list = serde_json::to_string(files)?;
    update(
        st,
        &g.id,
        "UPDATE grabs SET cleanup = 'removing', cleanup_files = ?2, cleanup_detail = ?3, cleanup_at = ?4, updated_at = ?4 WHERE id = ?1",
        vec![text(list), text(why), text(ts(now))],
    )
    .await?;
    let qb = st.client.as_ref().context("no client")?;
    if let Err(e) = qb.delete(&g.info_hash, true).await {
        update(
            st,
            &g.id,
            "UPDATE grabs SET cleanup_detail = ?2 WHERE id = ?1",
            vec![text(format!(
                "{why}; removal request failed ({} {}); retrying",
                qb.label(),
                e.describe()
            ))],
        )
        .await?;
    }
    Ok(())
}

/// Finishes a journaled removal once the torrent is gone: deletes remaining tracked files
/// (only if still the same regular file, confined, not symlinked) and empty directories.
fn finish_removal(
    local_root: &Path,
    local_save: &Path,
    files: &[TrackedFile],
) -> Result<usize, String> {
    let mut removed = 0;
    let mut dirs: Vec<PathBuf> = vec![];
    for f in files {
        if !f.path.starts_with(local_save) {
            return Err(format!(
                "{} is outside the download directory",
                f.path.display()
            ));
        }
        paths::check_no_symlinks(local_root, &f.path)?;
        match std::fs::symlink_metadata(&f.path) {
            // (journaled by an older version, which guessed at this name: it may be anyone's)
            Ok(_) if f.path.extension().is_some_and(|e| e == "!qB") => {}
            Ok(m)
                if m.file_type().is_file()
                    && m.len() == f.size
                    && crate::fsutil::file_id(&f.path).is_ok_and(|(_, ino)| ino == f.ino) =>
            {
                std::fs::remove_file(&f.path)
                    .map_err(|e| format!("cannot remove {}: {}", f.path.display(), e.kind()))?;
                removed += 1;
            }
            Ok(_) => {
                return Err(format!(
                    "{} changed after it was journaled; left alone",
                    f.path.display()
                ));
            }
            Err(_) => {}
        }
        let mut d = f.path.parent();
        while let Some(dir) = d {
            if dir == local_save || !dir.starts_with(local_save) {
                break;
            }
            dirs.push(dir.to_path_buf());
            d = dir.parent();
        }
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    dirs.dedup();
    for d in dirs {
        let _ = std::fs::remove_dir(&d); // only succeeds when empty
    }
    Ok(removed)
}

#[derive(Debug, Default, Serialize)]
pub struct CleanupReport {
    pub checked: usize,
    pub removed: usize,
    pub seeding: usize,
    pub blocked: usize,
    pub client_error: Option<String>,
}

/// Evaluates every cleanup-tracked download (imported or failed with removal pending, and
/// journaled removals).
/// How many cleanup-tracked downloads one pass looks at.
const CLEANUP_BATCH: usize = 100;

pub async fn cleanup(st: &AppState, now: OffsetDateTime) -> Result<CleanupReport> {
    let mut report = CleanupReport::default();
    let (Some(qb), Some((save_root, local_root))) = (st.client.clone(), st.cfg.client_paths())
    else {
        return Ok(report);
    };
    let (save_root, local_root) = (save_root.to_string(), local_root.to_path_buf());
    let cname = client_name(st);
    if let Some(engine) = qb.embedded()
        && let Err(e) = engine.enforce_share_limits().await
    {
        report.client_error = Some(format!("{} {}", qb.label(), e.describe()));
        return Ok(report);
    }
    // A window of at most CLEANUP_BATCH downloads per pass that moves on each pass (by id,
    // from where the last one stopped, wrapping round), so downloads that keep seeding for a
    // long time never hold back the ones after them.
    let after = st.worker.cleanup_cursor();
    let grabs = st
        .store
        .with(move |c| {
            let cond = "cleanup IN ('seeding', 'removing')";
            let mut rows = select(
                c,
                &format!("{cond} AND id > ?1 ORDER BY id LIMIT {CLEANUP_BATCH}"),
                &[&after],
            )?;
            if rows.len() < CLEANUP_BATCH {
                let more = CLEANUP_BATCH - rows.len();
                rows.extend(select(
                    c,
                    &format!("{cond} AND id <= ?1 ORDER BY id LIMIT {more}"),
                    &[&after],
                )?);
            }
            Ok(rows)
        })
        .await?;
    if let Some(last) = grabs.last() {
        st.worker.set_cleanup_cursor(&last.id);
    }
    if grabs.is_empty() {
        return Ok(report);
    }
    let hashes: Vec<String> = grabs.iter().map(|g| g.info_hash.clone()).collect();
    let mut infos: HashMap<String, TorrentInfo> = HashMap::new();
    for chunk in hashes.chunks(50) {
        match qb.info(chunk).await {
            Ok(list) => infos.extend(list.into_iter().map(|t| (t.hash.to_ascii_lowercase(), t))),
            Err(e) => {
                report.client_error = Some(format!("{} {}", qb.label(), e.describe()));
                return Ok(report);
            }
        }
    }
    let prefs = qb.preferences().await.ok();
    for g in grabs {
        let _guard = st.worker.grabs.lock().await;
        let gid = g.id.clone();
        let Some(g) = st.store.with(move |c| get(c, &gid)).await? else {
            continue;
        };
        if g.active && g.cleanup != "removing" {
            continue;
        }
        report.checked += 1;
        let info = infos.get(&g.info_hash);
        match g.cleanup.as_str() {
            "removing" => {
                if let Some(t) = info {
                    if !ours(t, &g, post_category(st, &g).as_deref()) {
                        set_cleanup(st, &g, "blocked", "the torrent's category or tag changed during removal; it is left alone", now).await?;
                        report.blocked += 1;
                        continue;
                    }
                    // Grabbed again since: the removal waits for that one.
                    if other_use(st, &g, Some(t), prefs.as_ref()).await?.is_some() {
                        set_cleanup(st, &g, "seeding", OTHER_USE, now).await?;
                        report.seeding += 1;
                        continue;
                    }
                    // Still present: ask again (idempotent), finish on a later pass. The torrent
                    // and its paths are checked again first, as before the first request: one
                    // moved or changed since is left alone.
                    if since(g.cleanup_at.as_deref(), now).is_some_and(|d| d >= CLIENT_DELETE_GRACE)
                    {
                        if let Err(e) = prepare_removal(st, &g, t).await {
                            set_cleanup(st, &g, "blocked", &e, now).await?;
                            report.blocked += 1;
                            continue;
                        }
                        let _ = qb.delete(&g.info_hash, true).await;
                    }
                    continue;
                }
                // Grabbed again since: its files are the other download's now.
                match other_use(st, &g, None, None).await? {
                    None => {}
                    // Not sent yet: it needs them gone, as the engine takes no files it did not
                    // make. (The client is asked again: the list above is older than the lock.)
                    Some(OtherUse::Going { unsent: true })
                        if matches!(lookup(&qb, &g.info_hash).await, Some(None)) => {}
                    Some(OtherUse::Going { .. }) => continue,
                    Some(OtherUse::Finished) => {
                        set_cleanup(st, &g, "none", OTHER_USE, now).await?;
                        continue;
                    }
                }
                let files: Vec<TrackedFile> =
                    serde_json::from_str(g.cleanup_files.as_deref().unwrap_or("[]"))
                        .unwrap_or_default();
                let local_save = paths::client_to_local(&save_root, &local_root, &g.save_path)
                    .unwrap_or_else(|| local_root.clone());
                let root = local_root.clone();
                let result =
                    tokio::task::spawn_blocking(move || finish_removal(&root, &local_save, &files))
                        .await?;
                match result {
                    Ok(n) => {
                        set_cleanup(st, &g, "cleaned", &format!("download removed from {cname} with its data ({n} leftover file(s) removed here); library files kept"), now).await?;
                        record_event(
                            st,
                            &g,
                            "download_removed",
                            format!("{}: removed from {cname} with its download data", g.title),
                            None,
                        )
                        .await?;
                        report.removed += 1;
                    }
                    Err(e) => {
                        set_cleanup(st, &g, "blocked", &e, now).await?;
                        report.blocked += 1;
                    }
                }
            }
            "seeding" => {
                let Some(t) = info else {
                    set_cleanup(
                        st,
                        &g,
                        "client_removed",
                        &format!(
                            "the torrent is no longer in {cname}; any remaining data is left alone"
                        ),
                        now,
                    )
                    .await?;
                    continue;
                };
                if !ours(t, &g, post_category(st, &g).as_deref()) {
                    set_cleanup(st, &g, "blocked", "the torrent's category or unified-media tag was changed; it is treated as user-managed", now).await?;
                    report.blocked += 1;
                    continue;
                }
                // The torrent can also be another download's (a season pack grabbed again for
                // other episodes): it stays while that one is going, whatever this one's goal
                // is, and until that one is done seeding.
                let other = other_use(st, &g, Some(t), prefs.as_ref()).await?;
                if matches!(other, Some(OtherUse::Going { .. })) {
                    wait(st, &g, OTHER_USE, now).await?;
                    report.seeding += 1;
                    continue;
                }
                // A failed, incomplete download has no seeding obligation; everything else
                // must meet its share limit and seed goal.
                let verdict =
                    if matches!(g.state.as_str(), "failed" | "cancelled") && t.progress < 1.0 {
                        Seed::Met {
                            reason: if g.state == "failed" {
                                "failed incomplete download".into()
                            } else {
                                "replaced by a season pack; incomplete download".into()
                            },
                        }
                    } else {
                        let secs = seeding_secs(st, t).await;
                        seed_criteria(
                            t,
                            secs,
                            prefs.as_ref(),
                            g.seed_ratio,
                            g.seed_time_minutes,
                            false,
                        )
                    };
                match verdict {
                    Seed::Met { .. } if other.is_some() => {
                        wait(st, &g, OTHER_USE, now).await?;
                        report.seeding += 1;
                    }
                    // Removed a moment ago, for another download of the same torrent: the next
                    // pass sees it gone.
                    Seed::Met { .. }
                        if !matches!(lookup(&qb, &g.info_hash).await, Some(Some(_))) =>
                    {
                        report.seeding += 1;
                    }
                    Seed::Met { reason } => match prepare_removal(st, &g, t).await {
                        Ok(files) => {
                            let why = if g.state == "cancelled" {
                                reason
                            } else if g.state == "failed" {
                                format!("removeFailedDownloads: {reason}")
                            } else {
                                format!("removeCompletedDownloads: {reason}")
                            };
                            journal_removal(st, &g, &files, &why, now).await?;
                        }
                        Err(e) => {
                            set_cleanup(st, &g, "blocked", &e, now).await?;
                            report.blocked += 1;
                        }
                    },
                    Seed::Unmet { reason } | Seed::Unknown { reason } => {
                        wait(st, &g, &reason, now).await?;
                        report.seeding += 1;
                    }
                }
            }
            // Changed since it was picked (cancelled and kept, say): not to be removed.
            _ => {}
        }
    }
    Ok(report)
}

/// Records why a download's clean-up waits, when that changed.
async fn wait(st: &AppState, g: &Grab, why: &str, now: OffsetDateTime) -> Result<()> {
    if g.cleanup_detail.as_deref() == Some(why) {
        return Ok(());
    }
    update(
        st,
        &g.id,
        "UPDATE grabs SET cleanup_detail = ?2, updated_at = ?3 WHERE id = ?1",
        vec![text(why), text(ts(now))],
    )
    .await
}

async fn set_cleanup(
    st: &AppState,
    g: &Grab,
    state: &str,
    detail: &str,
    now: OffsetDateTime,
) -> Result<()> {
    update(
        st,
        &g.id,
        "UPDATE grabs SET cleanup = ?2, cleanup_detail = ?3, cleanup_at = ?4, updated_at = ?4 WHERE id = ?1",
        vec![text(state), text(detail), text(ts(now))],
    )
    .await
}

/// Initial cleanup state after a successful import.
pub fn after_import_cleanup(g: &Grab) -> (&'static str, &'static str) {
    if g.remove_completed {
        (
            "seeding",
            "removeCompletedDownloads: kept seeding until the client stops it at a met share limit",
        )
    } else {
        (
            "disabled",
            "removeCompletedDownloads is off (or [execution] download_cleanup = false); the download keeps seeding",
        )
    }
}

// ------------------------------------------------------------------ queue views

/// The queue: active downloads and cleanup-tracked ones, plus (with `include_recent`) any
/// download updated in the last 7 days.
pub fn queue(
    c: &Connection,
    include_recent: bool,
    limit: u32,
    offset: u32,
) -> Result<(Vec<Grab>, u64)> {
    let since = if include_recent {
        ts(OffsetDateTime::now_utc() - Duration::from_secs(7 * 86_400))
    } else {
        "9999".to_string()
    };
    let cond = "(active = 1 OR cleanup IN ('seeding', 'removing', 'blocked') OR updated_at >= ?1)";
    let total: i64 = c.query_row(
        &format!("SELECT COUNT(*) FROM grabs WHERE {cond}"),
        [&since],
        |r| r.get(0),
    )?;
    let rows = select(
        c,
        &format!("{cond} ORDER BY active DESC, created_at DESC LIMIT ?2 OFFSET ?3"),
        &[&since, &limit, &offset],
    )?;
    Ok((rows, total as u64))
}

/// Targets covered by downloads that are still going (one indexed query).
pub fn active_coverage(c: &Connection) -> Result<HashSet<String>> {
    let mut stmt = c.prepare(
        "SELECT DISTINCT t.target FROM grab_targets t JOIN grabs g ON g.id = t.grab_id WHERE g.active = 1",
    )?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// A failed download no longer needs anyone when every movie or episode it covered is in the
/// library now (`owned`, from the catalog: what was actually imported, not what a download
/// meant to bring) or covered by a download that is still going (shown on its own). Coverage
/// is what the download covered (`grab_targets`), not the target of the plan that made it, so a
/// different episode of the same season never counts.
pub fn made_good(g: &Grab, owned: impl Fn(MediaId) -> bool, active: &HashSet<String>) -> bool {
    if g.state != "failed" {
        return false;
    }
    let covered: Vec<MediaId> = if g.targets.is_empty() {
        vec![g.target]
    } else {
        g.targets.iter().map(|t| t.target).collect()
    };
    covered
        .into_iter()
        .all(|t| owned(t) || active.contains(&t.to_string()))
}

/// Whether Arr would take a download for `target` now: it is in the catalog, adopted and
/// monitored (the same test every acquisition passes, so "not wanted" is exactly where a
/// retry would answer `not_adopted`).
pub fn wanted_now(index: &crate::catalog::CatalogIndex, target: MediaId) -> bool {
    not_adopted_one(index, target).is_none()
}

/// A failed download nobody wants any more: everything it covered (`grab_targets`) is
/// unmonitored, stopped or no longer managed. Its card would only offer a retry that is
/// refused, so it drops out of attention (the history keeps it).
pub fn not_wanted(g: &Grab, wanted: impl Fn(MediaId) -> bool) -> bool {
    if g.state != "failed" {
        return false;
    }
    let covered: Vec<MediaId> = if g.targets.is_empty() {
        vec![g.target]
    } else {
        g.targets.iter().map(|t| t.target).collect()
    };
    !covered.into_iter().any(wanted)
}

/// Folds a failure (walked newest first) into the cards already shown when every unit it
/// covered has one: each of those cards counts it once, and `true` says it gets no card of
/// its own. Otherwise its units not shown yet are recorded as its own card.
pub fn fold_failure(
    shown: &mut HashMap<MediaId, String>,
    counts: &mut HashMap<String, i64>,
    id: &str,
    covered: &[MediaId],
) -> bool {
    if covered.iter().all(|t| shown.contains_key(t)) {
        let cards: HashSet<&String> = covered.iter().filter_map(|t| shown.get(t)).collect();
        #[expect(
            clippy::iter_over_hash_type,
            reason = "each card's count goes up once; the order is not observable"
        )]
        for c in cards {
            *counts.entry(c.clone()).or_insert(1) += 1;
        }
        return true;
    }
    for t in covered {
        shown.entry(*t).or_insert_with(|| id.to_string());
    }
    false
}

/// What a re-search after `g` failed should search. Normally the grab's own target. When it
/// was a single episode and the season has other wanted episodes still missing, the whole
/// season, so a pack can be found; the commands queue holds one pending search per season
/// however many episodes fail. Only when the season is wholly adopted here, the same rule
/// the backlog search uses before it searches a season as one.
pub fn research_target(
    index: &crate::catalog::CatalogIndex,
    g: &Grab,
    now: OffsetDateTime,
) -> MediaId {
    let MediaId::Episode(key, season, _) = g.target else {
        return g.target;
    };
    let Some(episodes) = index.series(key).and_then(|s| s.episodes.as_deref()) else {
        return g.target;
    };
    let mine: HashSet<MediaId> = g
        .targets
        .iter()
        .map(|t| t.target)
        .chain([g.target])
        .collect();
    let others_missing = episodes.iter().any(|e| {
        e.season == season
            && e.monitored
            && !e.has_file
            && !e.queued
            && crate::worker::aired(e.air_date_utc.as_deref(), now)
            && !mine.contains(&MediaId::Episode(key, season, e.number))
    });
    let season_id = MediaId::Season(key, season);
    if others_missing && wanted_now(index, season_id) {
        season_id
    } else {
        g.target
    }
}

/// Blocked release refs/hashes for a media item (used by searches).
pub fn blocked_for(c: &Connection, media: MediaId) -> Result<HashSet<String>> {
    let mut stmt = c.prepare("SELECT release_ref, info_hash FROM blocklist WHERE media_id = ?1")?;
    let mut out = HashSet::new();
    for row in stmt.query_map([media.to_string()], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })? {
        let (r, h) = row?;
        out.insert(r);
        if let Some(h) = h {
            out.insert(format!("hash:{h}"));
        }
    }
    Ok(out)
}

/// Counts of grabs by status (diagnostics).
pub fn counts(c: &Connection) -> Result<BTreeMap<String, i64>> {
    let all = select(
        c,
        "active = 1 OR cleanup IN ('seeding', 'removing', 'blocked')",
        &[],
    )?;
    let mut out = BTreeMap::new();
    for g in all {
        *out.entry(status(&g).to_string()).or_insert(0) += 1;
    }
    Ok(out)
}

/// Startup recovery: a grab left `importing` by a crash returns to `completed`, or to
/// `import_blocked` when it was blocked before (only that leaves a `last_error`; the import
/// journal is rolled back separately); an `unconfirmed` add is reconciled on the next pass.
pub fn recover(c: &Connection, now: OffsetDateTime) -> Result<usize> {
    let n = c.execute(
        "UPDATE grabs SET state = CASE WHEN last_error IS NULL THEN 'completed' ELSE 'import_blocked' END, lease_owner = NULL, lease_until = NULL, next_attempt_at = ?1, updated_at = ?1 WHERE state = 'importing'",
        [ts(now)],
    )?;
    c.execute(
        "UPDATE grabs SET next_attempt_at = ?1 WHERE state = 'unconfirmed'",
        [ts(now)],
    )?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_idle_unsent_or_unconfirmed_automatic_single_grabs_are_replaceable() {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let ago = |s: u64| Some(ts(now - Duration::from_secs(s)));
        let ok = |origin, state, paused, full, n, stalled: Option<String>, client| {
            let facts = GrabFacts {
                origin,
                state,
                user_paused: paused,
                full_season: full,
                target_count: n,
                stalled_since: stalled.as_deref(),
                client_state: client,
            };
            replaceable_by_pack(&facts, now)
        };
        // Not yet sent, or waiting for magnet metadata.
        assert!(ok("automatic", "queued", false, false, 1, None, None));
        assert!(ok("automatic", "unconfirmed", false, false, 1, None, None));
        // Downloading: idle exactly from the idle-slot rule, never before.
        let idle = IDLE_SLOT_AFTER.as_secs();
        assert!(ok(
            "automatic",
            "downloading",
            false,
            false,
            1,
            ago(idle),
            None
        ));
        assert!(!ok(
            "automatic",
            "downloading",
            false,
            false,
            1,
            ago(idle - 1),
            None
        ));
        assert!(!ok("automatic", "downloading", false, false, 1, None, None));
        // Finishing or finished downloads keep their episodes.
        for state in ["completed", "importing", "import_blocked", "imported"] {
            assert!(
                !ok("automatic", state, false, false, 1, ago(9999), None),
                "{state}"
            );
        }
        // The user's: paused, chosen by hand; another pack; a multi-episode release; paused
        // in the client.
        assert!(!ok(
            "automatic",
            "downloading",
            true,
            false,
            1,
            ago(9999),
            None
        ));
        assert!(!ok("interactive", "queued", false, false, 1, None, None));
        assert!(!ok("automatic", "queued", false, true, 1, None, None));
        assert!(!ok("automatic", "queued", false, false, 2, None, None));
        assert!(!ok(
            "automatic",
            "downloading",
            false,
            false,
            1,
            ago(9999),
            Some("paused")
        ));
    }

    fn slots(rows: &[(&str, Option<i64>)], cap: usize) -> bool {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let rows: Vec<(String, Option<String>, bool)> = rows
            .iter()
            .map(|(s, ago)| {
                (
                    s.to_string(),
                    ago.map(|a| ts(now - time::Duration::seconds(a))),
                    false,
                )
            })
            .collect();
        slot_free(&rows, cap, now)
    }

    #[test]
    fn idle_and_metadata_waiting_grabs_do_not_hold_a_slot() {
        // Three live downloads fill three slots.
        let live = [
            ("downloading", None),
            ("downloading", Some(60)),
            ("downloading", Some(299)),
        ];
        assert!(!slots(&live, 3));
        // The observed queue: one moving, one stalled for 10 min, one waiting for metadata.
        let jam = [
            ("downloading", Some(10)),
            ("downloading", Some(600)),
            ("unconfirmed", None),
        ];
        assert!(slots(&jam, 3), "the dead ones no longer block the queue");
        // Exactly at the threshold counts as idle; just under still holds a slot.
        assert!(slots(
            &[
                ("downloading", Some(300)),
                ("downloading", None),
                ("downloading", None)
            ],
            3
        ));
        assert!(!slots(
            &[
                ("downloading", Some(299)),
                ("downloading", None),
                ("downloading", None)
            ],
            3
        ));
        assert!(slots(&[], 1));
    }

    #[test]
    fn the_engine_never_holds_more_than_twice_the_limit_of_incomplete_torrents() {
        let idle = ("downloading", Some(3600));
        assert!(slots(&[idle; 5], 3), "five idle, six allowed");
        assert!(
            !slots(&[idle; 6], 3),
            "the ceiling holds however idle they are"
        );
        let mixed = [
            idle,
            idle,
            idle,
            idle,
            ("unconfirmed", None),
            ("unconfirmed", None),
        ];
        assert!(!slots(&mixed, 3));
        assert!(!slots(&[idle, idle], 1));
        assert!(slots(&[idle], 1));
    }

    /// What makes a failure no longer need anyone: every episode it covered is in the library
    /// or covered by a download still going.
    #[test]
    fn a_failure_is_made_good_only_when_everything_it_covered_is_owned_or_coming() {
        let ep = |n: u16| MediaId::Episode(crate::ids::SeriesKey::Tvdb(1), 1, n);
        let season = MediaId::Season(crate::ids::SeriesKey::Tvdb(1), 1);
        let failed = |covers: &[MediaId]| Grab {
            id: "g".into(),
            media_id: MediaId::Series(crate::ids::SeriesKey::Tvdb(1)),
            target: season,
            plan_id: None,
            release_ref: String::new(),
            info_hash: String::new(),
            title: String::new(),
            indexer_id: None,
            size: None,
            quality: None,
            revision: None,
            full_season: false,
            category: String::new(),
            save_path: String::new(),
            seed_ratio: None,
            seed_time_minutes: None,
            remove_completed: false,
            remove_failed: false,
            origin: String::new(),
            state: "failed".into(),
            active: false,
            attempts: 0,
            next_attempt_at: String::new(),
            progress: None,
            client_state: None,
            client_name: None,
            last_error: None,
            user_paused: false,
            stalled_since: None,
            problem_since: None,
            absent_since: None,
            last_progress: None,
            failure: None,
            retry: None,
            cleanup: "none".into(),
            cleanup_detail: None,
            cleanup_at: None,
            cleanup_files: None,
            imported_files: 0,
            created_at: String::new(),
            updated_at: String::new(),
            submitted_at: None,
            completed_at: None,
            imported_at: None,
            targets: covers
                .iter()
                .map(|&target| GrabTarget {
                    target,
                    replaces: false,
                })
                .collect(),
            replaced: vec![],
        };
        let owned = |set: &'static [u16]| move |m: MediaId| matches!(m, MediaId::Episode(_, 1, e) if set.contains(&e));
        let none = HashSet::new();
        let g = failed(&[ep(2), ep(3)]);
        assert!(!made_good(&g, owned(&[]), &none), "nothing yet");
        assert!(
            !made_good(&g, owned(&[4]), &none),
            "a different episode never counts"
        );
        // A pack meant to bring E2 and E3 brought only E3: E2 is still missing.
        assert!(
            !made_good(&g, owned(&[3]), &none),
            "partial imports are not enough"
        );
        assert!(made_good(&g, owned(&[2, 3]), &none));
        let coming: HashSet<String> = [ep(2).to_string()].into();
        assert!(
            made_good(&g, owned(&[3]), &coming),
            "the rest is on its way"
        );
        // No recorded coverage: the plan target stands in.
        let mut bare = failed(&[]);
        bare.target = ep(5);
        assert!(!made_good(&bare, owned(&[]), &none));
        assert!(made_good(&bare, owned(&[5]), &none));
        // Only failures are ever made good.
        let mut done = failed(&[ep(2)]);
        done.state = "imported".into();
        assert!(!made_good(&done, owned(&[2]), &none));

        // Not wanted: only when nothing it covered is wanted any more.
        let wanted = |set: &'static [u16]| move |m: MediaId| matches!(m, MediaId::Episode(_, 1, e) if set.contains(&e));
        assert!(!not_wanted(&g, wanted(&[3])), "E3 is still wanted");
        assert!(not_wanted(&g, wanted(&[])), "the season was stopped");
        assert!(!not_wanted(&bare, wanted(&[5])));
        assert!(not_wanted(&bare, wanted(&[])), "plan target stands in");
        assert!(!not_wanted(&done, wanted(&[])), "only failures");
    }

    /// Newest first: E02 and E04 singles get cards; an older pack of both counts on each.
    #[test]
    fn an_older_pack_failure_counts_on_every_card_it_overlaps() {
        let ep = |n: u16| MediaId::Episode(crate::ids::SeriesKey::Tvdb(1), 1, n);
        let (mut shown, mut counts) = (HashMap::new(), HashMap::new());
        assert!(!fold_failure(&mut shown, &mut counts, "e2", &[ep(2)]));
        assert!(!fold_failure(&mut shown, &mut counts, "e4", &[ep(4)]));
        assert!(fold_failure(
            &mut shown,
            &mut counts,
            "pack",
            &[ep(2), ep(4)]
        ));
        assert!(fold_failure(&mut shown, &mut counts, "e2-old", &[ep(2)]));
        assert_eq!(counts.get("e2"), Some(&3));
        assert_eq!(counts.get("e4"), Some(&2));
        // A pack with a unit nobody has shown yet is its own card.
        assert!(!fold_failure(
            &mut shown,
            &mut counts,
            "pack2",
            &[ep(4), ep(5)]
        ));
        assert_eq!(shown.get(&ep(5)).map(String::as_str), Some("pack2"));
    }

    fn t(state: &str, ratio: f64, ratio_limit: f64, seeding: i64, time_limit: i64) -> TorrentInfo {
        serde_json::from_value(json!({
            "hash": "a".repeat(40), "state": state, "progress": 1.0, "amount_left": 0, "ratio": ratio,
            "ratio_limit": ratio_limit, "seeding_time": seeding, "seeding_time_limit": time_limit,
        }))
        .unwrap()
    }

    fn prefs(ratio: Option<f64>, minutes: Option<i64>) -> Preferences {
        Preferences {
            max_ratio_enabled: Some(ratio.is_some()),
            max_ratio: Some(ratio.unwrap_or(-1.0)),
            max_seeding_time_enabled: Some(minutes.is_some()),
            max_seeding_time: Some(minutes.unwrap_or(-1)),
        }
    }

    fn met(s: &Seed) -> bool {
        matches!(s, Seed::Met { .. })
    }

    #[test]
    fn seed_criteria_are_explicit_and_conservative() {
        let p = prefs(None, None);
        // Per-torrent ratio limit met and stopped by the client.
        assert!(met(&seed_criteria(
            &t("pausedUP", 2.1, 2.0, 60, -2),
            Some(60),
            Some(&p),
            Some(2.0),
            None,
            false
        )));
        assert!(met(&seed_criteria(
            &t("stoppedUP", 2.0, 2.0, 60, -2),
            Some(60),
            Some(&p),
            Some(2.0),
            None,
            false
        )));
        // Manually paused before the limit: unmet.
        assert!(!met(&seed_criteria(
            &t("pausedUP", 0.5, 2.0, 60, -2),
            Some(60),
            Some(&p),
            Some(2.0),
            None,
            false
        )));
        // Still seeding even though the ratio is reached.
        assert!(!met(&seed_criteria(
            &t("uploading", 2.5, 2.0, 60, -2),
            Some(60),
            Some(&p),
            Some(2.0),
            None,
            false
        )));
        // Unlimited per torrent and no global limit: never removed automatically.
        assert!(!met(&seed_criteria(
            &t("pausedUP", 9.0, -1.0, 60, -1),
            Some(60),
            Some(&p),
            None,
            None,
            false
        )));
        // Global limit: unknown preferences keep it; enabled global limit applies.
        assert!(matches!(
            seed_criteria(
                &t("pausedUP", 3.0, -2.0, 60, -2),
                Some(60),
                None,
                None,
                None,
                false
            ),
            Seed::Unknown { .. }
        ));
        assert!(met(&seed_criteria(
            &t("pausedUP", 3.0, -2.0, 60, -2),
            Some(60),
            Some(&prefs(Some(3.0), None)),
            None,
            None,
            false
        )));
        assert!(!met(&seed_criteria(
            &t("pausedUP", 2.9, -2.0, 60, -2),
            Some(60),
            Some(&prefs(Some(3.0), None)),
            None,
            None,
            false
        )));
        // Time limit (minutes vs seconds) met; ratio goal recorded at grab time must also be met.
        assert!(met(&seed_criteria(
            &t("pausedUP", 0.1, -1.0, 7200, 120),
            Some(7200),
            Some(&p),
            None,
            Some(120),
            false
        )));
        assert!(!met(&seed_criteria(
            &t("pausedUP", 0.1, -1.0, 7200, 120),
            Some(7200),
            Some(&p),
            Some(2.0),
            None,
            false
        )));
        // The client limit was lowered below the indexer goal: kept.
        assert!(!met(&seed_criteria(
            &t("pausedUP", 1.0, 1.0, 60, -2),
            Some(60),
            Some(&p),
            Some(2.0),
            None,
            false
        )));
        // Missing fields are unknown, never met.
        let mut no_ratio = t("pausedUP", 2.0, 2.0, 60, -2);
        no_ratio.ratio = None;
        assert!(matches!(
            seed_criteria(&no_ratio, Some(60), Some(&p), None, None, false),
            Seed::Unknown { .. }
        ));
        let mut no_limit = t("pausedUP", 2.0, 2.0, 60, -2);
        no_limit.ratio_limit = None;
        assert!(matches!(
            seed_criteria(&no_limit, Some(60), Some(&p), None, None, false),
            Seed::Unknown { .. }
        ));
        // Incomplete is never met.
        let mut partial = t("pausedUP", 5.0, 2.0, 60, -2);
        partial.progress = 0.5;
        assert!(!met(&seed_criteria(
            &partial,
            Some(60),
            Some(&p),
            None,
            None,
            true
        )));
        // Explicit removal ignores the client stop state but keeps the seed goal.
        assert!(met(&seed_criteria(
            &t("uploading", 2.5, 2.0, 60, -2),
            Some(60),
            Some(&p),
            Some(2.0),
            None,
            true
        )));
        assert!(!met(&seed_criteria(
            &t("uploading", 1.5, 2.0, 60, -2),
            Some(60),
            Some(&p),
            Some(2.0),
            None,
            true
        )));
    }

    #[cfg(unix)] // makes symlinks
    #[test]
    fn finish_removal_refuses_changed_and_symlinked_files() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("dl");
        let save = root.clone();
        std::fs::create_dir_all(save.join("Rel")).unwrap();
        let f = save.join("Rel/a.mkv");
        std::fs::write(&f, b"data").unwrap();
        let m = std::fs::metadata(&f).unwrap();
        let tracked = vec![TrackedFile {
            path: f.clone(),
            size: m.len(),
            ino: m.ino(),
        }];
        // Replaced file (different inode, same name and size) is left alone.
        std::fs::write(save.join("Rel/new"), b"data").unwrap();
        std::fs::rename(save.join("Rel/new"), &f).unwrap();
        assert_ne!(std::fs::metadata(&f).unwrap().ino(), m.ino());
        assert!(finish_removal(&root, &save, &tracked).is_err());
        assert!(f.exists());
        // Symlinked directory component is refused.
        let outside = tmp.path().join("library");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("b.mkv"), b"lib").unwrap();
        std::os::unix::fs::symlink(&outside, save.join("Link")).unwrap();
        let lm = std::fs::metadata(outside.join("b.mkv")).unwrap();
        let evil = vec![TrackedFile {
            path: save.join("Link/b.mkv"),
            size: lm.len(),
            ino: lm.ino(),
        }];
        assert!(finish_removal(&root, &save, &evil).is_err());
        assert!(outside.join("b.mkv").exists());
        // A matching file is removed with its empty directory.
        let m = std::fs::metadata(&f).unwrap();
        let ok = vec![TrackedFile {
            path: f.clone(),
            size: m.len(),
            ino: m.ino(),
        }];
        assert_eq!(finish_removal(&root, &save, &ok).unwrap(), 1);
        assert!(!save.join("Rel").exists());
    }
}
