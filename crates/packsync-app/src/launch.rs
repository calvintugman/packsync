//! "Sync → play → save → upload" for one instance, and the launcher-hook entry points.
//!
//! **One component owns the sync of a launch.** When PackSync itself starts the game it owns the
//! session; installed launcher hooks then only report the clean-exit signal. When the game is started
//! from the launcher (hooks installed), the hooks own it. This is decided by the open session in the
//! local database, never by environment variables (a running Prism forwards `--launch` and the
//! variables never reach the hooks).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use packsync_core::db::{InstanceRow, SessionOwner, SessionRow, SessionState, now_ms};
use packsync_core::engine::{BeginSession, EndReport, ExitInfo, ReconcileOpts, ReconcileReport};
use packsync_core::error::{Error, ErrorCode, Result};
use packsync_core::ids::{InstanceId, SessionId};
use packsync_core::launcher::{LaunchRequest, LauncherRef};
use packsync_core::proc::{find_writers, pid_alive, process_start_ms};
use packsync_core::progress::{CancelToken, Level, NullSink, OpCtx, Phase};
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::events::AppEvent;
use crate::settings::OfflinePolicy;

#[derive(Debug, Clone)]
pub struct LaunchTiming {
    /// How often the process table is checked.
    pub poll: Duration,
    /// How long to wait for the game process to appear (downloads, sign-in prompts, ...).
    pub start_timeout: Duration,
    /// How long the launcher process may linger after the game ended before its status is ignored.
    pub exit_grace: Duration,
    /// How long to wait for the post-exit hook's clean-exit signal after the game ended.
    pub signal_wait: Duration,
}

