//! Zero-trust companion mod sidecar protocol (`<game_dir>/.packsync/companion/`).
//!
//! PackSync and an optional in-game companion mod (e.g. GTNH 1.7.10) communicate exclusively via
//! single-writer JSON files inside `<game_dir>/.packsync/companion/`:
//!
//! * **PackSync writes**: `status.json`, `checkpoint-request.json`, `checkpoint-ack.json` (and cleans
//!   stale session/checkpoint sidecars on session boundaries).
//! * **Companion mod writes**: `session-state.json`, `checkpoint-ready.json`, and staged world copies
//!   under `checkpoint/<request_id>/files/<game_rel_path>`.
//!
//! Zero-trust invariants:
//! * Every file read from `.packsync/companion/` uses `stat_nofollow` first, rejects symlinks and
//!   oversized payloads, and validates session tokens/IDs and 32-hex `request_id`s.
//! * Checkpoint uploads enforce the full `RuleSet` (including `SEALED` secret rules), BLAKE3 chunking,
//!   and pack verification, uploading *only* content-addressed packs and pack indexes. They **never**
//!   modify `file_index`, `snapshots`, `commits/`, or `HEAD.json`.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::brand::LOCAL_MARKER_DIR;
use crate::db::{InstanceRow, InstanceState, SessionOwner, SessionRow, SessionState, SnapshotState, now_ms};
use crate::engine::{Engine, SyncPhase};
use crate::error::{Error, Result};
use crate::fsutil::{self, FileKind, stat_nofollow};
use crate::graph::Graph;
use crate::hash::Hash;
use crate::ids::{DeviceId, InstanceId, SessionId, SnapshotId};
use crate::launcher::WorldInfo;
use crate::manifest::now_rfc3339;
use crate::pack::{IndexDoc, IndexPack};
use crate::progress::OpCtx;
use crate::scan::{MAX_WALK_FILES, stage_file_content};
use crate::snapshot::{LocalBlobs, manifest_path, staging_root};
use crate::stage::{BlobSink, StagingSink};
use crate::storage::{Quota, StorageError};

pub const STATUS_FORMAT: &str = "packsync.companion.status";
pub const SESSION_STATE_FORMAT: &str = "packsync.companion.session";
pub const CHECKPOINT_REQUEST_FORMAT: &str = "packsync.companion.checkpoint-request";
pub const CHECKPOINT_READY_FORMAT: &str = "packsync.companion.checkpoint-ready";
pub const CHECKPOINT_ACK_FORMAT: &str = "packsync.companion.checkpoint-ack";

pub const COMPANION_VERSION: u32 = 1;
pub const STATUS_HEARTBEAT_TTL_MS: i64 = 180_000;

/// Default periodic mid-session checkpoint interval while `phase == InWorld` (10 minutes).
pub const DEFAULT_CHECKPOINT_INTERVAL_MS: i64 = 10 * 60_000;
/// How long a `checkpoint-request.json` remains valid before expiring (5 minutes).
pub const CHECKPOINT_REQUEST_TTL_MS: i64 = 5 * 60_000;
/// Maximum staged bytes the companion mod should copy in one checkpoint (512 MiB).
pub const CHECKPOINT_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum server-thread barrier budget for copying un-flushed files in the companion mod (250 ms).
pub const CHECKPOINT_MAX_BARRIER_MS: u64 = 250;

/// Size cap (256 KiB) for `status.json`, `session-state.json`, `checkpoint-request.json`, and `checkpoint-ack.json`.
pub const MAX_SIDE_JSON_BYTES: u64 = 256 * 1024;
/// Size cap (4 MiB) for `checkpoint-ready.json`.
pub const MAX_CHECKPOINT_READY_BYTES: u64 = 4 * 1024 * 1024;

const SESSION_META_PREFIX: &str = "companion_session:";
const SESSION_CKPT_INDEXES_PREFIX: &str = "session_checkpoint_indexes:";

// --------------------------------------------------------------------------- paths & safe fs helpers

/// Effective Minecraft directory (`inst.root` when `game_root` is empty, otherwise `inst.root.join(&inst.game_root)`).
pub fn game_dir(inst: &InstanceRow) -> PathBuf {
    if inst.game_root.is_empty() { inst.root.clone() } else { inst.root.join(&inst.game_root) }
}

/// Companion sidecar directory (`<game_dir>/.packsync/companion`).
pub fn companion_dir(inst: &InstanceRow) -> PathBuf {
    game_dir(inst).join(LOCAL_MARKER_DIR).join("companion")
}

/// Validate that `request_id` is strictly 32 lowercase ASCII hex characters (`0-9a-f`).
pub fn is_valid_request_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Ensure `<game_dir>` already exists as a real directory (never prematurely create `.minecraft`),
/// and neither `.packsync` nor `.packsync/companion` is a symlink/file. Creates `.packsync/companion`
/// when `<game_dir>` is ready.
fn ensure_real_companion_dir(inst: &InstanceRow) -> Result<Option<PathBuf>> {
    if !inst.sync_enabled {
        return Ok(None);
    }
    let gdir = game_dir(inst);
    match stat_nofollow(&gdir) {
        Ok(st) if st.kind == FileKind::Dir => {}
        _ => return Ok(None),
    }
    let ps_dir = gdir.join(LOCAL_MARKER_DIR);
    if let Ok(st) = stat_nofollow(&ps_dir)
        && st.kind != FileKind::Dir
    {
        return Err(Error::Unsupported(format!("{} exists and is not a directory", ps_dir.display())));
    }
    let cdir = ps_dir.join("companion");
    if let Ok(st) = stat_nofollow(&cdir)
        && st.kind != FileKind::Dir
    {
        return Err(Error::Unsupported(format!("{} exists and is not a directory", cdir.display())));
    }
    fs::create_dir_all(fsutil::long_path(&cdir)).map_err(|e| Error::io(format!("creating {}", cdir.display()), e))?;
    Ok(Some(cdir))
}