impl Default for LaunchTiming {
    fn default() -> Self {
        // PACKSYNC_LAUNCH_POLL_MS: how often the process table is checked (default 500 ms).
        let poll_ms = std::env::var(packsync_core::brand::env_var("LAUNCH_POLL_MS"))
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(500)
            .clamp(10, 5_000);
        Self {
            poll: Duration::from_millis(poll_ms),
            start_timeout: Duration::from_secs(15 * 60),
            exit_grace: Duration::from_secs(10),
            signal_wait: Duration::from_secs(15),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LaunchOptions {
    pub offline_player: Option<String>,
    pub profile: Option<String>,
    /// Do not contact the cloud before the game starts (play the local copy).
    #[serde(default)]
    pub skip_sync: bool,
    /// Do not upload after the game ends (the snapshot stays local until the next upload).
    #[serde(default)]
    pub no_upload: bool,
    #[serde(skip)]
    pub timing: LaunchTiming,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchOutcome {
    pub session: Option<SessionId>,
    pub pre_sync: Option<ReconcileReport>,
    /// The game started without confirming the cloud state (offline, or the cloud was unreachable).
    pub offline: bool,
    pub playing_elsewhere: Vec<String>,
    pub game_started: bool,
    /// Prism's exit status when PackSync started it itself (`None` when the launch was forwarded).
    pub launcher_exit_code: Option<i32>,
    pub clean_signal: bool,
    pub end: Option<EndReport>,
    pub warnings: Vec<String>,
}

/// What a hook should do.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum HookOutcome {
    /// Let the launch continue. `messages` are for the user's log.
    Proceed {
        messages: Vec<String>,
        /// Upload this instance's pending snapshots in the background (post-exit).
        upload: Option<InstanceId>,
        /// Pre-launch: this hook call opened a hook-owned session (close it if the chained command fails).
        #[serde(default)]
        session_opened: bool,
        /// Whether the CLI should spawn its detached background helper (`hook lease` or `hook finish`).
        #[serde(default)]
        background: bool,
    },
    /// Refuse to start the game (non-zero exit from the pre-launch command).
    Block { message: String, exit_code: i32 },
    /// Ask the person first (pre-launch): another computer seems to be playing this instance. The
    /// session is open; if the answer is no, end it (`hook_post_exit`) and refuse the launch.
    Ask {
        question: String,
        messages: Vec<String>,
        #[serde(default)]
        offline: bool,
    },
    /// Pre-launch: this computer and the cloud both changed. Ask which version to play (the other one
    /// is kept in the history): `KeepLocal`, or `KeepCloud { head: cloud_head }`; then run the hook again.
    ChooseVersion { question: String, cloud_head: Option<packsync_core::ids::SnapshotId>, messages: Vec<String> },
}

/// "just now", "12 minutes ago", "3 hours ago", "2 days ago".
fn ago(secs: i64) -> String {
    let unit = |n: i64, what: &str| format!("{n} {what}{} ago", if n == 1 { "" } else { "s" });
    match secs.max(0) {
        0..60 => "just now".into(),
        s @ 60..3600 => unit(s / 60, "minute"),
        s @ 3600..86_400 => unit(s / 3600, "hour"),
        s => unit(s / 86_400, "day"),
    }
}

/// Errors that mean "the cloud is not reachable right now" rather than "something is wrong with the
/// local data": playing the local copy is allowed (policy permitting).
pub fn is_connectivity_error(e: &Error) -> bool {
    matches!(
        e.code(),
        ErrorCode::Offline
            | ErrorCode::StorageUnavailable
            | ErrorCode::RateLimited
            | ErrorCode::AuthRequired
            | ErrorCode::AuthRevoked
            | ErrorCode::AuthScope
            | ErrorCode::QuotaExceeded
            | ErrorCode::StoragePermission
    ) || matches!(e, Error::Config(m) if m.contains("no cloud storage"))
}

fn signals_dir(app: &App) -> std::path::PathBuf {
    app.paths.state_dir.join("signals")
}

fn signal_path(app: &App, s: SessionId) -> std::path::PathBuf {
    signals_dir(app).join(format!("{s}.clean"))
}

impl App {
    fn write_clean_signal(&self, s: SessionId) {
        let _ = std::fs::create_dir_all(signals_dir(self));
        let _ = std::fs::write(signal_path(self, s), b"clean");
    }

    fn take_clean_signal(&self, s: SessionId, wait: Duration, poll: Duration) -> bool {
        let p = signal_path(self, s);
        let end = Instant::now() + wait;
        loop {
            if p.exists() {
                let _ = std::fs::remove_file(&p);
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(poll.min(Duration::from_millis(200)));
        }
    }

    /// An open session started by the app, whether or not its game is still running: the app is
    /// responsible for closing it, the post-exit hook only reports the clean exit.
    fn open_app_session(&self, inst: &InstanceRow) -> Result<Option<SessionRow>> {
        Ok(self.engine().db().sessions_open(inst.id)?.into_iter().find(|s| s.owner == SessionOwner::App))
    }

    /// Sessions whose clean-exit signal arrived but whose owner never collected it (the app was closed
    /// or crashed while the game was running): close them as clean, once the signal is old enough that
    /// a live app would have taken it (or immediately when the owner exited or before a new launch).
    /// Also forgets old signal files.
    pub fn close_signalled_sessions(&self, ctx: &OpCtx) -> usize {
        self.close_signalled_sessions_inner(None, ctx)
    }

    fn close_signalled_sessions_inner(&self, launching: Option<InstanceId>, ctx: &OpCtx) -> usize {
        let Ok(rd) = std::fs::read_dir(signals_dir(self)) else { return 0 };
        let mut closed = 0;
        for e in rd.flatten() {
            let path = e.path();
            let age = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
            let Some(session) = path.file_stem().and_then(|n| n.to_str()).and_then(|n| SessionId::parse(n).ok()) else {
                continue;
            };
            if age > Duration::from_secs(24 * 3600) {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            let Ok(Some(row)) = self.engine().db().session_get(session) else {
                let _ = std::fs::remove_file(&path);
                continue;
            };
            if !matches!(row.state, SessionState::Starting | SessionState::Running) {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            if row.game_pid.is_some_and(|p| pid_alive(p, row.game_start_ms)) {
                continue;
            }
            let owner_alive = row.owner_pid.is_some_and(|p| pid_alive(p, row.owner_start_ms));
            if launching != Some(row.instance_id) && age < Duration::from_secs(60) && owner_alive {
                continue;
            }
            if self.engine().end_session(session, ExitInfo { exit_code: None, clean_signal: true }, false, ctx).is_ok()
            {
                closed += 1;
                let _ = std::fs::remove_file(&path);
            }
        }
        closed
    }

    /// Wait briefly when another short PackSync operation (such as a finishing background reconcile)
    /// holds the instance lock, so starting the game hands off seamlessly instead of failing with `Busy`.
    fn retry_while_busy<T>(&self, ctx: &OpCtx, mut op: impl FnMut() -> Result<T>) -> Result<T> {
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            match op() {
                Err(Error::Busy(_)) if Instant::now() < deadline => {
                    ctx.check()?;
                    std::thread::sleep(Duration::from_millis(200));
                }
                other => return other,
            }
        }
    }

    /// An open session started by the app that still looks active: the hooks must stay out of the way.
    fn app_owned_session(&self, inst: &InstanceRow) -> Result<Option<SessionRow>> {
        let patterns = self.engine().launcher(&inst.launcher).game_process_patterns(&inst.root);
        let mgr = packsync_core::session::SessionMgr { db: self.engine().db() };
        Ok(self.engine().db().sessions_open(inst.id)?.into_iter().find(|s| {
            // an app that was killed or crashed no longer owns its session: the hooks must take over
            let owner_alive = s.owner_pid.is_none_or(|p| pid_alive(p, s.owner_start_ms));
            s.owner == SessionOwner::App
                && owner_alive
                && (mgr.is_alive(s, &inst.root, &patterns)
                    || (s.state == SessionState::Starting && s.started_ms > now_ms() - 30 * 60_000))
        }))
    }

    /// Reconcile before the game starts, applying the offline policy. Returns the report (when the
    /// cloud answered) and whether the game will start without a confirmed cloud state.
    fn pre_launch_sync(
        &self,
        id: InstanceId,
        ctx: &OpCtx,
        warnings: &mut Vec<String>,
    ) -> Result<(Option<ReconcileReport>, bool)> {
        // the session start that follows needs the cloud's leases: read them at the same time
        let engine = self.engine().clone();
        std::thread::scope(|s| {
            s.spawn(|| engine.prefetch_leases(id, ctx));
            self.pre_launch_check(id, ctx, warnings)
        })
    }

    fn pre_launch_check(
        &self,
        id: InstanceId,
        ctx: &OpCtx,
        warnings: &mut Vec<String>,
    ) -> Result<(Option<ReconcileReport>, bool)> {
        let policy = self.settings().hook_offline_policy;
        // the fast path: one read says the cloud is where this computer left it
        let cloud_unchanged = self.engine().cloud_unchanged(id, ctx);
        if let Ok(true) = cloud_unchanged
            && let Some(head) = self.engine().instance(id)?.base_snapshot
        {
            return Ok((Some(ReconcileReport::UpToDate { head }), false));
        }
        let first = match cloud_unchanged {
            // that read already found the cloud unreachable: asking again only delays the game
            Err(e) if is_connectivity_error(&e) => Err(e),
            _ => {
                let opts = ReconcileOpts { apply_fast_forward: true, upload_local: false };
                self.engine().reconcile(id, opts, ctx)
            }
        };
        match first {
            Ok(ReconcileReport::Conflict(c)) => Err(Error::Conflict(format!(
                "this instance has diverged ({:?}): {} version(s) in the cloud and a different one on this computer. Choose which to continue before playing",
                c.kind,
                c.cloud.len()
            ))),
            Ok(ReconcileReport::Offline { reason, base }) => {
                if policy == OfflinePolicy::Block {
                    return Err(Error::Storage(packsync_core::storage::StorageError::Offline(reason)));
                }
                warnings.push(format!(
                    "The cloud could not be reached ({reason}). Playing the local copy; it is based on snapshot {}.",
                    base.map(|b| b.short()).unwrap_or_else(|| "(none)".into())
                ));
                Ok((None, true))
            }
            Ok(r) => Ok((Some(r), false)),
            Err(e) if is_connectivity_error(&e) => {
                if policy == OfflinePolicy::Block {
                    return Err(e);
                }
                warnings.push(format!("The cloud is not available ({e}). Playing the local copy."));
                Ok((None, true))
            }
            Err(e) => Err(e),
        }
    }

    /// Start the game for a synced instance: sync first, track the session, save and upload after.
    /// Blocks until the game has ended. Run it as a job from a UI.
    pub fn launch(self: &Arc<Self>, id: InstanceId, opts: LaunchOptions, ctx: &OpCtx) -> Result<LaunchOutcome> {
        let engine = self.engine();
        let inst = engine.instance(id)?;
        let launcher = engine.launcher(&inst.launcher);
        let launcher_ref: LauncherRef =
            inst.launcher_ref.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or(LauncherRef {
                launcher: inst.launcher.clone(),
                data_dir: None,
                instance_id: None,
                executable: None,
            });
        let mut out = LaunchOutcome {
            session: None,
            pre_sync: None,
            offline: false,
            playing_elsewhere: vec![],
            game_started: false,
            launcher_exit_code: None,
            clean_signal: false,
            end: None,
            warnings: vec![],
        };
        let req = |token: &str| LaunchRequest {
            launcher_ref: launcher_ref.clone(),
            root: inst.root.clone(),
            offline_name: opts.offline_player.clone(),
            profile: opts.profile.clone(),
            env: vec![("PACKSYNC_SESSION".into(), token.to_string())],
        };
        if !inst.sync_enabled {
            // Not synced: just start it. There is nothing to protect or save.
            let mut h = launcher.launch(&req("unsynced"))?;
            if let Some(c) = h.child.as_mut() {
                let _ = c.try_wait();
            }
            out.game_started = true;
            out.warnings
                .push("Sync is not enabled for this instance; it was started without PackSync tracking.".into());
            return Ok(out);
        }

        // Preempt any background reconcile for this instance and wait for it to release the instance lock
        // before running pre-launch recovery.
        for jid in self.jobs().cancel_matching("instance.reconcile", Some(id)) {
            let _ = self.jobs().wait(jid, Duration::from_secs(30));
        }
        // earlier sessions without a live game are over; close them (a crash becomes a quarantined save)
        self.close_signalled_sessions_inner(Some(id), ctx);
        engine.recover_before_launch(ctx)?;
        let inst = engine.instance(id)?; // recovery may have changed its state
        // 1. bring this computer up to date (or decide to play offline)
        if !opts.skip_sync {
            ctx.phase(Phase::Launch, "checking the cloud before starting");
            let (rep, offline) = self.retry_while_busy(ctx, || {
                let mut w = Vec::new();
                let res = self.pre_launch_sync(id, ctx, &mut w);
                if res.is_ok() {
                    out.warnings.extend(w);
                }
                res
            })?;
            out.pre_sync = rep;
            out.offline = offline;
        } else {
            out.offline = true;
            out.warnings.push("Cloud check skipped: playing the local copy.".into());
        }

        // 2. open the session (records the base snapshot; refuses when the instance is in use)
        let token = format!("app-{}-{}", id, now_ms());
        let begun = self.retry_while_busy(ctx, || {
            engine.begin_session(
                id,
                BeginSession { owner: SessionOwner::App, token: token.clone(), offline: out.offline },
                ctx,
            )
        })?;
        out.session = Some(begun.session);
        out.playing_elsewhere = begun.playing_elsewhere.clone();
        if !begun.playing_elsewhere.is_empty() {
            out.warnings.push(format!("{} appears to be playing this instance right now. If you both play, you will have to choose one version afterwards; nothing is lost.", begun.playing_elsewhere.join(", ")));
        }
        let pre_sync_tag = out.pre_sync.as_ref().map(|r| {
            match r {
                ReconcileReport::UpToDate { .. } => "up_to_date",
                ReconcileReport::CloudEmpty => "cloud_empty",
                ReconcileReport::LocalAhead { .. } => "local_ahead",
                ReconcileReport::CloudAhead { .. } => "cloud_ahead",
                ReconcileReport::FastForwarded { .. } => "fast_forwarded",
                ReconcileReport::Conflict(_) => "conflict",
                ReconcileReport::Offline { .. } => "offline",
            }
            .to_string()
        });
        engine.set_companion_session_context(id, begun.session, pre_sync_tag, out.warnings.clone());
        self.bus().emit(AppEvent::InstanceChanged { instance: id });

        // 3. lease heartbeats (advisory) and companion sidecar polling while the session lives
        // Separate threads: a checkpoint upload can take minutes and must never delay a lease heartbeat.
        // `finish` cancels an upload in flight so the end-of-session snapshot doesn't wait for it.
        let stop = Arc::new(AtomicBool::new(false));
        let companion_cancel = CancelToken::new();
        let hb = {
            let mut threads = vec![];
            if !out.offline {
                let (app, stop, session) = (self.clone(), stop.clone(), begun.session);
                let lease_every = Duration::from_secs((self.settings().lease_ttl_secs / 3).max(10) as u64);
                threads.push(std::thread::spawn(move || {
                    let ctx = OpCtx::detached();
                    let mut last_lease = Instant::now();
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(200));
                        if last_lease.elapsed() >= lease_every {
                            let _ = app.engine().lease_heartbeat(session, &ctx);
                            last_lease = Instant::now();
                        }
                    }
                }));
            }
            let (app, stop, cancel) = (self.clone(), stop.clone(), companion_cancel.clone());
            let companion_every = Duration::from_secs(2);
            threads.push(std::thread::spawn(move || {
                let ctx = OpCtx::new(Arc::new(NullSink), cancel);
                let mut last_companion = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(200));
                    if last_companion.elapsed() >= companion_every {
                        let _ = app.engine().companion_poll_session(
                            id,
                            packsync_core::companion::DEFAULT_CHECKPOINT_INTERVAL_MS,
                            &ctx,
                        );
                        last_companion = Instant::now();
                    }
                }
            }));
            Some(threads)
        };
        let finish = |stop: &Arc<AtomicBool>, hb: Option<Vec<std::thread::JoinHandle<()>>>| {
            stop.store(true, Ordering::Relaxed);
            companion_cancel.cancel();
            for h in hb.into_iter().flatten() {
                let _ = h.join();
            }
        };

        // 4. start the launcher
        ctx.phase(Phase::Launch, "starting the launcher");
        let mut handle = match launcher.launch(&req(&token)) {
            Ok(h) => h,
            Err(e) => {
                finish(&stop, hb);
                // nothing started: close the session without a result
                let _ =
                    engine.end_session(begun.session, ExitInfo { exit_code: Some(0), clean_signal: true }, false, ctx);
                return Err(e);
            }
        };

        // 5. wait for the game process, then for it to end
        let patterns = launcher.game_process_patterns(&inst.root);
        let t = &opts.timing;
        let started = Instant::now();
        let forwarded = handle.forwarded_to_running_launcher;
        let mut game: Option<(u32, i64)> = None;
        let mut launcher_status: Option<i32> = None;
        // When the launcher exits cleanly before any game appears, a forwarded launch is the likely
        // explanation: keep looking, but not for the full start timeout unless we know it was forwarded.
        let mut give_up_after = t.start_timeout;
        let mut cancelled = false;
        while game.is_none() {
            if ctx.is_cancelled() {
                cancelled = true;
                break;
            }
            let mut found: Vec<(i64, u32)> = find_writers(&inst.root, &patterns, &[])
                .into_iter()
                .filter_map(|w| process_start_ms(w.pid).map(|ms| (ms, w.pid)))
                .collect();
            found.sort();
            if let Some((ms, pid)) = found.first().copied() {
                game = Some((pid, ms));
                break;
            }
            if let Ok(Some(s_row)) = engine.db().session_get(begun.session)
                && let Some(st) = engine.verified_session_state(&inst, &s_row)
            {
                if st.phase.is_terminal() {
                    out.game_started = true;
                    break;
                }
                if pid_alive(st.jvm_pid, None) {
                    let ms = process_start_ms(st.jvm_pid).unwrap_or(st.started_ms);
                    game = Some((st.jvm_pid, ms));
                    break;
                }
            }
            if let Some(c) = handle.child.as_mut()
                && let Ok(Some(status)) = c.try_wait()
            {
                handle.child = None;
                let code = status.code().unwrap_or(1);
                if !forwarded {
                    launcher_status = Some(code);
                    if code != 0 {
                        break; // the launcher failed before the game appeared
                    }
                    give_up_after = give_up_after.min(t.exit_grace);
                }
            }
            if started.elapsed() > give_up_after {
                out.warnings.push("The game did not start within the time limit; PackSync stopped waiting.".into());
                break;
            }
            std::thread::sleep(t.poll);
        }
        if let Some((mut pid, mut ms)) = game {
            out.game_started = true;
            let _ = engine.session_running(begun.session, pid, ms);
            ctx.phase(Phase::Launch, "the game is running");
            let mut last_adopt_check = Instant::now();
            loop {
                // The companion poll may adopt a relaunched JVM (lwjgl3ify) as the game; follow it
                if last_adopt_check.elapsed() >= Duration::from_secs(1) {
                    last_adopt_check = Instant::now();
                    if let Ok(Some(s_row)) = engine.db().session_get(begun.session)
                        && let (Some(p), Some(m)) = (s_row.game_pid, s_row.game_start_ms)
                        && p != pid
                    {
                        (pid, ms) = (p, m);
                    }
                }
                if !pid_alive(pid, Some(ms)) {
                    break;
                }
                std::thread::sleep(t.poll);
            }
        }
        let hooks_installed = launcher.hook_state(&inst.root).map(|h| h.installed).unwrap_or(false);
        let take_if_present = || -> bool {
            let p = signal_path(self, begun.session);
            if p.exists() {
                let _ = std::fs::remove_file(&p);
                true
            } else {
                false
            }
        };
        if let Some(mut c) = handle.child.take() {
            let end = Instant::now() + t.exit_grace;
            loop {
                match c.try_wait() {
                    Ok(Some(st)) => {
                        if !forwarded {
                            launcher_status = Some(st.code().unwrap_or(1));
                        }
                        break;
                    }
                    Ok(None) => {
                        if hooks_installed && out.game_started && take_if_present() {
                            out.clean_signal = true;
                            break;
                        }
                        if Instant::now() >= end {
                            break;
                        }
                        std::thread::sleep(t.poll.min(Duration::from_millis(100)));
                    }
                    Err(_) => break,
                }
            }
        }
        out.launcher_exit_code = launcher_status;
        // The post-exit hook (when installed) reports a clean exit through a signal file.
        if !out.clean_signal && hooks_installed && out.game_started {
            let wait =
                if launcher_status.is_some() { t.signal_wait.min(Duration::from_secs(2)) } else { t.signal_wait };
            out.clean_signal = self.take_clean_signal(begun.session, wait, t.poll);
        }

        // 6. save, and upload in the same call (the caller decides whether that is a background job)
        finish(&stop, hb);
        ctx.phase(Phase::Snapshot, "saving the world state");
        let had_verified_companion = engine
            .db()
            .session_get(begun.session)
            .ok()
            .flatten()
            .and_then(|s_row| engine.verified_session_state(&inst, &s_row))
            .is_some();
        let exit = if !out.game_started {
            // The game never ran: nothing can have changed in a way that matters; do not blame it on a crash.
            ExitInfo { exit_code: Some(0), clean_signal: true }
        } else {
            ExitInfo { exit_code: launcher_status, clean_signal: out.clean_signal }
        };
        let rep = engine.end_session(begun.session, exit, !opts.no_upload && !out.offline, ctx)?;
        if forwarded
            && !out.clean_signal
            && !had_verified_companion
            && rep.outcome != packsync_core::manifest::SessionOutcome::Clean
        {
            out.warnings.push("Prism was already running, so it started the game itself. PackSync cannot read the game's exit status in this case; install the launcher hooks (or close Prism first) for exact crash detection.".into());
        }
        if let Some(e) = &rep.upload_error {
            out.warnings.push(format!("The snapshot is saved on this computer but not uploaded yet: {e}"));
        }
        out.end = Some(rep);
        self.bus().emit(AppEvent::InstanceChanged { instance: id });
        if cancelled {
            return Err(Error::Cancelled);
        }
        Ok(out)
    }

    // ------------------------------------------------------------------------------ hooks
    /// The launcher is about to start the game (Prism's pre-launch command).
    pub fn hook_pre_launch(&self, id: InstanceId, ctx: &OpCtx) -> HookOutcome {
        let mut messages = vec![];
        let engine = self.engine();
        let inst = match engine.instance(id) {
            Ok(i) if i.sync_enabled => i,
            Ok(_) => {
                return HookOutcome::Proceed {
                    messages: vec!["sync is not enabled for this instance".into()],
                    upload: None,
                    session_opened: false,
                    background: false,
                };
            }
            Err(_) => {
                return HookOutcome::Proceed {
                    messages: vec!["this instance is not registered with PackSync on this computer".into()],
                    upload: None,
                    session_opened: false,
                    background: false,
                };
            }
        };
        match self.app_owned_session(&inst) {
            Ok(Some(_)) => {
                return HookOutcome::Proceed {
                    messages: vec!["PackSync started this game; nothing to do in the hook".into()],
                    upload: None,
                    session_opened: false,
                    background: false,
                };
            }
            Ok(None) => {}
            Err(e) => messages.push(format!("could not check for a running PackSync session: {e}")),
        }
        let block = self.settings().hook_block_on_problem;
        let blocked = |e: &Error, messages: Vec<String>| -> HookOutcome {
            // Never allow the game to start while an active restore, upload, or writer holds the instance:
            // booting Minecraft mid-restore could observe a half-applied modpack regardless of offline policy.
            let must_block = block || matches!(e, Error::Busy(_) | Error::GameRunning(_));
            if must_block {
                HookOutcome::Block {
                    message: format!("{e}{}", e.advice().map(|a| format!(" — {a}")).unwrap_or_default()),
                    exit_code: e.exit_code(),
                }
            } else {
                let mut m = messages;
                m.push(format!("PackSync did not sync this launch: {e}"));
                HookOutcome::Proceed { messages: m, upload: None, session_opened: false, background: false }
            }
        };
        let _launch_req = engine.mark_launch_requested(id);
        // finish whatever a previous run left half done (a stale session becomes a crash save here)
        self.close_signalled_sessions_inner(Some(id), ctx);
        if let Err(e) = engine.recover_before_launch(ctx) {
            messages.push(format!("recovery check failed: {e}"));
        }
        let mut warnings = vec![];
        let sync_res = self.retry_while_busy(ctx, || {
            warnings.clear();
            self.pre_launch_sync(id, ctx, &mut warnings)
        });
        let (offline, _rep) = match sync_res {
            Ok((r, off)) => (off, r),
            Err(Error::Conflict(_)) => {
                if let Some(q) = self.version_question(id, ctx) {
                    return q;
                }
                return blocked(
                    &Error::Conflict("this instance has diverged; choose a version in PackSync".into()),
                    messages,
                );
            }
            Err(e) => return blocked(&e, messages),
        };
        messages.extend(warnings);
        let token = format!("hook-{}-{}", id, now_ms());
        match self.retry_while_busy(ctx, || {
            engine.begin_session(id, BeginSession { owner: SessionOwner::Hook, token: token.clone(), offline }, ctx)
        }) {
            Ok(b) => {
                if !b.playing_elsewhere.is_empty() {
                    return HookOutcome::Ask {
                        question: format!(
                            "{} is playing {} right now. If you play here too, you will have to choose one of the two versions afterwards (nothing is lost). Play anyway?",
                            b.playing_elsewhere.join(" and "),
                            inst.name
                        ),
                        messages,
                        offline,
                    };
                }
                HookOutcome::Proceed { messages, upload: None, session_opened: true, background: !offline }
            }
            Err(e) => blocked(&e, messages),
        }
    }

    /// The "which version?" question for a diverged instance, worded like a game launcher's cloud save
    /// prompt. `None` when the conflict cannot be described (then the launch is refused with advice).
    fn version_question(&self, id: InstanceId, ctx: &OpCtx) -> Option<HookOutcome> {
        let opts = ReconcileOpts { apply_fast_forward: false, upload_local: false };
        let Ok(ReconcileReport::Conflict(c)) = self.engine().reconcile(id, opts, ctx) else { return None };
        // relative times: no time zone to get wrong, and what a person compares at a glance
        let when = |s: &packsync_core::engine::SnapshotSummary| {
            s.created.as_deref().and_then(packsync_core::manifest::parse_rfc3339).map_or_else(
                || "at an unknown time".to_string(),
                |t| ago((time::OffsetDateTime::now_utc() - t).whole_seconds()),
            )
        };
        let local = match (&c.local, c.local_dirty) {
            (Some(l), true) => format!("This PC: last saved {}, with changes made since", when(l)),
            (Some(l), false) => format!("This PC: saved {}", when(l)),
            (None, _) => "This PC: files that were never synced".to_string(),
        };
        let cloud: Vec<String> = c
            .cloud
            .iter()
            .map(|s| format!("Cloud: from {}, saved {}", s.device.as_deref().unwrap_or("another computer"), when(s)))
            .collect();
        let name = self.engine().instance(id).map(|i| i.name).unwrap_or_default();
        Some(HookOutcome::ChooseVersion {
            question: format!(
                "{name} was played on this PC and on another computer since they last synced.\n\n{local}\n{}\n\nWhich version do you want to play? The other one is kept in the history and can be restored.",
                cloud.join("\n")
            ),
            cloud_head: (c.cloud.len() == 1).then(|| c.cloud[0].id),
            messages: vec![],
        })
    }

    /// The game ended normally (Prism's post-exit command, which Prism only runs after exit code 0).
    pub fn hook_post_exit(&self, id: InstanceId, ctx: &OpCtx) -> HookOutcome {
        let engine = self.engine();
        let Ok(inst) = engine.instance(id) else {
            return HookOutcome::Proceed {
                messages: vec!["this instance is not registered with PackSync".into()],
                upload: None,
                session_opened: false,
                background: false,
            };
        };
        let mut messages = vec![];
        if let Ok(Some(s)) = self.open_app_session(&inst) {
            self.write_clean_signal(s.id);
            return HookOutcome::Proceed {
                messages: vec!["PackSync started this game and will save it".into()],
                upload: None,
                session_opened: false,
                background: false,
            };
        }
        let sessions: Vec<SessionRow> = engine
            .db()
            .sessions_open(id)
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.owner == SessionOwner::Hook)
            .collect();
        if sessions.is_empty() {
            messages.push("no PackSync session was open for this launch".into());
        }
        let mut upload = None;
        let mut had_online_session = false;
        for s in sessions {
            let sid = s.id;
            match self.retry_while_busy(ctx, || {
                engine.end_session(sid, ExitInfo { exit_code: None, clean_signal: true }, false, ctx)
            }) {
                Ok(rep) => {
                    if !s.offline {
                        had_online_session = true;
                    }
                    messages.push(match rep.snapshot {
                        Some(sn) => format!("saved snapshot {} ({:?})", sn.short(), rep.outcome),
                        None => "nothing changed".into(),
                    });
                    if rep.snapshot.is_some() && !s.offline {
                        upload = Some(id);
                    }
                }
                Err(e) => messages.push(format!("could not save this session yet: {e}")),
            }
        }
        self.bus().emit(AppEvent::InstanceChanged { instance: id });
        ctx.note(Phase::Launch, Level::Info, "post-exit hook finished");
        HookOutcome::Proceed {
            messages,
            upload,
            session_opened: false,
            background: upload.is_some() || had_online_session,
        }
    }
}