/// Verify `<game_dir>`, `.packsync`, and `.packsync/companion` exist as real directories (no symlinks)
/// without creating anything.
fn existing_real_companion_dir(inst: &InstanceRow) -> Option<PathBuf> {
    let gdir = game_dir(inst);
    if stat_nofollow(&gdir).ok()?.kind != FileKind::Dir {
        return None;
    }
    let ps_dir = gdir.join(LOCAL_MARKER_DIR);
    if stat_nofollow(&ps_dir).ok()?.kind != FileKind::Dir {
        return None;
    }
    let cdir = ps_dir.join("companion");
    if stat_nofollow(&cdir).ok()?.kind != FileKind::Dir {
        return None;
    }
    Some(cdir)
}

/// Remove a file, symlink, or directory tree without ever following symlinks.
fn safe_remove_tree(path: &Path) {
    let Ok(st) = stat_nofollow(path) else { return };
    if st.kind != FileKind::Dir {
        let _ = fsutil::remove_file_if_exists(path);
        return;
    }
    if let Ok(rd) = fs::read_dir(fsutil::long_path(path)) {
        for entry in rd.flatten() {
            let child = entry.path();
            match entry.file_type() {
                Ok(ft) if ft.is_dir() && !ft.is_symlink() => safe_remove_tree(&child),
                _ => {
                    let _ = fsutil::remove_file_if_exists(&child);
                }
            }
        }
    }
    let _ = fs::remove_dir(fsutil::long_path(path));
}

/// Read and parse a sidecar JSON file without following symlinks and strictly bounded by `max_bytes`.
/// Returns `Ok(None)` if the file does not exist.
pub fn read_bounded_nofollow<T: serde::de::DeserializeOwned>(path: &Path, max_bytes: u64) -> Result<Option<T>> {
    let st = match stat_nofollow(path) {
        Ok(st) => st,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io(format!("stat {}", path.display()), e)),
    };
    if st.kind != FileKind::File {
        return Err(Error::invalid("companion sidecar", format!("{} is not a regular file", path.display())));
    }
    if st.size > max_bytes {
        return Err(Error::invalid(
            "companion sidecar",
            format!("{} exceeds maximum size ({} > {} bytes)", path.display(), st.size, max_bytes),
        ));
    }
    let f = match File::open(fsutil::long_path(path)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io(format!("opening {}", path.display()), e)),
    };
    let mut buf = Vec::with_capacity((st.size as usize).min(max_bytes as usize));
    f.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| Error::io(format!("reading {}", path.display()), e))?;
    if buf.len() as u64 > max_bytes {
        return Err(Error::invalid(
            "companion sidecar",
            format!("{} grew past {} bytes while reading", path.display(), max_bytes),
        ));
    }
    let parsed = serde_json::from_slice::<T>(&buf)
        .map_err(|e| Error::invalid("companion sidecar", format!("{}: {e}", path.display())))?;
    Ok(Some(parsed))
}

fn deserialize_opt_session_id<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<SessionId>, D::Error> {
    let opt = Option::<String>::deserialize(d)?;
    match opt {
        None => Ok(None),
        Some(s) if s.is_empty() => Ok(None),
        Some(s) => SessionId::parse(&s).map(Some).map_err(serde::de::Error::custom),
    }
}

// --------------------------------------------------------------------------- wire schemas

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionStatus {
    pub format: String,
    pub version: u32,
    pub updated_ms: i64,
    pub updated: String,
    pub heartbeat_ttl_ms: i64,
    pub instance: CompanionStatusInstance,
    pub device: CompanionStatusDevice,
    pub sync: CompanionStatusSync,
    pub playing_elsewhere: Vec<String>,
    pub worlds: Vec<WorldInfo>,
    pub active_session: Option<CompanionActiveSession>,
    pub checkpoint: CompanionCheckpointStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionStatusInstance {
    pub id: InstanceId,
    pub name: String,
    pub sync_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionStatusDevice {
    pub id: DeviceId,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionStatusSync {
    pub phase: SyncPhase,
    pub state_detail: Option<String>,
    pub base_snapshot: Option<SnapshotId>,
    pub base_short: Option<String>,
    pub last_synced_ms: Option<i64>,
    pub last_synced_by: Option<String>,
    pub pending_snapshots: u32,
    pub pending_pack_bytes: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionActiveSession {
    pub session_id: SessionId,
    pub session_token: String,
    pub owner: SessionOwner,
    pub started_ms: i64,
    pub heartbeat_ms: i64,
    pub offline: bool,
    pub pre_sync: Option<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanionCheckpointState {
    #[default]
    Idle,
    Requested,
    Uploading,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompanionCheckpointStatus {
    pub state: CompanionCheckpointState,
    pub request_id: Option<String>,
    pub last_completed_ms: Option<i64>,
    pub session_packs_uploaded: u64,
    pub session_blobs_uploaded: u64,
    pub session_bytes_uploaded: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanionPhase {
    Starting,
    MainMenu,
    InWorld,
    Multiplayer,
    ExitedClean,
    Crashed,
    Aborted,
}

impl CompanionPhase {
    pub fn is_terminal(self) -> bool {
        matches!(self, CompanionPhase::ExitedClean | CompanionPhase::Crashed | CompanionPhase::Aborted)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanionWorld {
    #[serde(default)]
    pub folder: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, alias = "dimension")]
    pub dimension_id: Option<i32>,
    #[serde(default, alias = "entered_ms")]
    pub opened_ms: Option<i64>,
    #[serde(default)]
    pub last_save_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanionClosedWorld {
    #[serde(default)]
    pub folder: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub closed_ms: Option<i64>,
    #[serde(default)]
    pub closed_cleanly: bool,
    #[serde(default)]
    pub compacted_regions: u32,
    #[serde(default)]
    pub zeroed_sectors: u32,
    #[serde(default)]
    pub truncated_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionSessionState {
    pub format: String,
    pub version: u32,
    #[serde(default)]
    pub boot_id: String,
    #[serde(default, deserialize_with = "deserialize_opt_session_id")]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub session_token: Option<String>,
    #[serde(default)]
    pub env_session_token: Option<String>,
    #[serde(default)]
    pub mod_version: String,
    #[serde(default)]
    pub minecraft_version: String,
    pub jvm_pid: u32,
    pub started_ms: i64,
    pub updated_ms: i64,
    #[serde(default)]
    pub seq: u64,
    pub phase: CompanionPhase,
    #[serde(default)]
    pub clean_exit: bool,
    #[serde(default)]
    pub world: Option<CompanionWorld>,
    #[serde(default)]
    pub last_world: Option<CompanionClosedWorld>,
    #[serde(default)]
    pub crash_report: Option<String>,
    #[serde(default)]
    pub abort_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionCheckpointRequest {
    pub format: String,
    pub version: u32,
    pub request_id: String,
    pub session_id: SessionId,
    pub session_token: String,
    pub requested_ms: i64,
    pub expires_ms: i64,
    pub since_ms: i64,
    pub max_bytes: u64,
    pub max_barrier_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionCheckpointFile {
    pub game_rel_path: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub source_mtime_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionCheckpointReady {
    pub format: String,
    pub version: u32,
    pub request_id: String,
    #[serde(default, deserialize_with = "deserialize_opt_session_id")]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub session_token: Option<String>,
    #[serde(default)]
    pub world_folder: String,
    pub checkpoint_ms: i64,
    pub ready_ms: i64,
    #[serde(default)]
    pub save_flush_ms: u64,
    #[serde(default)]
    pub copy_barrier_ms: u64,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub files: Vec<CompanionCheckpointFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionCheckpointAck {
    pub format: String,
    pub version: u32,
    pub request_id: String,
    pub session_id: SessionId,
    pub completed_ms: i64,
    pub status: String,
    pub next_since_ms: i64,
    pub packs_uploaded: u64,
    pub blobs_new: u64,
    pub bytes_uploaded: u64,
    pub error: Option<String>,
}

/// Trusted PackSync-internal per-session companion state persisted in SQLite (`meta`), shared across
/// `hook pre-launch`, `hook lease`, `hook post-exit`, and the desktop app without trusting sidecar files.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct CompanionSessionMeta {
    pub session_id: Option<SessionId>,
    pub playing_elsewhere: Vec<String>,
    pub pre_sync: Option<String>,
    pub warnings: Vec<String>,
    pub checkpoint: CompanionCheckpointStatus,
    pub next_since_ms: i64,
    pub last_checkpoint_activity_ms: i64,
    pub last_status_write_ms: i64,
}

/// Verify that a parsed `session-state.json` genuinely belongs to open/ending `SessionRow` `s`.
pub fn verify_session_state(st: &CompanionSessionState, s: &SessionRow) -> bool {
    verify_session_identity(st, s) && s.game_pid.is_none_or(|p| p == st.jvm_pid)
}

/// Every check of [`verify_session_state`] except that the writer is the recorded game process.
fn verify_session_identity(st: &CompanionSessionState, s: &SessionRow) -> bool {
    if st.format != SESSION_STATE_FORMAT || st.version != COMPANION_VERSION {
        return false;
    }
    if let Some(sid) = st.session_id
        && sid != s.id
    {
        return false;
    }
    let tok = (!s.token.is_empty()).then_some(s.token.as_str());
    let matches_session = st.session_id == Some(s.id)
        || (tok.is_some() && st.session_token.as_deref() == tok)
        || (tok.is_some() && st.env_session_token.as_deref() == tok);
    if !matches_session {
        return false;
    }
    if st.started_ms < s.started_ms.saturating_sub(5_000) {
        return false;
    }
    st.updated_ms >= st.started_ms
}

fn verify_checkpoint_ready(ready: &CompanionCheckpointReady, s: &SessionRow) -> Result<()> {
    if ready.format != CHECKPOINT_READY_FORMAT || ready.version != COMPANION_VERSION {
        return Err(Error::invalid("companion checkpoint", "unsupported checkpoint-ready format or version"));
    }
    if !is_valid_request_id(&ready.request_id) {
        return Err(Error::invalid(
            "companion checkpoint",
            "checkpoint request_id must be 32 lowercase ASCII hex characters",
        ));
    }
    if let Some(sid) = ready.session_id
        && sid != s.id
    {
        return Err(Error::invalid("companion checkpoint", "checkpoint session_id does not match active session"));
    }
    if let Some(tok) = ready.session_token.as_deref().filter(|t| !t.is_empty())
        && tok != s.token
    {
        return Err(Error::invalid("companion checkpoint", "checkpoint session_token does not match active session"));
    }
    let tok = (!s.token.is_empty()).then_some(s.token.as_str());
    let authenticated = ready.session_id == Some(s.id) || (tok.is_some() && ready.session_token.as_deref() == tok);
    if !authenticated {
        return Err(Error::invalid(
            "companion checkpoint",
            "checkpoint-ready.json carries no valid session_id or session_token",
        ));
    }
    Ok(())
}

// --------------------------------------------------------------------------- Engine methods

impl Engine {
    fn session_meta_key(id: InstanceId) -> String {
        format!("{SESSION_META_PREFIX}{id}")
    }

    pub(crate) fn load_companion_session_meta(&self, id: InstanceId, session_id: SessionId) -> CompanionSessionMeta {
        self.db
            .meta_get(&Self::session_meta_key(id))
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<CompanionSessionMeta>(&s).ok())
            .filter(|m| m.session_id == Some(session_id))
            .unwrap_or_else(|| CompanionSessionMeta { session_id: Some(session_id), ..Default::default() })
    }

    pub(crate) fn save_companion_session_meta(&self, id: InstanceId, meta: &CompanionSessionMeta) {
        if let Ok(json) = serde_json::to_string(meta) {
            let _ = self.db.meta_set(&Self::session_meta_key(id), &json);
        }
    }

    pub(crate) fn clear_companion_session_meta(&self, id: InstanceId) {
        let _ = self.db.meta_delete(&Self::session_meta_key(id));
    }

    pub(crate) fn init_companion_session_meta(
        &self,
        inst: &InstanceRow,
        s: &SessionRow,
        playing_elsewhere: Vec<String>,
    ) -> CompanionSessionMeta {
        let mut warnings = Vec::new();
        if !playing_elsewhere.is_empty() {
            warnings.push(format!("{} appears to be playing this instance right now.", playing_elsewhere.join(", ")));
        }
        let since = inst
            .last_scan_ms
            .unwrap_or_else(|| s.started_ms.saturating_sub(5_000))
            .min(s.started_ms.saturating_sub(5_000))
            .max(0);
        let meta = CompanionSessionMeta {
            session_id: Some(s.id),
            playing_elsewhere,
            pre_sync: None,
            warnings,
            checkpoint: CompanionCheckpointStatus::default(),
            next_since_ms: since,
            last_checkpoint_activity_ms: s.started_ms,
            last_status_write_ms: 0,
        };
        self.save_companion_session_meta(inst.id, &meta);
        meta
    }

    /// Attach launch-level context (`pre_sync` outcome name and user-facing `warnings`, redacted) to the
    /// active session's `status.json`. Best effort.
    pub fn set_companion_session_context(
        &self,
        id: InstanceId,
        session_id: SessionId,
        pre_sync: Option<String>,
        warnings: Vec<String>,
    ) {
        let Ok(inst) = self.instance(id) else { return };
        let Ok(Some(s)) = self.db.session_get(session_id) else { return };
        if !matches!(s.state, SessionState::Starting | SessionState::Running) {
            return;
        }
        let mut meta = self.load_companion_session_meta(id, session_id);
        meta.pre_sync = pre_sync;
        meta.warnings = warnings.into_iter().map(|w| crate::redact::redact(&w).into_owned()).collect();
        self.save_companion_session_meta(id, &meta);
        self.write_companion_status_session(&inst, &s);
    }

    pub(crate) fn add_session_checkpoint_index(&self, id: InstanceId, index_id: Hash) -> Result<()> {
        let key = format!("{SESSION_CKPT_INDEXES_PREFIX}{id}");
        self.db.meta_update(&key, |cur| {
            let mut list: Vec<Hash> = cur.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
            if !list.contains(&index_id) {
                list.push(index_id);
            }
            serde_json::to_string(&list).ok()
        })
    }

    pub(crate) fn session_checkpoint_indexes(&self, id: InstanceId) -> Result<Vec<Hash>> {
        let key = format!("{SESSION_CKPT_INDEXES_PREFIX}{id}");
        Ok(self.db.meta_get(&key)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default())
    }

    pub(crate) fn clear_session_checkpoint_indexes(&self, id: InstanceId) -> Result<()> {
        self.db.meta_delete(&format!("{SESSION_CKPT_INDEXES_PREFIX}{id}"))
    }

    /// Read and cryptographically/structurally verify `<game_dir>/.packsync/companion/session-state.json`
    /// against `s`. Returns `None` if absent, malformed, symlinked, oversized, or unverified.
    pub fn verified_session_state(&self, inst: &InstanceRow, s: &SessionRow) -> Option<CompanionSessionState> {
        let cdir = existing_real_companion_dir(inst)?;
        let path = cdir.join("session-state.json");
        let st = read_bounded_nofollow::<CompanionSessionState>(&path, MAX_SIDE_JSON_BYTES).ok()??;
        verify_session_state(&st, s).then_some(st)
    }

    /// Clean stale session and checkpoint sidecars (`session-state.json` and `checkpoint*`), leaving
    /// `status.json` intact. Never creates `.minecraft` or follows symlinks.
    pub fn reset_session_sidecars(&self, inst: &InstanceRow) {
        let Some(cdir) = existing_real_companion_dir(inst) else { return };
        for file in ["session-state.json", "checkpoint-request.json", "checkpoint-ready.json", "checkpoint-ack.json"] {
            safe_remove_tree(&cdir.join(file));
        }
        safe_remove_tree(&cdir.join("checkpoint"));
    }

    /// Remove the entire `<game_dir>/.packsync/companion` directory (used on `disable_sync`), and remove
    /// `<game_dir>/.packsync` if it is now empty.
    pub fn remove_companion_dir(&self, inst: &InstanceRow) {
        let gdir = game_dir(inst);
        if stat_nofollow(&gdir).ok().map(|s| s.kind) != Some(FileKind::Dir) {
            return;
        }
        let ps_dir = gdir.join(LOCAL_MARKER_DIR);
        if stat_nofollow(&ps_dir).ok().map(|s| s.kind) != Some(FileKind::Dir) {
            return;
        }
        safe_remove_tree(&ps_dir.join("companion"));
        let _ = fs::remove_dir(fsutil::long_path(&ps_dir));
    }

    fn build_local_sync_summary(&self, inst: &InstanceRow) -> Result<(CompanionStatusSync, Vec<WorldInfo>)> {
        let rows = self.db.snapshots(inst.id)?;
        let base_row = inst.base_snapshot.and_then(|b| rows.iter().find(|r| r.id == b));
        let unpublished: Vec<_> = rows
            .iter()
            .filter(|r| matches!(r.state, SnapshotState::LocalComplete | SnapshotState::Uploading))
            .collect();
        let (mut pack_bytes, mut next_retry, mut last_error) = (0u64, None::<i64>, None::<String>);
        for s in &unpublished {
            for p in self.db.staged_for(s.id)?.into_iter().filter(|p| !p.uploaded) {
                pack_bytes += p.size;
                if let Some(t) = p.next_attempt_ms {
                    next_retry = Some(next_retry.map_or(t, |c| c.min(t)));
                }
                if p.last_error.is_some() {
                    last_error = p.last_error.clone();
                }
            }
        }
        if last_error.is_none() && !unpublished.is_empty() {
            last_error = self.db.publish_blocked(inst.id)?;
        }
        let phase = if !inst.sync_enabled {
            SyncPhase::NotEnabled
        } else {
            match inst.state {
                InstanceState::Conflict => SyncPhase::Conflict,
                InstanceState::CrashPending => SyncPhase::CrashPending,
                InstanceState::Restoring => SyncPhase::Restoring,
                InstanceState::Unavailable => SyncPhase::Unavailable,
                InstanceState::Ok => match base_row.map(|r| r.state) {
                    None => SyncPhase::NotEnabled,
                    Some(SnapshotState::LocalComplete) if last_error.is_none() && next_retry.is_none() => {
                        SyncPhase::LocalSnapshotComplete
                    }
                    Some(SnapshotState::LocalComplete) | Some(SnapshotState::Uploading) => SyncPhase::UploadPending,
                    Some(SnapshotState::Published) => SyncPhase::CloudPublished,
                    Some(SnapshotState::Visible) | Some(SnapshotState::Remote) => SyncPhase::ReadyOnOtherDevices,
                },
            }
        };
        let last_synced_by = rows
            .iter()
            .filter(|r| r.state.is_in_cloud())
            .max_by_key(|r| r.created.clone())
            .and_then(|r| r.device_name.clone());
        let worlds = inst
            .base_snapshot
            // Only the local copy (never the cloud), decoded once and then kept: this runs every few seconds
            // while the game is open
            .filter(|b| manifest_path(&self.cfg.state_dir, *b).is_file())
            .and_then(|b| self.manifest_shared(inst.id, b, &OpCtx::detached()).ok())
            .map(|m| m.worlds.clone())
            .unwrap_or_else(|| crate::worlds::list_worlds(&game_dir(inst)));
        let sync = CompanionStatusSync {
            phase,
            state_detail: inst.state_detail.as_ref().map(|d| crate::redact::redact(d).into_owned()),
            base_snapshot: inst.base_snapshot,
            base_short: inst.base_snapshot.map(|b| b.short()),
            last_synced_ms: inst.last_synced_ms,
            last_synced_by,
            pending_snapshots: unpublished.len() as u32,
            pending_pack_bytes: pack_bytes,
            last_error: last_error.map(|e| crate::redact::redact(&e).into_owned()),
        };
        Ok((sync, worlds))
    }

    /// Write `status.json` for an idle instance (no active play session). Best effort; guarded by
    /// `inst.sync_enabled && game_dir(&inst).is_dir()`.
    pub fn write_companion_status_idle(&self, id: InstanceId) {
        let Ok(inst) = self.instance(id) else { return };
        let Ok(Some(cdir)) = ensure_real_companion_dir(&inst) else { return };
        let Ok((sync, worlds)) = self.build_local_sync_summary(&inst) else { return };
        let (dev_id, dev_name) = self.device();
        let now = now_ms();
        let doc = CompanionStatus {
            format: STATUS_FORMAT.into(),
            version: COMPANION_VERSION,
            updated_ms: now,
            updated: now_rfc3339(),
            heartbeat_ttl_ms: STATUS_HEARTBEAT_TTL_MS,
            instance: CompanionStatusInstance { id: inst.id, name: inst.name.clone(), sync_enabled: inst.sync_enabled },
            device: CompanionStatusDevice { id: dev_id, name: dev_name },
            sync,
            playing_elsewhere: vec![],
            worlds,
            active_session: None,
            checkpoint: CompanionCheckpointStatus::default(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&doc) {
            let _ = fsutil::write_atomic(&cdir.join("status.json"), &bytes);
        }
    }

    /// Write `status.json` for an active play session `s`. Re-checks that `s` is still open in SQLite so
    /// a background heartbeat thread never clobbers `end_session`'s idle status.
    pub fn write_companion_status_session(&self, inst: &InstanceRow, s: &SessionRow) {
        let Ok(Some(cur)) = self.db.session_get(s.id) else { return };
        if !matches!(cur.state, SessionState::Starting | SessionState::Running) {
            return;
        }
        let Ok(fresh_inst) = self.instance(inst.id) else { return };
        let Ok(Some(cdir)) = ensure_real_companion_dir(&fresh_inst) else { return };
        let Ok((sync, worlds)) = self.build_local_sync_summary(&fresh_inst) else { return };
        let mut meta = self.load_companion_session_meta(fresh_inst.id, cur.id);
        let mut ckpt = meta.checkpoint.clone();
        ckpt.last_error = ckpt.last_error.map(|e| crate::redact::redact(&e).into_owned());
        let (dev_id, dev_name) = self.device();
        let now = now_ms();
        let doc = CompanionStatus {
            format: STATUS_FORMAT.into(),
            version: COMPANION_VERSION,
            updated_ms: now,
            updated: now_rfc3339(),
            heartbeat_ttl_ms: STATUS_HEARTBEAT_TTL_MS,
            instance: CompanionStatusInstance {
                id: fresh_inst.id,
                name: fresh_inst.name.clone(),
                sync_enabled: fresh_inst.sync_enabled,
            },
            device: CompanionStatusDevice { id: dev_id, name: dev_name },
            sync,
            playing_elsewhere: meta.playing_elsewhere.clone(),
            worlds,
            active_session: Some(CompanionActiveSession {
                session_id: cur.id,
                session_token: cur.token.clone(),
                owner: cur.owner,
                started_ms: cur.started_ms,
                heartbeat_ms: now,
                offline: cur.offline,
                pre_sync: meta.pre_sync.clone(),
                warnings: meta.warnings.clone(),
            }),
            checkpoint: ckpt,
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&doc)
            && fsutil::write_atomic(&cdir.join("status.json"), &bytes).is_ok()
        {
            meta.last_status_write_ms = now;
            self.save_companion_session_meta(fresh_inst.id, &meta);
        }
    }

    /// Refresh `status.json` according to whether `id` currently has an open play session or is idle.
    pub fn refresh_companion_status(&self, id: InstanceId) {
        let Ok(inst) = self.instance(id) else { return };
        match self.db.sessions_open(id).ok().and_then(|v| v.into_iter().next()) {
            Some(s) => self.write_companion_status_session(&inst, &s),
            None => self.write_companion_status_idle(id),
        }
    }

    /// Request a mid-session world checkpoint from the companion mod by writing `checkpoint-request.json`
    /// and updating `status.json`.
    pub fn request_companion_checkpoint(&self, id: InstanceId, since_ms: i64) -> Result<CompanionCheckpointRequest> {
        let inst = self.instance(id)?;
        let s = self
            .db
            .sessions_open(id)?
            .into_iter()
            .next()
            .ok_or_else(|| Error::NotFound(format!("no open play session for instance {id}")))?;
        let cdir = ensure_real_companion_dir(&inst)?
            .ok_or_else(|| Error::InstanceUnavailable(format!("{} does not exist yet", game_dir(&inst).display())))?;
        let now = now_ms();
        let req = CompanionCheckpointRequest {
            format: CHECKPOINT_REQUEST_FORMAT.into(),
            version: COMPANION_VERSION,
            request_id: uuid::Uuid::new_v4().simple().to_string(),
            session_id: s.id,
            session_token: s.token.clone(),
            requested_ms: now,
            expires_ms: now + CHECKPOINT_REQUEST_TTL_MS,
            since_ms: since_ms.max(0),
            max_bytes: CHECKPOINT_MAX_BYTES,
            max_barrier_ms: CHECKPOINT_MAX_BARRIER_MS,
        };
        let bytes = serde_json::to_vec_pretty(&req)?;
        fsutil::write_atomic(&cdir.join("checkpoint-request.json"), &bytes)
            .map_err(|e| Error::io("writing checkpoint-request.json", e))?;

        let mut meta = self.load_companion_session_meta(id, s.id);
        meta.checkpoint.state = CompanionCheckpointState::Requested;
        meta.checkpoint.request_id = Some(req.request_id.clone());
        meta.checkpoint.last_error = None;
        meta.last_checkpoint_activity_ms = now;
        self.save_companion_session_meta(id, &meta);
        self.write_companion_status_session(&inst, &s);
        Ok(req)
    }

    /// Zero-trust ingestion of a companion mod's staged checkpoint (`checkpoint-ready.json` +
    /// `checkpoint/<request_id>/files/...`).
    ///
    /// Returns `Ok(None)` when no `checkpoint-ready.json` is waiting (or no session is open).
    /// Returns `Err(...)` if `checkpoint-ready.json` is malformed, oversized, symlinked, or carries an
    /// invalid `request_id` or forged session credentials (cleaning up the offending `checkpoint-ready.json`).
    pub fn ingest_companion_checkpoint(&self, id: InstanceId, ctx: &OpCtx) -> Result<Option<CompanionCheckpointAck>> {
        let inst = self.instance(id)?;
        let Some(cdir) = existing_real_companion_dir(&inst) else { return Ok(None) };
        let ready_path = cdir.join("checkpoint-ready.json");
        if stat_nofollow(&ready_path).is_err() {
            return Ok(None);
        }

        let _ckpt_lock =
            crate::lock::InstanceLock::try_acquire_kind(&self.locks_dir(), id, "checkpoint", "checkpoint-upload")?;

        let Some(s) = self.db.sessions_open(id)?.into_iter().next() else {
            return Ok(None);
        };
        let ready = match read_bounded_nofollow::<CompanionCheckpointReady>(&ready_path, MAX_CHECKPOINT_READY_BYTES) {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(None),
            Err(e) => {
                safe_remove_tree(&ready_path);
                return Err(e);
            }
        };
        if let Err(e) = verify_checkpoint_ready(&ready, &s) {
            safe_remove_tree(&ready_path);
            if is_valid_request_id(&ready.request_id) {
                safe_remove_tree(&cdir.join("checkpoint").join(&ready.request_id));
            }
            return Err(e);
        }

        let req_path = cdir.join("checkpoint-request.json");
        let prev_since_ms = read_bounded_nofollow::<CompanionCheckpointRequest>(&req_path, MAX_SIDE_JSON_BYTES)
            .ok()
            .flatten()
            .filter(|r| r.request_id == ready.request_id)
            .map(|r| r.since_ms)
            .unwrap_or_else(|| self.load_companion_session_meta(id, s.id).next_since_ms);

        {
            let mut meta = self.load_companion_session_meta(id, s.id);
            meta.checkpoint.state = CompanionCheckpointState::Uploading;
            meta.checkpoint.request_id = Some(ready.request_id.clone());
            self.save_companion_session_meta(id, &meta);
            self.write_companion_status_session(&inst, &s);
        }

        let tmp_dir = staging_root(&self.cfg.state_dir).join(format!("tmp-ckpt-{}", uuid::Uuid::new_v4().simple()));
        let req_dir = cdir.join("checkpoint").join(&ready.request_id);

        // Newest mtime among the files this checkpoint got through, when the mod listed them oldest first
        let mut resume_since_ms: Option<i64> = None;
        let upload_res: Result<(String, u64, u64, u64, bool)> = (|| {
            if s.offline || !self.has_storage() {
                return Err(Error::Storage(StorageError::Offline(
                    "session is offline; mid-session checkpoint skipped".into(),
                )));
            }
            self.guard_provider(&inst)?;
            let remote = self.remote()?;
            let (rules, _) = self.rules_for(&inst, ctx)?;
            let policies = self.policies_for(&inst);

            let unpublished = Graph::load(&self.db, id)?.unpublished_in_order();
            let pending_local = LocalBlobs::of_lineage(&self.db, &self.cfg.state_dir, id, &unpublished)?;
            let sink = StagingSink::new(
                self.db.clone(),
                tmp_dir.clone(),
                self.cfg.snapshot.pack_target,
                self.cfg.snapshot.zstd_level,
                pending_local.hashes(),
            )?;

            let ckpt_parent = cdir.join("checkpoint");
            let files_dir = req_dir.join("files");
            let real_files_dir = stat_nofollow(&ckpt_parent).ok().map(|st| st.kind) == Some(FileKind::Dir)
                && stat_nofollow(&req_dir).ok().map(|st| st.kind) == Some(FileKind::Dir)
                && stat_nofollow(&files_dir).ok().map(|st| st.kind) == Some(FileKind::Dir);

            let mut capped_by_sidecar = ready.files.len() > MAX_WALK_FILES;
            if real_files_dir {
                let mut seen_paths = std::collections::HashSet::with_capacity(ready.files.len().min(MAX_WALK_FILES));
                let mut staged_input_bytes = 0u64;
                let mut oldest_first = true;
                let mut handled_up_to: Option<i64> = None;
                for f in ready.files.iter().take(MAX_WALK_FILES) {
                    ctx.check()?;
                    if handled_up_to.is_some_and(|m| f.source_mtime_ms < m) {
                        oldest_first = false;
                    }
                    if !seen_paths.insert(f.game_rel_path.as_str()) {
                        continue;
                    }
                    let Ok(abs) = crate::paths::join_safe(&files_dir, &f.game_rel_path) else {
                        self.db.event(
                            Some(id),
                            "warn",
                            "companion_bad_path",
                            &format!("ignoring unsafe companion checkpoint path {:?}", f.game_rel_path),
                        );
                        continue;
                    };
                    if crate::paths::ensure_no_symlink_ancestors(&files_dir, &f.game_rel_path).is_err() {
                        self.db.event(
                            Some(id),
                            "warn",
                            "companion_symlink",
                            &format!("ignoring symlinked companion checkpoint path {:?}", f.game_rel_path),
                        );
                        continue;
                    }
                    let Ok(st) = stat_nofollow(&abs) else { continue };
                    if st.kind != FileKind::File {
                        continue;
                    }
                    let inst_rel_path = if inst.game_root.is_empty() {
                        f.game_rel_path.clone()
                    } else {
                        format!("{}/{}", inst.game_root, f.game_rel_path)
                    };
                    if crate::paths::validate_relpath(&inst_rel_path).is_err() {
                        continue;
                    }
                    let d = rules.decide(&inst_rel_path);
                    if !d.include {
                        continue;
                    }
                    if staged_input_bytes.saturating_add(st.size) > CHECKPOINT_MAX_BYTES {
                        capped_by_sidecar = true;
                        break;
                    }
                    handled_up_to = Some(handled_up_to.map_or(f.source_mtime_ms, |m| m.max(f.source_mtime_ms)));
                    staged_input_bytes = staged_input_bytes.saturating_add(st.size);
                    let read_res = stage_file_content(
                        &abs,
                        &inst_rel_path,
                        st.size,
                        &d,
                        &sink,
                        &self.cfg.snapshot.chunking,
                        &policies,
                    );
                    let flushed = sink.end_of_file();
                    read_res?;
                    flushed?;
                }
                if oldest_first {
                    resume_since_ms = handled_up_to;
                }
            }

            let staged = sink.finish()?;
            if staged.packs.is_empty() {
                return Ok(("unchanged".into(), 0, 0, 0, capped_by_sidecar));
            }

            check_checkpoint_quota(&remote, &staged.packs, ctx)?;

            let mut infos = Vec::with_capacity(staged.packs.len());
            let mut bytes_uploaded = 0u64;
            let mut packs_uploaded = 0u64;
            for p in &staged.packs {
                let info = match remote.stat_pack(p.id, ctx)? {
                    Some(info) if info.size == p.size => info,
                    _ => {
                        bytes_uploaded += p.size;
                        packs_uploaded += 1;
                        remote.put_pack(&p.path, p.id, p.size, ctx)?
                    }
                };
                infos.push(info);
            }
            let doc = IndexDoc::new(
                staged.packs.iter().map(|p| IndexPack { id: p.id, size: p.size, blobs: p.entries.clone() }).collect(),
            );
            let index_id = remote.put_index(&doc, ctx)?;
            for (p, info) in doc.packs.iter().zip(&infos) {
                match remote.stat_pack(p.id, ctx)? {
                    Some(i) if i.size == p.size => remote.note_uploaded_pack(p, info)?,
                    other => {
                        return Err(Error::Corrupt(format!(
                            "checkpoint pack {} did not verify after upload (cloud reports {:?} bytes, expected {})",
                            p.id.short(),
                            other.map(|i| i.size),
                            p.size
                        )));
                    }
                }
            }
            remote.note_uploaded_index(index_id)?;
            self.add_session_checkpoint_index(id, index_id)?;
            Ok(("uploaded".into(), packs_uploaded, staged.stats.blobs_new, bytes_uploaded, capped_by_sidecar))
        })();

        // Always clean up local staging, staged mod files, and request/ready markers before writing ack.
        let _ = fs::remove_dir_all(&tmp_dir);
        safe_remove_tree(&req_dir);
        safe_remove_tree(&req_path);
        safe_remove_tree(&ready_path);

        let completed_ms = now_ms();
        let (ack, ckpt_state) = match upload_res {
            Ok((status, packs_uploaded, blobs_new, bytes_uploaded, capped_by_sidecar)) => {
                let next_since_ms = if ready.truncated || capped_by_sidecar {
                    // Every file not yet uploaded is at least as new as the last one that was; without
                    // this, each checkpoint would re-copy the same oldest files and never reach the rest
                    resume_since_ms.map_or(prev_since_ms, |m| m.clamp(prev_since_ms, completed_ms.max(prev_since_ms)))
                } else {
                    ready.checkpoint_ms.clamp(prev_since_ms, completed_ms.max(prev_since_ms))
                };
                (
                    CompanionCheckpointAck {
                        format: CHECKPOINT_ACK_FORMAT.into(),
                        version: COMPANION_VERSION,
                        request_id: ready.request_id,
                        session_id: s.id,
                        completed_ms,
                        status,
                        next_since_ms,
                        packs_uploaded,
                        blobs_new,
                        bytes_uploaded,
                        error: None,
                    },
                    CompanionCheckpointState::Completed,
                )
            }
            Err(e) => {
                let redacted = crate::redact::redact(&e.to_string()).into_owned();
                (
                    CompanionCheckpointAck {
                        format: CHECKPOINT_ACK_FORMAT.into(),
                        version: COMPANION_VERSION,
                        request_id: ready.request_id,
                        session_id: s.id,
                        completed_ms,
                        status: "skipped".into(),
                        next_since_ms: prev_since_ms,
                        packs_uploaded: 0,
                        blobs_new: 0,
                        bytes_uploaded: 0,
                        error: Some(redacted),
                    },
                    CompanionCheckpointState::Failed,
                )
            }
        };

        if let Ok(Some(cdir)) = ensure_real_companion_dir(&inst)
            && let Ok(bytes) = serde_json::to_vec_pretty(&ack)
        {
            let _ = fsutil::write_atomic(&cdir.join("checkpoint-ack.json"), &bytes);
        }

        let mut meta = self.load_companion_session_meta(id, s.id);
        meta.checkpoint.state = ckpt_state;
        meta.checkpoint.request_id = Some(ack.request_id.clone());
        if ckpt_state == CompanionCheckpointState::Completed {
            meta.checkpoint.last_completed_ms = Some(completed_ms);
            meta.checkpoint.session_packs_uploaded += ack.packs_uploaded;
            meta.checkpoint.session_blobs_uploaded += ack.blobs_new;
            meta.checkpoint.session_bytes_uploaded += ack.bytes_uploaded;
            meta.checkpoint.last_error = None;
        } else {
            meta.checkpoint.last_error = ack.error.clone();
        }
        meta.next_since_ms = ack.next_since_ms;
        meta.last_checkpoint_activity_ms = completed_ms;
        self.save_companion_session_meta(id, &meta);
        self.write_companion_status_session(&inst, &s);

        Ok(Some(ack))
    }

    /// Periodic session sidecar driver called by `keep_lease_fresh` and `App::launch`:
    /// adopts `jvm_pid` from verified `session-state.json`, ingests any `checkpoint-ready.json`,
    /// periodically requests checkpoints when `phase == InWorld && !offline`, and keeps `status.json` fresh.
    pub fn companion_poll_session(&self, id: InstanceId, every_checkpoint_ms: i64, ctx: &OpCtx) -> Result<()> {
        let inst = self.instance(id)?;
        if !inst.sync_enabled {
            return Ok(());
        }
        if stat_nofollow(&game_dir(&inst)).ok().map(|st| st.kind) != Some(FileKind::Dir) {
            return Ok(());
        }
        let Some(mut s) = self.db.sessions_open(id)?.into_iter().next() else {
            return Ok(());
        };
        let unverified = existing_real_companion_dir(&inst).and_then(|cdir| {
            read_bounded_nofollow::<CompanionSessionState>(&cdir.join("session-state.json"), MAX_SIDE_JSON_BYTES)
                .ok()
                .flatten()
        });
        let mut state_changed = false;
        // Adopt the mod's JVM as the game: when none is recorded yet, or when the recorded one is a
        // wrapper that relaunched Java (lwjgl3ify) and the mod's JVM is its descendant
        if let Some(st) = &unverified
            && verify_session_identity(st, &s)
            && s.game_pid != Some(st.jvm_pid)
            && s.game_pid.is_none_or(|p| crate::proc::is_descendant_of(st.jvm_pid, p))
            && !st.phase.is_terminal()
            && crate::proc::pid_alive(st.jvm_pid, None)
        {
            let start_ms = crate::proc::process_start_ms(st.jvm_pid).unwrap_or(st.started_ms);
            if self.session_running(s.id, st.jvm_pid, start_ms).is_ok()
                && let Ok(Some(updated)) = self.db.session_get(s.id)
            {
                s = updated;
                state_changed = true;
            }
        }
        let verified = unverified.filter(|st| verify_session_state(st, &s));

        if !s.offline && self.has_storage() {
            let has_ready = existing_real_companion_dir(&inst)
                .is_some_and(|cdir| stat_nofollow(&cdir.join("checkpoint-ready.json")).is_ok());
            if has_ready {
                let _ = self.ingest_companion_checkpoint(id, ctx);
                return Ok(());
            }

            if every_checkpoint_ms > 0
                && let Some(st) = &verified
                && st.phase == CompanionPhase::InWorld
                && now_ms().saturating_sub(st.updated_ms) < STATUS_HEARTBEAT_TTL_MS
            {
                let now = now_ms();
                let pending_req = existing_real_companion_dir(&inst)
                    .and_then(|cdir| {
                        read_bounded_nofollow::<CompanionCheckpointRequest>(
                            &cdir.join("checkpoint-request.json"),
                            MAX_SIDE_JSON_BYTES,
                        )
                        .ok()
                        .flatten()
                    })
                    .is_some_and(|r| r.session_id == s.id && now < r.expires_ms);
                if !pending_req {
                    let meta = self.load_companion_session_meta(id, s.id);
                    let last = meta.last_checkpoint_activity_ms.max(s.started_ms);
                    if now.saturating_sub(last) >= every_checkpoint_ms {
                        let _ = self.request_companion_checkpoint(id, meta.next_since_ms);
                        return Ok(());
                    }
                }
            }
        }

        let meta = self.load_companion_session_meta(id, s.id);
        let status_missing =
            existing_real_companion_dir(&inst).is_none_or(|cdir| stat_nofollow(&cdir.join("status.json")).is_err());
        if state_changed || status_missing || now_ms().saturating_sub(meta.last_status_write_ms) >= 5_000 {
            self.write_companion_status_session(&inst, &s);
        }
        Ok(())
    }
}

fn check_checkpoint_quota(
    remote: &crate::remote::Remote,
    packs: &[crate::pack::FinishedPack],
    ctx: &OpCtx,
) -> Result<()> {
    let caps = remote.storage.capabilities();
    if let Some(max_obj) = caps.max_object_size {
        for p in packs {
            if p.size > max_obj {
                return Err(Error::Storage(StorageError::QuotaExceeded(format!(
                    "checkpoint pack ({} bytes) exceeds the server's {max_obj}-byte object limit",
                    p.size
                ))));
            }
        }
    }
    let needed: u64 = packs.iter().map(|p| p.size).sum();
    if needed == 0 {
        return Ok(());
    }
    match remote.storage.quota(ctx) {
        Ok(Some(Quota { used, total: Some(total) })) => {
            let remaining = total.saturating_sub(used);
            if needed > remaining {
                return Err(Error::Storage(StorageError::QuotaExceeded(format!(
                    "checkpoint requires {needed} bytes, only {remaining} of {total} bytes remaining"
                ))));
            }
            Ok(())
        }
        Err(StorageError::QuotaExceeded(m)) => Err(Error::Storage(StorageError::QuotaExceeded(m))),
        Err(StorageError::Cancelled) => Err(Error::Cancelled),
        _ => Ok(()),
    }
}
