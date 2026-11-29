//! Snapshot, upload, discovery, reconcile and verification.

use std::collections::{HashMap, HashSet};

use super::*;
use crate::db::{InstanceState, Origin, SnapshotRow, SnapshotState};
use crate::graph::{self, Decision, Graph};
use crate::manifest::SnapshotKind;
use crate::progress::{Level, Phase};
use crate::remote::{HeadPointer, LeaseRecord};
use crate::restore::{self, RestoreEnv};
use crate::scan::{ScanMode, hash_phase, walk};
use crate::snapshot::{self, SnapshotOutcome, SnapshotRequest};
use crate::stage::CountingSink;
use crate::storage::StorageError;
use crate::upload::Uploader;

/// Database key prefix: the HEAD pointer (snapshot and storage version) this computer last saw or wrote.
const KNOWN_HEAD: &str = "known_head:";
/// Database key prefix: when this computer last built its view of the cloud from the listing.
const LAST_DISCOVERY: &str = "last_discovery_ms:";
/// HEAD alone is trusted for at most this long without a full look at the cloud: a computer that lost
/// the race to move HEAD and crashed before recording itself as a fork is found within this time.
const HEAD_TRUST_MS: i64 = 30 * 60 * 1000;

const CLEANUP_SEEN: &str = "cleanup_seen";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct KnownHead {
    snapshot: SnapshotId,
    version: String,
}

#[derive(Debug, Clone, Default)]
pub struct CloudView {
    pub heads: Vec<SnapshotId>,
    pub crash_saves: Vec<SnapshotId>,
    pub leases: Vec<LeaseRecord>,
}

fn is_offline(e: &Error) -> bool {
    matches!(
        e,
        Error::Storage(StorageError::Offline(_) | StorageError::RateLimited { .. } | StorageError::Transient(_))
    )
}

impl Engine {
    /// Look at the cloud the way another device would: list commits (+ hints), learn their
    /// ancestry, and compute the heads. Unknown ancestry is resolved from *verified* manifests;
    /// damaged commits are set aside, never trusted.
    pub(crate) fn discover(&self, inst: InstanceId, ctx: &OpCtx) -> Result<CloudView> {
        let remote = self.remote()?;
        ctx.phase(Phase::Discovery, "looking at the cloud");
        // the three listings are independent: one round trip instead of three (and their records in parallel)
        ctx.mark("discover: list snapshots, head records and leases");
        let (listing, head_records, leases) = std::thread::scope(|s| {
            let heads = s.spawn(|| remote.list_heads(inst, ctx).unwrap_or_default());
            let leases = s.spawn(|| remote.list_leases(inst, ctx).unwrap_or_default());
            let listing = remote.list_commits(inst, ctx);
            let join = |h: std::thread::ScopedJoinHandle<'_, Vec<_>>| h.join().unwrap_or_default();
            (listing, join(heads), leases.join().unwrap_or_default())
        });
        let listing = listing?;
        self.db.meta_set(&format!("{LAST_DISCOVERY}{inst}"), &crate::db::now_ms().to_string())?;
        ctx.mark("discover: compare");
        let mut recent: HashMap<SnapshotId, crate::remote::RecentCommit> = HashMap::new();
        for h in &head_records {
            for r in &h.recent {
                recent.entry(r.id).or_insert_with(|| r.clone());
            }
        }
        let listed: HashSet<SnapshotId> = listing.iter().map(|c| c.id).collect();
        let base = self.db.instance_get(inst)?.and_then(|r| r.base_snapshot);
        for c in &listing {
            match self.db.snapshot_get(inst, c.id)? {
                Some(row) => {
                    if matches!(
                        row.state,
                        SnapshotState::LocalComplete | SnapshotState::Uploading | SnapshotState::Published
                    ) {
                        // The fresh listing shows a snapshot we produced: it is published and discoverable
                        // (this also repairs "crashed after the manifest upload, before the DB update").
                        self.db.snapshot_set_state(inst, c.id, SnapshotState::Visible)?;
                        let _ = std::fs::remove_dir_all(snapshot::snapshot_staging_dir(&self.cfg.state_dir, c.id));
                        self.db.staged_remove_snapshot(c.id)?;
                    }
                }
                None => {
                    let row = if let Some(r) = recent.get(&c.id) {
                        SnapshotRow {
                            id: c.id,
                            instance_id: inst,
                            kind: r.kind,
                            parents: r.parents.clone(),
                            parents_known: true,
                            device_id: Some(r.device_id),
                            device_name: Some(r.device.clone()),
                            created: Some(r.created.clone()),
                            origin: Origin::Remote,
                            state: SnapshotState::Remote,
                            files: r.files,
                            bytes: r.bytes,
                            note: r.note.clone(),
                            session_outcome: r.outcome,
                            published_ms: None,
                            visible_ms: None,
                            has_manifest: false,
                        }
                    } else if let Some(h) = &c.hint {
                        SnapshotRow {
                            id: c.id,
                            instance_id: inst,
                            kind: h.kind,
                            parents: h.parents.clone(),
                            parents_known: true,
                            device_id: h.device,
                            device_name: None,
                            created: h.created.clone(),
                            origin: Origin::Remote,
                            state: SnapshotState::Remote,
                            files: 0,
                            bytes: 0,
                            note: None,
                            session_outcome: None,
                            published_ms: None,
                            visible_ms: None,
                            has_manifest: false,
                        }
                    } else {
                        SnapshotRow {
                            id: c.id,
                            instance_id: inst,
                            kind: SnapshotKind::Normal,
                            parents: vec![],
                            parents_known: false,
                            device_id: None,
                            device_name: None,
                            created: None,
                            origin: Origin::Remote,
                            state: SnapshotState::Remote,
                            files: 0,
                            bytes: 0,
                            note: None,
                            session_outcome: None,
                            published_ms: None,
                            visible_ms: None,
                            has_manifest: false,
                        }
                    };
                    self.db.snapshot_upsert(&row)?;
                }
            }
        }
        // Forget cached commits that vanished from the cloud (pruned); keep our own and the base.
        for r in self.db.snapshots(inst)? {
            if r.origin == Origin::Remote && !listed.contains(&r.id) && Some(r.id) != base {
                self.db.snapshot_remove(inst, r.id)?;
            }
        }
        // Resolve unknown ancestry from verified manifests.
        for r in self.db.snapshots(inst)?.into_iter().filter(|r| r.state.is_in_cloud() && !r.parents_known) {
            match self.manifest(inst, r.id, ctx) {
                Ok(_) => {}
                Err(e @ Error::Unsupported(_)) => return Err(e),
                Err(Error::Corrupt(m)) | Err(Error::Invalid { detail: m, .. }) => {
                    self.db.event(
                        Some(inst),
                        "warn",
                        "damaged_snapshot",
                        &format!("ignoring damaged snapshot {}: {m}", r.id.short()),
                    );
                    self.db.snapshot_remove(inst, r.id)?;
                }
                Err(Error::Storage(StorageError::NotFound(_))) => self.db.snapshot_remove(inst, r.id)?,
                Err(e) => return Err(e),
            }
        }
        let graph = Graph::load(&self.db, inst)?;
        Ok(CloudView { heads: graph.cloud_heads(), crash_saves: graph.cloud_crash_saves(), leases })
    }

    /// Is `anc` an ancestor of `desc` according to **verified manifests** (hints are not enough to
    /// overwrite local files)?
    pub(crate) fn verified_ancestor(
        &self,
        inst: InstanceId,
        anc: SnapshotId,
        desc: SnapshotId,
        ctx: &OpCtx,
    ) -> Result<bool> {
        if anc == desc {
            return Ok(true);
        }
        let mut seen = HashSet::new();
        let mut stack = vec![desc];
        let mut steps = 0;
        while let Some(n) = stack.pop() {
            if !seen.insert(n) {
                continue;
            }
            steps += 1;
            if steps > 20_000 {
                return Ok(false);
            }
            let m = match self.manifest(inst, n, ctx) {
                Ok(m) => m,
                Err(Error::Storage(StorageError::NotFound(_))) | Err(Error::Corrupt(_)) => continue, // pruned history: cannot prove
                Err(e) => return Err(e),
            };
            for p in &m.parents {
                if *p == anc {
                    return Ok(true);
                }
                stack.push(*p);
            }
        }
        Ok(false)
    }

    /// Exact set of local changes relative to the base snapshot (hashes only what the scan policy
    /// cannot vouch for).
    /// [`Engine::pending_changes`] without changes the launcher makes on its own (see
    /// [`crate::launcher::Launcher::self_maintained_change`]): what decides whether this computer has
    /// edits of its own when the cloud moved on. Only a few small, whole-blob files are compared; when
    /// anything cannot be checked, the changes count as they are.
    fn own_changes(&self, inst: &InstanceRow, ctx: &OpCtx) -> Result<PendingChanges> {
        let mut pending = self.pending_changes(inst.id, ctx)?;
        // files a recent answer ("sync this mod's folder") newly includes are not edits: they were there
        // all along, and the next save adds them on top of whatever version this computer catches up to
        if inst.rule_decisions.is_some()
            && !pending.added.is_empty()
            && let Some(old) = self.snapshot_rules(inst, ctx)?
        {
            pending.added.retain(|p| old.decide(p).include);
            pending.dirty = !(pending.added.is_empty() && pending.removed.is_empty() && pending.modified.is_empty());
        }
        if !pending.dirty
            || !pending.added.is_empty()
            || !pending.removed.is_empty()
            || !pending.issues.is_empty()
            || pending.modified.is_empty()
            || pending.modified.len() > 4
        {
            return Ok(pending);
        }
        let Some(base) = inst.base_snapshot else { return Ok(pending) };
        let launcher = self.launcher(&inst.launcher);
        let check = || -> Result<bool> {
            let manifest = self.manifest_shared(inst.id, base, ctx)?;
            let remote = self.remote()?;
            for path in &pending.modified {
                let Some(e) = manifest.entries.iter().find(|e| e.p == *path && e.is_file()) else { return Ok(false) };
                let (Some(h), None, None) = (e.h, e.r, &e.mx) else { return Ok(false) };
                if e.s > 1024 * 1024 {
                    return Ok(false);
                }
                let local = std::fs::read(crate::paths::join_safe(&inst.root, path)?)
                    .map_err(|err| Error::io(format!("reading {path}"), err))?;
                let base_bytes = remote.read_blob(h, ctx)?;
                if !launcher.self_maintained_change(path, &base_bytes, &local) {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        match check() {
            Ok(true) => {
                tracing::info!(target: "packsync_core", files = ?pending.modified, "only launcher bookkeeping changed locally");
                Ok(PendingChanges { dirty: false, modified: vec![], ..pending })
            }
            Ok(false) => Ok(pending),
            Err(e) if e.is_cancelled() => Err(e),
            Err(e) => {
                tracing::info!(target: "packsync_core", "could not compare launcher-maintained files: {e}");
                Ok(pending)
            }
        }
    }

    pub fn pending_changes(&self, id: InstanceId, ctx: &OpCtx) -> Result<PendingChanges> {
        let inst = self.instance(id)?;
        self.check_marker(&inst)?;
        let (rules, _) = self.rules_for(&inst, ctx)?;
        let base = inst.base_snapshot.map(|b| self.manifest_shared(id, b, ctx)).transpose()?;
        let index = if inst.needs_full_scan { HashMap::new() } else { self.db.index_load(id)? };
        let mut opts = self.cfg.snapshot.scan.now();
        if inst.needs_full_scan {
            opts.mode = ScanMode::Full;
        }
        let w = walk(&inst.root, &rules, &index, &opts, ctx)?;
        snapshot::symlink_guard(&w.issues, base.as_deref())?;
        if !w.unreadable_dirs.is_empty() {
            return Err(Error::InstanceUnavailable(format!(
                "{} could not be read; its content is unknown, so no changes can be computed",
                w.unreadable_dirs[0]
            )));
        }
        let to_hash: Vec<&crate::scan::Candidate> = w.files.iter().filter(|c| c.reuse.is_none()).collect();
        let sink = CountingSink::new(self.db.clone());
        let hp = hash_phase(
            &inst.root,
            &to_hash,
            &sink,
            &self.cfg.snapshot.chunking,
            &self.policies_for(&inst),
            opts.threads,
            ctx,
        )?;
        let hashed: HashMap<&str, &crate::scan::HashedFile> = hp.hashed.iter().map(|h| (h.path.as_str(), h)).collect();
        let (mut added, mut modified, mut removed) = (vec![], vec![], vec![]);
        let base_files: HashMap<&str, &crate::manifest::Entry> =
            base.iter().flat_map(|b| b.entries.iter()).filter(|e| e.is_file()).map(|e| (e.p.as_str(), e)).collect();
        let mut present: HashSet<&str> = HashSet::new();
        for c in &w.files {
            if hp.vanished.contains(&c.path) {
                continue;
            }
            present.insert(c.path.as_str());
            let (hash, size, mixed) = match (&c.reuse, hashed.get(c.path.as_str())) {
                (Some(r), _) => (r.hash, r.content_size, r.mixed.clone()),
                (None, Some(h)) => (h.content.hash, h.content.size, h.mixed.clone()),
                _ => continue,
            };
            match base_files.get(c.path.as_str()) {
                None => added.push(c.path.clone()),
                Some(be) if be.h != Some(hash) || be.s != size || be.mx != mixed => modified.push(c.path.clone()),
                Some(_) => {}
            }
        }
        for p in base_files.keys() {
            if !present.contains(p) {
                removed.push((*p).to_string());
            }
        }
        // empty directories
        let base_dirs: HashSet<&str> =
            base.iter().flat_map(|b| b.entries.iter()).filter(|e| !e.is_file()).map(|e| e.p.as_str()).collect();
        let now_dirs: HashSet<&str> = w.empty_dirs.iter().map(|s| s.as_str()).collect();
        added.extend(now_dirs.difference(&base_dirs).map(|d| format!("{d}/")));
        removed.extend(
            base_dirs
                .difference(&now_dirs)
                .filter(|d| !present.iter().any(|p| p.starts_with(&format!("{d}/"))))
                .map(|d| format!("{d}/")),
        );
        added.sort();
        removed.sort();
        modified.sort();
        let dirty = !(added.is_empty() && removed.is_empty() && modified.is_empty());
        Ok(PendingChanges { dirty, added, removed, modified, issues: w.issues, exact: true })
    }

    /// The instance folder is still the one registered (its marker matches); one check for every operation.
    pub(crate) fn check_marker(&self, inst: &InstanceRow) -> Result<()> {
        if !inst.sync_enabled {
            return Ok(());
        }
        match std::fs::read_to_string(super::instances::marker_path(&inst.root)) {
            Ok(m) if m.trim() == inst.marker => Ok(()),
            Ok(_) => {
                Err(Error::InstanceUnavailable(format!("{} belongs to a different instance now", inst.root.display())))
            }
            Err(_) => Err(Error::InstanceUnavailable(format!(
                "{} is missing or on an unmounted drive (PackSync's marker file is not there); nothing was changed in the cloud",
                inst.root.display()
            ))),
        }
    }

    /// Create a local snapshot of the instance. The instance must be idle.
    pub fn snapshot(&self, id: InstanceId, opts: SnapshotOpts, ctx: &OpCtx) -> Result<SnapshotReport> {
        let inst = self.instance(id)?;
        self.require_state(&inst, &[InstanceState::Ok, InstanceState::Conflict, InstanceState::CrashPending])?;
        let _lock = self.lock(id, "snapshot")?;
        if !opts.allow_running {
            ctx.mark("snapshot: check that no game is running");
            self.ensure_idle(&inst)?;
        }
        self.snapshot_locked(&inst, opts, ctx)
    }

    pub(crate) fn snapshot_locked(
        &self,
        inst: &InstanceRow,
        opts: SnapshotOpts,
        ctx: &OpCtx,
    ) -> Result<SnapshotReport> {
        let ctx = &ctx.clone().with_instance(inst.id);
        ctx.mark("snapshot: read the rules and the base manifest");
        let (rules, rules_text) = self.rules_for(inst, ctx)?;
        let base = inst.base_snapshot.map(|b| self.manifest_shared(inst.id, b, ctx).map(|m| (m, b))).transpose()?;
        let launcher = self.launcher(&inst.launcher);
        let desc = launcher.describe(&inst.root).ok();
        let game_dir = if inst.game_root.is_empty() { inst.root.clone() } else { inst.root.join(&inst.game_root) };
        let pack = desc
            .as_ref()
            .map(|d| d.identity.clone())
            .unwrap_or_else(|| base.as_ref().map(|b| b.0.pack.clone()).unwrap_or_default());
        let worlds = desc.as_ref().map(|d| d.worlds.clone()).unwrap_or_else(|| crate::worlds::list_worlds(&game_dir));
        let policies = self.policies_for(inst);
        let req = SnapshotRequest {
            instance: inst,
            rules: &rules,
            rules_text: &rules_text,
            policies: &policies,
            base: base.as_ref().map(|(m, id)| (&**m, *id)),
            parents: inst.base_snapshot.into_iter().collect(),
            kind: opts.kind,
            session: opts.session.clone(),
            note: opts.note.clone(),
            pack,
            worlds,
            device: self.device(),
            launcher: inst.launcher.clone(),
            force: opts.force,
            confirm_mass_delete: opts.confirm_mass_delete,
            fork_of: None,
            new_instance_id: None,
        };
        let outcome = snapshot::create(&self.db, &self.cfg.state_dir, &req, &self.cfg.snapshot, ctx)?;
        let walk = match &outcome {
            SnapshotOutcome::Unchanged { walk, .. } | SnapshotOutcome::Created { walk, .. } => walk,
        };
        self.record_unknown(inst, &walk.excluded.unmatched_groups)?;
        if matches!(outcome, SnapshotOutcome::Created { .. })
            && (inst.pending_rules.is_some() || inst.rule_decisions.is_some())
        {
            // the snapshot now carries the rules, decisions included; answers given meanwhile stay
            self.db.instance_update(inst.id, |r| {
                r.pending_rules = None;
                if r.rule_decisions == inst.rule_decisions {
                    r.rule_decisions = None;
                }
            })?;
        }
        Ok(match outcome {
            SnapshotOutcome::Unchanged { base, stats, walk } => {
                SnapshotReport { result: SnapshotResult::Unchanged { base }, stats, issues: walk.issues }
            }
            SnapshotOutcome::Created { id, stats, walk, .. } => {
                SnapshotReport { result: SnapshotResult::Created { id }, stats, issues: walk.issues }
            }
        })
    }

    /// Upload every local snapshot that the cloud does not have yet, parents first. Safe to call
    /// repeatedly; resumes after crashes and honours persisted retry backoff unless `force`.
    pub fn upload_pending(&self, id: InstanceId, force: bool, ctx: &OpCtx) -> Result<UploadSummary> {
        // One saved version, a child of the HEAD this computer last saw: the HEAD pointer fast path.
        // (`publish_fast` defers to the full path whenever any staged pack has a recorded failure backoff,
        // and explicit `force` uploads take the full completeness-checking path.)
        if !force && self.head_pointer_remote().is_some() {
            let order = Graph::load(&self.db, id)?.unpublished_in_order();
            if let [sid] = order[..]
                && let Some((ReconcileReport::LocalAhead { uploaded: true, .. }, report)) =
                    self.try_fast_sync(id, &SnapshotResult::Created { id: sid }, ctx)?
            {
                let bytes = report.as_ref().map(|r| r.bytes_uploaded).unwrap_or(0);
                self.refresh_companion_status(id);
                return Ok(UploadSummary {
                    snapshots: report.into_iter().collect(),
                    bytes_uploaded: bytes,
                    deferred_until_ms: None,
                    remaining: 0,
                });
            }
        }
        let summary = self.upload_pending_full(id, force, ctx)?;
        if summary.remaining == 0
            && summary.deferred_until_ms.is_none()
            && let Err(e) = self.sync_head_pointer(id, ctx)
        {
            tracing::info!(target: "packsync_core", "HEAD pointer not updated: {e}");
            let _ = self.set_known_head(id, None);
        }
        self.refresh_companion_status(id);
        Ok(summary)
    }

    fn upload_pending_full(&self, id: InstanceId, force: bool, ctx: &OpCtx) -> Result<UploadSummary> {
        let inst = self.instance(id)?;
        self.guard_provider(&inst)?;
        let remote = self.remote()?;
        let _ul = crate::lock::InstanceLock::try_acquire_kind(&self.locks_dir(), id, "upload", "upload").map_err(
            |e| match e {
                Error::Busy(_) => Error::Busy("an upload of this instance is already running".into()),
                other => other,
            },
        )?;
        let ctx = &ctx.clone().with_instance(id);
        let graph = Graph::load(&self.db, id)?;
        let order = graph.unpublished_in_order();
        let up = Uploader {
            remote: &remote,
            db: &self.db,
            state_dir: &self.cfg.state_dir,
            device: self.device(),
            concurrency: self.upload_concurrency(),
        };
        let mut summary = UploadSummary::default();
        let mut repaired = false;
        for (i, sid) in order.iter().enumerate() {
            let rep = match up.publish(id, *sid, force, ctx) {
                // Data this version builds on is no longer in the cloud: upload it again from this computer's
                // files (once), then try again. Nothing is published with a hole.
                Err(Error::CloudDataMissing(why)) if !repaired => {
                    repaired = true;
                    ctx.note(Phase::Upload, Level::Warn, format!("{why}; uploading the missing data again"));
                    let r = self.repair_with(&remote, id, None, ctx)?;
                    if !r.complete() {
                        return Err(Error::CloudDataMissing(format!(
                            "{why}. This computer no longer has the data of {} of those file(s) (first: {}), so it cannot \
                             put it back; the version stays on this computer only",
                            r.unrepairable.len(),
                            r.unrepairable[0]
                        )));
                    }
                    up.publish(id, *sid, force, ctx)?
                }
                other => other?,
            };
            summary.bytes_uploaded += rep.bytes_uploaded;
            if let Some(t) = rep.deferred_until_ms {
                summary.deferred_until_ms = Some(t);
                summary.remaining = (order.len() - i) as u32;
                summary.snapshots.push(rep);
                return Ok(summary);
            }
            summary.snapshots.push(rep);
        }
        up.confirm_visibility(id, ctx)?;
        let _ = self.clear_session_checkpoint_indexes(id);
        Ok(summary)
    }

    pub fn reconcile(&self, id: InstanceId, opts: ReconcileOpts, ctx: &OpCtx) -> Result<ReconcileReport> {
        self.reconcile_inner(id, opts, false, ctx)
    }

    /// `just_saved`: a snapshot of the instance was taken (or found unchanged) moments ago by this same
    /// operation, so the local copy is known to be clean and is not scanned (and re-hashed) again. A
    /// fast-forward still proves it under the instance lock before it touches anything.
    fn reconcile_inner(
        &self,
        id: InstanceId,
        opts: ReconcileOpts,
        just_saved: bool,
        ctx: &OpCtx,
    ) -> Result<ReconcileReport> {
        let rep = self.reconcile_full(id, opts, just_saved, ctx)?;
        if matches!(
            rep,
            ReconcileReport::UpToDate { .. }
                | ReconcileReport::FastForwarded { .. }
                | ReconcileReport::LocalAhead { uploaded: true, .. }
        ) && let Err(e) = self.sync_head_pointer(id, ctx)
        {
            tracing::info!(target: "packsync_core", "HEAD pointer not updated: {e}");
            let _ = self.set_known_head(id, None);
        }
        self.refresh_companion_status(id);
        Ok(rep)
    }

    fn reconcile_full(
        &self,
        id: InstanceId,
        opts: ReconcileOpts,
        just_saved: bool,
        ctx: &OpCtx,
    ) -> Result<ReconcileReport> {
        let inst = self.instance(id)?;
        self.guard_provider(&inst)?;
        self.require_state(&inst, &[InstanceState::Ok, InstanceState::Conflict])?;
        self.check_marker(&inst)?;
        let ctx = &ctx.clone().with_instance(id);
        ctx.phase(Phase::Reconcile, format!("reconciling {}", inst.name));
        let _view = match self.discover(id, ctx) {
            Ok(v) => v,
            Err(e) if is_offline(&e) => {
                return Ok(ReconcileReport::Offline { base: inst.base_snapshot, reason: e.to_string() });
            }
            Err(e) => return Err(e),
        };
        let pending = if just_saved {
            PendingChanges {
                dirty: false,
                added: vec![],
                removed: vec![],
                modified: vec![],
                issues: vec![],
                exact: true,
            }
        } else {
            ctx.mark("reconcile: look for local changes");
            self.own_changes(&inst, ctx)?
        };
        ctx.mark("reconcile: decide");
        let mut guard = 0;
        let decision = loop {
            let graph = Graph::load(&self.db, id)?;
            match graph::decide(&graph, inst.base_snapshot, pending.dirty) {
                Decision::NeedMoreHistory { of } => {
                    guard += 1;
                    if guard > 5_000 {
                        return Err(Error::Corrupt("snapshot history is too deep or inconsistent to reconcile".into()));
                    }
                    self.manifest(id, of, ctx)?; // verified read fills in the parents
                    // a node whose manifest we just read now has known parents; if not, drop it
                    if let Some(r) = self.db.snapshot_get(id, of)?
                        && !r.parents_known
                    {
                        self.db.snapshot_remove(id, of)?;
                    }
                }
                d => break d,
            }
        };
        match decision {
            Decision::UpToDate { head } => {
                if inst.state == InstanceState::Conflict {
                    self.db.instance_update(id, |r| {
                        r.state = InstanceState::Ok;
                        r.state_detail = None;
                    })?;
                }
                Ok(ReconcileReport::UpToDate { head })
            }
            Decision::CloudEmpty => Ok(ReconcileReport::CloudEmpty),
            Decision::LocalAhead => {
                let graph = Graph::load(&self.db, id)?;
                let snaps = graph.unpublished_in_order();
                if !opts.upload_local || snaps.is_empty() {
                    return Ok(ReconcileReport::LocalAhead { snapshots: snaps, uploaded: false, upload_error: None });
                }
                match self.upload_pending(id, false, ctx) {
                    Ok(s) if s.deferred_until_ms.is_none() => {
                        Ok(ReconcileReport::LocalAhead { snapshots: snaps, uploaded: true, upload_error: None })
                    }
                    Ok(_) => Ok(ReconcileReport::LocalAhead {
                        snapshots: snaps,
                        uploaded: false,
                        upload_error: Some("upload postponed after earlier failures".into()),
                    }),
                    Err(e) if is_offline(&e) => Ok(ReconcileReport::LocalAhead {
                        snapshots: snaps,
                        uploaded: false,
                        upload_error: Some(e.to_string()),
                    }),
                    Err(e) => Err(e),
                }
            }
            Decision::FastForward { to } => {
                let base = inst.base_snapshot;
                let proven = match base {
                    Some(b) => self.verified_ancestor(id, b, to, ctx)?,
                    None => false,
                };
                if !proven {
                    return self.report_conflict(
                        &inst,
                        crate::graph::ConflictKind::Diverged,
                        base,
                        pending.dirty,
                        vec![to],
                        ctx,
                    );
                }
                if !opts.apply_fast_forward {
                    return Ok(ReconcileReport::CloudAhead { head: to });
                }
                self.apply_fast_forward(&inst, to, ctx)
            }
            Decision::Conflict { kind, local, local_dirty, cloud_heads } => {
                self.report_conflict(&inst, kind, local, local_dirty, cloud_heads, ctx)
            }
            Decision::NeedMoreHistory { .. } => unreachable!("resolved in the loop above"),
        }
    }

    fn report_conflict(
        &self,
        inst: &InstanceRow,
        kind: crate::graph::ConflictKind,
        local: Option<SnapshotId>,
        local_dirty: bool,
        cloud: Vec<SnapshotId>,
        ctx: &OpCtx,
    ) -> Result<ReconcileReport> {
        self.db.instance_update(inst.id, |r| {
            r.state = InstanceState::Conflict;
            r.state_detail = Some("this computer and the cloud have independent changes".into());
        })?;
        self.db.event(Some(inst.id), "warn", "conflict", "divergent versions detected; both are preserved");
        Ok(ReconcileReport::Conflict(ConflictReport {
            kind,
            local: local.map(|l| self.summarize(inst.id, l, ctx)),
            local_dirty,
            cloud: cloud.into_iter().map(|c| self.summarize(inst.id, c, ctx)).collect(),
        }))
    }

    /// Prove from an already-scanned `LocalState` that the instance still matches its base snapshot,
    /// avoiding a second full disk walk under lock during fast-forward. Returns `false` if unsure so the
    /// caller falls back to `own_changes` (which handles launcher-maintained files and rule changes).
    fn prove_clean_against_base(
        &self,
        inst: &InstanceRow,
        target: &Manifest,
        local: &crate::restore::LocalState,
        ctx: &OpCtx,
    ) -> bool {
        if inst.pending_rules.is_some() || inst.rule_decisions.is_some() || !local.not_synced_here.is_empty() {
            return false;
        }
        let Some(base_id) = inst.base_snapshot else {
            return false;
        };
        let Ok(base) = self.manifest_shared(inst.id, base_id, ctx) else {
            return false;
        };
        if base.rules.hash != target.rules.hash {
            return false;
        }
        let mut base_files = 0usize;
        let mut base_dirs: HashSet<&str> = HashSet::new();
        for e in &base.entries {
            if e.is_file() {
                base_files += 1;
                let Some(lf) = local.files.get(&e.p) else {
                    return false;
                };
                let Some(expected) = e.h else {
                    return false;
                };
                if lf.content.hash != expected || lf.content.size != e.s || lf.mixed != e.mx {
                    return false;
                }
            } else {
                base_dirs.insert(e.p.as_str());
            }
        }
        local.files.len() == base_files
            && local.empty_dirs.len() == base_dirs.len()
            && local.empty_dirs.iter().all(|d| base_dirs.contains(d.as_str()))
    }

    fn apply_fast_forward(&self, inst: &InstanceRow, to: SnapshotId, ctx: &OpCtx) -> Result<ReconcileReport> {
        let remote = self.remote()?;
        let target = self.manifest(inst.id, to, ctx)?;
        self.learn_new_blobs(inst, to, &remote, ctx)?;
        let _lock = self.lock(inst.id, "fast-forward")?;
        self.ensure_idle(inst)?;
        let fresh = self.instance(inst.id)?;
        let (policies, local) = self.restore_scan(&fresh, &target, ctx)?;
        // Under the lock, prove that nothing changed locally since base (using `local`, or falling back
        // to `own_changes` if anything differs so self-maintained launcher files/rules are handled).
        if !self.prove_clean_against_base(&fresh, &target, &local, ctx) {
            let pending = self.own_changes(&fresh, ctx)?;
            if pending.dirty {
                return self.report_conflict(
                    &fresh,
                    crate::graph::ConflictKind::Diverged,
                    fresh.base_snapshot,
                    true,
                    vec![to],
                    ctx,
                );
            }
        }
        let idle = || self.ensure_idle(&fresh);
        let restore_cfg = self.restore_cfg();
        let env =
            RestoreEnv { db: &self.db, remote: &remote, policies: &policies, cfg: &restore_cfg, writers: Some(&idle) };
        let reason = format!("fast-forward to snapshot {}", to.short());
        let rep = restore::restore_in_place(
            &env,
            &fresh,
            &restore::RestoreRequest {
                target: &target,
                target_id: to,
                base: fresh.base_snapshot,
                reason: &reason,
                derive_note: None,
            },
            &local,
            ctx,
        )?;
        self.db.instance_update(inst.id, |r| r.last_synced_ms = Some(crate::db::now_ms()))?;
        self.write_companion_status_idle(inst.id);
        ctx.note(Phase::Reconcile, Level::Info, format!("updated to snapshot {} from the cloud", to.short()));
        let changes = match fresh.base_snapshot.map(|b| self.manifest_shared(inst.id, b, ctx)) {
            Some(Ok(before)) => crate::manifest::change_summary(&before, &target, &fresh.game_root),
            _ => Default::default(),
        };
        Ok(ReconcileReport::FastForwarded {
            from: inst.base_snapshot,
            to,
            files_written: rep.written,
            files_deleted: rep.deleted,
            changes,
        })
    }

    /// Snapshot (when idle and changed) → reconcile → upload. The "Sync now" button.
    pub fn sync_now(&self, id: InstanceId, ctx: &OpCtx) -> Result<(Option<SnapshotReport>, ReconcileReport)> {
        let inst = self.instance(id)?;
        if inst.rule_decisions.is_some() && inst.state == InstanceState::Ok {
            // new answers about unknown content: catch up first, so they are saved on top of the newest
            // version instead of beside it (which would look like two computers' changes)
            let r = self.reconcile_inner(id, ReconcileOpts::default(), false, ctx)?;
            if matches!(r, ReconcileReport::Conflict(_) | ReconcileReport::Offline { .. }) {
                return Ok((None, r));
            }
        }
        let inst = self.instance(id)?;
        let mut snap = None;
        let mut just_saved = false;
        if inst.state == InstanceState::Ok {
            match self.snapshot(id, SnapshotOpts::default(), ctx) {
                Ok(r) => {
                    just_saved = true;
                    snap = Some(r)
                }
                // playing: the end-of-session snapshot will cover it — but say so, or "nothing to upload"
                // looks like "nothing changed"
                Err(Error::GameRunning(why)) => ctx.note(
                    Phase::Snapshot,
                    Level::Warn,
                    format!("not saving now, the instance is in use: {why}. It is saved when the game closes."),
                ),
                Err(e) => return Err(e),
            }
        }
        if just_saved
            && let Some(s) = &snap
            && let Some((rep, _)) = self.try_fast_sync(id, &s.result, ctx)?
        {
            return Ok((snap, rep));
        }
        let rep = self.reconcile_inner(id, ReconcileOpts::default(), just_saved, ctx)?;
        Ok((snap, rep))
    }

    // ---- HEAD pointer fast path -------------------------------------------------------------------------

    fn known_head(&self, id: InstanceId) -> Result<Option<KnownHead>> {
        Ok(self.db.meta_get(&format!("{KNOWN_HEAD}{id}"))?.and_then(|v| serde_json::from_str(&v).ok()))
    }

    fn set_known_head(&self, id: InstanceId, k: Option<&KnownHead>) -> Result<()> {
        match k {
            Some(k) => self.db.meta_set(&format!("{KNOWN_HEAD}{id}"), &serde_json::to_string(k)?),
            None => self.db.meta_delete(&format!("{KNOWN_HEAD}{id}")),
        }
    }

    /// Read HEAD; when the last full look at the cloud is too old for HEAD alone to be trusted, list the
    /// snapshots at the same time (no extra wait). Returns the pointer, its version, and whether it may be
    /// trusted for a snapshot that equals it: no unseen cleanup, no recorded fork, and a recent full look
    /// or a listing that confirms it ([`Self::listing_confirms`]).
    fn read_head_checked(
        &self,
        id: InstanceId,
        remote: &crate::remote::Remote,
        ctx: &OpCtx,
    ) -> Result<Option<(HeadPointer, String, bool)>> {
        let stale = !self.discovery_recent(id)?;
        let (head, listing) = std::thread::scope(|s| {
            let listing = stale.then(|| s.spawn(|| remote.list_commits(id, ctx)));
            let head = remote.get_head_pointer(id, ctx);
            (head, listing.map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))))
        });
        let Some((p, v)) = head? else { return Ok(None) };
        let trusted = !self.note_cleanup(&p)?
            && p.forks.is_empty()
            && match listing {
                None => true,
                Some(Ok(l)) => self.listing_confirms(id, &l, p.snapshot)?,
                Some(Err(_)) => false,
            };
        Ok(Some((p, v, trusted)))
    }

    /// A listing of the snapshots stands in for a full look at the cloud when it shows nothing this
    /// computer does not already know and `head` is the cloud's only version: the full look would find
    /// nothing either (head records and leases only describe snapshots, and those are all known).
    fn listing_confirms(
        &self,
        id: InstanceId,
        listing: &[crate::remote::CommitListing],
        head: SnapshotId,
    ) -> Result<bool> {
        if !listing.iter().any(|c| c.id == head) {
            return Ok(false);
        }
        for c in listing {
            if !self.db.snapshot_get(id, c.id)?.is_some_and(|r| r.state.is_in_cloud()) {
                return Ok(false);
            }
        }
        let g = Graph::load(&self.db, id)?;
        if g.first_unknown_cloud_node().is_some() || g.cloud_heads() != [head] {
            return Ok(false);
        }
        self.db.meta_set(&format!("{LAST_DISCOVERY}{id}"), &crate::db::now_ms().to_string())?;
        Ok(true)
    }

    fn discovery_recent(&self, id: InstanceId) -> Result<bool> {
        let last: i64 = self.db.meta_get(&format!("{LAST_DISCOVERY}{id}"))?.and_then(|v| v.parse().ok()).unwrap_or(0);
        Ok(crate::db::now_ms() - last < HEAD_TRUST_MS)
    }

    /// This computer published `fork` but lost the race to move HEAD: record it in HEAD (compare-and-swap,
    /// retried), so that the computer that won — and every other — sees the conflict instead of trusting
    /// HEAD. Best effort: if it cannot be recorded, the periodic full look still finds it.
    fn record_fork(&self, id: InstanceId, fork: SnapshotId, remote: &crate::remote::Remote, ctx: &OpCtx) {
        for _ in 0..5 {
            let Ok(Some((mut p, v))) = remote.get_head_pointer(id, ctx) else { return };
            if p.snapshot == fork || p.forks.contains(&fork) {
                return;
            }
            p.forks.push(fork);
            p.updated = crate::manifest::now_rfc3339();
            match remote.swap_head_pointer(&p, Some(v), ctx) {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => continue, // moved meanwhile: read it again
            }
        }
    }

    /// Storage with atomic compare-and-swap (R2/S3): only there is a HEAD pointer kept.
    pub(crate) fn head_pointer_remote(&self) -> Option<crate::remote::Remote> {
        self.remote().ok().filter(|r| r.storage.capabilities().conditional_write)
    }

    /// Whether the connected storage supports the atomic HEAD pointer fast path (R2/S3).
    pub fn supports_head_pointer(&self) -> bool {
        self.head_pointer_remote().is_some()
    }

    fn new_head_pointer(
        &self,
        id: InstanceId,
        snapshot: SnapshotId,
        parent: Option<SnapshotId>,
        indexes: Vec<crate::hash::Hash>,
    ) -> HeadPointer {
        let (device_id, device_name) = self.device();
        HeadPointer {
            format: crate::remote::HEAD_POINTER_FORMAT.into(),
            version: 1,
            instance: id,
            snapshot,
            parent,
            device_id,
            device_name,
            updated: crate::manifest::now_rfc3339(),
            indexes,
            forks: vec![],
            cleanup: self.cleanup_seen().unwrap_or(0),
        }
    }

    /// The latest cleanup this computer knows of (see [`HeadPointer::cleanup`]).
    pub(crate) fn cleanup_seen(&self) -> Result<u64> {
        Ok(self.db.meta_get(CLEANUP_SEEN)?.and_then(|v| v.parse().ok()).unwrap_or(0))
    }

    /// A HEAD that reports a cleanup this computer has not seen: the cache of what the cloud holds may
    /// list deleted packs, so forget it. Returns `true` then, and the caller must not trust the fast path.
    pub(crate) fn set_cleanup_seen(&self, stamp: u64) -> Result<()> {
        self.db.meta_set(CLEANUP_SEEN, &stamp.to_string())
    }

    pub(crate) fn note_cleanup(&self, p: &HeadPointer) -> Result<bool> {
        if p.cleanup <= self.cleanup_seen()? {
            return Ok(false);
        }
        // as after any loss of cloud data: no fast path until a deep check has looked everything up
        self.db.remote_cache_clear()?;
        self.db.mark_cloud_data_lost()?;
        self.db.meta_set(CLEANUP_SEEN, &p.cleanup.to_string())?;
        Ok(true)
    }

    /// The fast path of `sync` (see [`HeadPointer`]): when this computer's last known HEAD is still the
    /// cloud's, "nothing changed" is one read and a new snapshot is published with no listing at all.
    /// `None`: not applicable or the cloud moved — the caller takes the full path.
    fn try_fast_sync(
        &self,
        id: InstanceId,
        result: &SnapshotResult,
        ctx: &OpCtx,
    ) -> Result<Option<(ReconcileReport, Option<crate::upload::UploadReport>)>> {
        let Some(remote) = self.head_pointer_remote() else { return Ok(None) };
        let inst = self.instance(id)?;
        if inst.state != InstanceState::Ok || self.db.deep_check_due(id)?.is_some() {
            return Ok(None);
        }
        let Some(known) = self.known_head(id)? else { return Ok(None) };
        self.guard_provider(&inst)?;
        let ctx = &ctx.clone().with_instance(id);
        match result {
            SnapshotResult::Unchanged { base } => {
                if inst.base_snapshot != Some(*base) || known.snapshot != *base {
                    return Ok(None);
                }
                ctx.mark("fast path: read HEAD");
                match self.read_head_checked(id, &remote, ctx) {
                    Ok(Some((p, v, true))) if p.snapshot == *base => {
                        self.set_known_head(id, Some(&KnownHead { snapshot: *base, version: v }))?;
                        Ok(Some((ReconcileReport::UpToDate { head: *base }, None)))
                    }
                    Ok(_) => Ok(None),
                    Err(e) if is_offline(&e) => {
                        Ok(Some((ReconcileReport::Offline { base: inst.base_snapshot, reason: e.to_string() }, None)))
                    }
                    Err(e) => Err(e),
                }
            }
            SnapshotResult::Created { id: sid } => {
                let graph = Graph::load(&self.db, id)?;
                if graph.unpublished_in_order() != vec![*sid]
                    || graph.get(*sid).map(|n| n.parents.as_slice()) != Some(&[known.snapshot][..])
                    || self.db.full_check_peek(id, crate::upload::FULL_CHECK_EVERY)?
                {
                    return Ok(None);
                }
                let _ul = match crate::lock::InstanceLock::try_acquire_kind(&self.locks_dir(), id, "upload", "upload") {
                    Ok(l) => l,
                    Err(Error::Busy(_)) => return Ok(None),
                    Err(e) => return Err(e),
                };
                let up = Uploader {
                    remote: &remote,
                    db: &self.db,
                    state_dir: &self.cfg.state_dir,
                    device: self.device(),
                    concurrency: self.upload_concurrency(),
                };
                // read in parallel with the upload: a cleanup elsewhere records itself in HEAD before it
                // deletes anything, and this save may rely on data it deleted. Without a recent full look at
                // the cloud, a listing must also show that no version appeared that this computer has not seen.
                let stale = !self.discovery_recent(id)?;
                let no_cleanup = |ctx: &OpCtx| -> Result<bool> {
                    let (head, listing) = std::thread::scope(|s| {
                        let listing = stale.then(|| s.spawn(|| remote.list_commits(id, ctx)));
                        let head = remote.get_head_pointer(id, ctx);
                        (head, listing.map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))))
                    });
                    if let Some((p, _)) = head?
                        && self.note_cleanup(&p)?
                    {
                        return Ok(false);
                    }
                    Ok(match listing {
                        None => true,
                        Some(l) => self.listing_confirms(id, &l?, known.snapshot)?,
                    })
                };
                let report = match up.publish_fast(id, *sid, &no_cleanup, ctx) {
                    Ok(Some(r)) => Some(r),
                    Ok(None) => return Ok(None),
                    Err(e) if is_offline(&e) => {
                        return Ok(Some((
                            ReconcileReport::LocalAhead {
                                snapshots: vec![*sid],
                                uploaded: false,
                                upload_error: Some(e.to_string()),
                            },
                            None,
                        )));
                    }
                    Err(e) => return Err(e),
                };
                ctx.mark("fast path: move HEAD");
                let mut new_index = self.session_checkpoint_indexes(id)?;
                if let Some(ix) = report.as_ref().and_then(|r| r.index)
                    && !new_index.contains(&ix)
                {
                    new_index.push(ix);
                }
                let p = self.new_head_pointer(id, *sid, Some(known.snapshot), new_index);
                match remote.swap_head_pointer(&p, Some(known.version), ctx)? {
                    Some(v) => {
                        // the storage's listings are strongly consistent: published is discoverable
                        self.db.snapshot_set_state(id, *sid, SnapshotState::Visible)?;
                        let _ = std::fs::remove_dir_all(snapshot::snapshot_staging_dir(&self.cfg.state_dir, *sid));
                        self.db.staged_remove_snapshot(*sid)?;
                        let _ = self.clear_session_checkpoint_indexes(id);
                        self.db.count_publication(id, crate::upload::FULL_CHECK_EVERY)?;
                        self.set_known_head(id, Some(&KnownHead { snapshot: *sid, version: v }))?;
                        let pid = remote.provider_id();
                        self.db.instance_update(id, |r| {
                            r.last_synced_ms = Some(crate::db::now_ms());
                            r.provider_id = Some(pid);
                        })?;
                        self.refresh_companion_status(id);
                        Ok(Some((
                            ReconcileReport::LocalAhead { snapshots: vec![*sid], uploaded: true, upload_error: None },
                            report.map(|mut r| {
                                r.state = SnapshotState::Visible;
                                r
                            }),
                        )))
                    }
                    // someone else published since: the snapshot is in the cloud; record it in HEAD so that
                    // the other computer sees the conflict too, and let the full path report it here
                    None => {
                        self.set_known_head(id, None)?;
                        self.record_fork(id, *sid, &remote, ctx);
                        Ok(None)
                    }
                }
            }
        }
    }

    /// Before a launch: is the cloud still where this computer left it? One read of the HEAD pointer
    /// (storage with atomic compare-and-swap only). `true` means there is nothing to download; local
    /// changes, if any, are saved when the game exits. `false`: unknown — take the full path.
    pub fn cloud_unchanged(&self, id: InstanceId, ctx: &OpCtx) -> Result<bool> {
        let Some(remote) = self.head_pointer_remote() else { return Ok(false) };
        let inst = self.instance(id)?;
        let Some(known) = self.known_head(id)? else { return Ok(false) };
        if inst.state != InstanceState::Ok
            || inst.base_snapshot != Some(known.snapshot)
            || self.db.deep_check_due(id)?.is_some()
        {
            return Ok(false);
        }
        self.guard_provider(&inst)?;
        ctx.mark("read HEAD");
        match self.read_head_checked(id, &remote, ctx)? {
            Some((p, v, true)) if p.snapshot == known.snapshot => {
                self.set_known_head(id, Some(&KnownHead { snapshot: known.snapshot, version: v }))?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Lightweight single-GET check used by the desktop background sync loop.
    ///
    /// Unlike [`Self::cloud_unchanged`], this never lists commits (`list_commits` counts as a write op on
    /// hosted R2) and distinguishes "no HEAD pointer / unknown" from "HEAD genuinely moved on another PC",
    /// preventing idle instances without a cached `known_head` (or after a cleanup) from triggering full
    /// reconciles on every timer tick.
    pub fn poll_remote_head(&self, id: InstanceId, ctx: &OpCtx) -> Result<BackgroundHeadPoll> {
        let Some(remote) = self.head_pointer_remote() else { return Ok(BackgroundHeadPoll::Unknown) };
        let inst = self.instance(id)?;
        if inst.state != InstanceState::Ok {
            return Ok(BackgroundHeadPoll::Unknown);
        }
        let Some(base) = inst.base_snapshot else { return Ok(BackgroundHeadPoll::Unknown) };
        self.guard_provider(&inst)?;
        let Some((p, v)) = remote.get_head_pointer(id, ctx)? else {
            return Ok(BackgroundHeadPoll::Unknown);
        };
        let _ = self.note_cleanup(&p)?;
        if p.snapshot == base && p.forks.is_empty() {
            self.bg_polled_head.lock().remove(&id);
            if self.known_head(id)?.as_ref().map(|k| (&k.snapshot, &k.version)) != Some((&base, &v))
                && self
                    .db
                    .snapshot_get(id, base)?
                    .is_some_and(|r| r.kind == crate::manifest::SnapshotKind::Normal && r.state.is_in_cloud())
            {
                let _ = self.set_known_head(id, Some(&KnownHead { snapshot: base, version: v }));
            }
            Ok(BackgroundHeadPoll::Unchanged)
        } else {
            let mut seen = self.bg_polled_head.lock();
            if seen.get(&id).is_some_and(|(prev_base, prev_v)| *prev_base == base && prev_v == &v) {
                return Ok(BackgroundHeadPoll::Unknown);
            }
            seen.insert(id, (base, v));
            Ok(BackgroundHeadPoll::Moved)
        }
    }

    /// Before a fast-forward to `to`: learn where its new data lives. When the HEAD pointer says `to` was
    /// published on top of this computer's base and names the index uploaded with it, that one index is
    /// all that is new (everything older this computer already knows): read it instead of listing every
    /// pack and index in the cloud. HEAD only moves after the packs and the manifest are stored.
    fn learn_new_blobs(
        &self,
        inst: &InstanceRow,
        to: SnapshotId,
        remote: &crate::remote::Remote,
        ctx: &OpCtx,
    ) -> Result<()> {
        if let Some(r) = self.head_pointer_remote()
            && let Ok(Some((p, _))) = r.get_head_pointer(inst.id, ctx)
            && p.snapshot == to
            && p.parent == inst.base_snapshot
            && !p.indexes.is_empty()
            && self.db.deep_check_due(inst.id)?.is_none()
        {
            ctx.mark("catch up: read the index named by HEAD");
            for ix in &p.indexes {
                if self.db.index_seen(*ix)? {
                    continue;
                }
                // HEAD's index is an optimisation: a cleanup may have merged it into another one, or it may
                // be unreadable. Then learn from the listing as usual (the data itself is checked anyway).
                let doc = match remote.get_index(*ix, ctx) {
                    Ok(d) => d,
                    Err(e) if e.is_cancelled() => return Err(e),
                    Err(_) => return remote.sync_index_cache(ctx).map(|_| ()),
                };
                self.db.packs_put_many(doc.packs.iter().map(|pk| (pk.id, pk.size, None, None)))?;
                self.db.blobs_put_packs(doc.packs.iter().map(|pk| (pk.id, pk.blobs.as_slice())))?;
                self.db.index_mark_seen(*ix)?;
            }
            return Ok(());
        }
        remote.sync_index_cache(ctx).map(|_| ())
    }

    /// After the full path: point HEAD at this computer's base when that is a published descendant of
    /// where HEAD is (or there is no HEAD yet), and remember it so the next sync can take the fast path.
    /// Best effort: any failure just leaves the next sync on the full path.
    fn sync_head_pointer(&self, id: InstanceId, ctx: &OpCtx) -> Result<()> {
        let Some(remote) = self.head_pointer_remote() else { return Ok(()) };
        let inst = self.instance(id)?;
        let Some(base) = inst.base_snapshot else { return Ok(()) };
        let published = self.db.snapshot_get(id, base)?.is_some_and(|r| {
            r.kind == crate::manifest::SnapshotKind::Normal
                && matches!(r.state, SnapshotState::Published | SnapshotState::Visible | SnapshotState::Remote)
        });
        // never a crash save, nor while one waits for a decision
        if !published || inst.state != InstanceState::Ok {
            return self.set_known_head(id, None);
        }
        ctx.mark("HEAD pointer");
        let g = Graph::load(&self.db, id)?;
        let descends = |a: SnapshotId, b: SnapshotId| g.is_ancestor(a, b) == crate::graph::Relation::Yes;
        // a recent full look found this version to be the only one in the cloud: HEAD may be re-anchored on it
        // whatever it says (it can name a discarded crash save, or carry forks that are all resolved)
        let single_head =
            g.first_unknown_cloud_node().is_none() && g.cloud_heads() == [base] && self.discovery_recent(id)?;
        let head = remote.get_head_pointer(id, ctx)?;
        if let Some((p, _)) = &head {
            self.note_cleanup(p)?;
        }
        let known = match head {
            // trusted only without recorded forks
            Some((p, v)) if p.snapshot == base && p.forks.is_empty() => Some(KnownHead { snapshot: base, version: v }),
            Some((p, _)) if p.snapshot == base && !single_head => None,
            Some((p, v)) if descends(p.snapshot, base) || single_head => {
                // moving HEAD forward (or re-anchoring it); a fork this version descends from is resolved by it
                let parent = if p.snapshot == base { p.parent } else { Some(p.snapshot) };
                let mut np = self.new_head_pointer(id, base, parent, vec![]);
                np.cleanup = np.cleanup.max(p.cleanup);
                np.forks =
                    p.forks.iter().copied().filter(|f| !single_head && *f != base && !descends(*f, base)).collect();
                let unresolved = !np.forks.is_empty();
                remote
                    .swap_head_pointer(&np, Some(v), ctx)?
                    .filter(|_| !unresolved)
                    .map(|v| KnownHead { snapshot: base, version: v })
            }
            Some((p, _)) => {
                // this computer's published version is on another branch than HEAD: make it visible
                if !descends(base, p.snapshot) {
                    self.record_fork(id, base, &remote, ctx);
                }
                None
            }
            None => {
                let np = self.new_head_pointer(id, base, None, vec![]);
                remote.swap_head_pointer(&np, None, ctx)?.map(|v| KnownHead { snapshot: base, version: v })
            }
        };
        self.set_known_head(id, known.as_ref())
    }

    /// Re-hash the whole instance against its base snapshot (a *full* scan, ignoring the index).
    pub fn verify_local(&self, id: InstanceId, ctx: &OpCtx) -> Result<VerifyReport> {
        let inst = self.instance(id)?;
        // it records what it hashes as the trusted file index: never while a restore is half applied
        self.require_state(&inst, &[InstanceState::Ok, InstanceState::Conflict, InstanceState::CrashPending])?;
        self.check_marker(&inst)?;
        let _lock = self.lock(id, "verify")?;
        let (rules, _) = self.rules_for(&inst, ctx)?;
        let base = inst.base_snapshot.map(|b| self.manifest(id, b, ctx)).transpose()?;
        let mut opts = self.cfg.snapshot.scan.now();
        opts.mode = ScanMode::Full;
        let w = walk(&inst.root, &rules, &HashMap::new(), &opts, ctx)?;
        let cands: Vec<&crate::scan::Candidate> = w.files.iter().collect();
        let sink = CountingSink::new(self.db.clone());
        let hp = hash_phase(
            &inst.root,
            &cands,
            &sink,
            &self.cfg.snapshot.chunking,
            &self.policies_for(&inst),
            opts.threads,
            ctx,
        )?;
        let hashed: HashMap<&str, &crate::scan::HashedFile> = hp.hashed.iter().map(|h| (h.path.as_str(), h)).collect();
        let (mut changed, mut missing, mut extra) = (vec![], vec![], vec![]);
        let mut seen = HashSet::new();
        if let Some(b) = &base {
            for e in b.entries.iter().filter(|e| e.is_file()) {
                match hashed.get(e.p.as_str()) {
                    None => missing.push(e.p.clone()),
                    Some(h) => {
                        seen.insert(e.p.as_str());
                        if e.h != Some(h.content.hash) || e.s != h.content.size {
                            changed.push(e.p.clone());
                        }
                    }
                }
            }
        }
        for p in hashed.keys() {
            if !seen.contains(p) {
                extra.push((*p).to_string());
            }
        }
        changed.sort();
        missing.sort();
        extra.sort();
        // The observation is exact: refresh the index and the verification time.
        let now = crate::scan::now_ns();
        let rows: Vec<crate::db::IndexRow> = hp
            .hashed
            .iter()
            .map(|h| crate::db::IndexRow {
                path: h.path.clone(),
                size: h.stat.size,
                mtime_ns: h.stat.mtime_ns,
                ctime_ns: h.stat.ctime_ns,
                file_id: h.stat.file_id.clone(),
                hash: h.content.hash,
                recipe: h.content.recipe,
                mixed: h.mixed.clone(),
                content_size: h.content.size,
                hashed_at_ns: h.hashed_at_ns,
                verified_at_ns: now,
            })
            .collect();
        self.db.index_replace(id, &rows)?;
        self.db.instance_update(id, |r| {
            r.last_full_verify_ms = Some(crate::db::now_ms());
            r.needs_full_scan = false;
        })?;
        Ok(VerifyReport { files_checked: hp.hashed.len() as u64, changed, missing, extra })
    }

    /// After a restore that wrote the instance from verified data: the file index is the manifest's
    /// content hashes with each file's metadata as it is now, as a scan would have recorded it. Files
    /// written within the racy window are still hashed again by the next scan (see `scan::classify`).
    pub(crate) fn trust_restored_files(
        &self,
        id: InstanceId,
        root: &std::path::Path,
        m: &crate::manifest::Manifest,
    ) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let files: Vec<&crate::manifest::Entry> = m.entries.iter().filter(|e| e.is_file()).collect();
        let abs_paths: Vec<std::path::PathBuf> = files.iter().map(|e| crate::journal::live_path(root, &e.p)).collect();
        let stats = crate::fsutil::stat_many_nofollow(&abs_paths, self.cfg.snapshot.scan.threads);
        let mut rows = Vec::with_capacity(files.len());
        for (e, st) in files.into_iter().zip(stats) {
            let Some(st) = st else { continue };
            if st.kind != crate::fsutil::FileKind::File {
                continue;
            }
            rows.push(crate::db::IndexRow {
                path: e.p.clone(),
                size: st.size,
                mtime_ns: st.mtime_ns,
                ctime_ns: st.ctime_ns,
                file_id: st.file_id,
                hash: e.h.unwrap_or(crate::hash::Hash::of(b"")),
                recipe: e.r,
                mixed: e.mx.clone(),
                content_size: e.s,
                hashed_at_ns: now,
                verified_at_ns: now,
            });
        }
        self.db.index_replace(id, &rows)?;
        self.db.instance_update(id, |r| r.needs_full_scan = false)?;
        Ok(())
    }

    /// Mark the file index untrusted: the next snapshot hashes everything.
    pub fn rescan(&self, id: InstanceId) -> Result<()> {
        self.db.instance_update(id, |r| r.needs_full_scan = true)?;
        Ok(())
    }

    /// Check that everything a snapshot needs is present in the cloud. `deep` also downloads and
    /// hash-verifies every blob.
    pub fn verify_remote(
        &self,
        id: InstanceId,
        snapshot: Option<SnapshotId>,
        deep: bool,
        ctx: &OpCtx,
    ) -> Result<RemoteVerifyReport> {
        let inst = self.instance(id)?;
        let remote = self.remote()?;
        let sid = snapshot.or(inst.base_snapshot).ok_or_else(|| Error::NotFound("no snapshot to verify".into()))?;
        let m = self.manifest(id, sid, ctx)?;
        remote.sync_index_cache(ctx)?;
        let mut rep = RemoteVerifyReport { snapshot: Some(sid), ..Default::default() };
        let mut missing_packs: HashSet<crate::hash::Hash> = HashSet::new();
        let mut checked_packs: HashSet<crate::hash::Hash> = HashSet::new();
        let known_sizes = self.db.packs_known()?;
        // Existence of the packs behind a set of blobs (strongly consistent `stat`, not a listing).
        let check_conc = remote.storage.capabilities().recommended_concurrency.clamp(2, 16);
        let check_packs = |blobs: &HashSet<crate::hash::Hash>,
                           rep: &mut RemoteVerifyReport,
                           missing: &mut HashSet<crate::hash::Hash>,
                           checked: &mut HashSet<crate::hash::Hash>|
         -> Result<HashSet<crate::hash::Hash>> {
            let mut packs = HashSet::new();
            for b in blobs {
                match self.db.blob_lookup(*b)? {
                    Some((p, _)) => {
                        packs.insert(p);
                    }
                    None => rep.unlisted_blobs.push(b.to_hex()),
                }
            }
            let to_check: Vec<crate::hash::Hash> = packs.iter().copied().filter(|p| checked.insert(*p)).collect();
            for (p, res) in to_check.iter().zip(remote.stat_packs(&to_check, check_conc, ctx)?) {
                match res {
                    Some(info) if known_sizes.get(p).is_none_or(|s| *s == info.size) => {}
                    _ => {
                        missing.insert(*p);
                    }
                }
            }
            Ok(packs)
        };
        // 1. the blobs named by the manifest itself (single blobs and recipes)
        let mut blobs: HashSet<crate::hash::Hash> = HashSet::new();
        let mut recipes: Vec<(&crate::manifest::Entry, crate::hash::Hash)> = vec![];
        for e in m.entries.iter().filter(|e| e.is_file() && e.s > 0) {
            match (e.r, e.h) {
                (Some(r), _) => {
                    blobs.insert(r);
                    recipes.push((e, r));
                }
                (None, Some(h)) => {
                    blobs.insert(h);
                }
                _ => {}
            }
        }
        let root_packs = check_packs(&blobs, &mut rep, &mut missing_packs, &mut checked_packs)?;
        // 2. chunk lists, read only from packs that exist (batched in parallel)
        let mut readable_recipes: Vec<(&crate::manifest::Entry, crate::hash::Hash)> = vec![];
        for (e, r) in recipes {
            match self.db.blob_lookup(r)? {
                Some((p, _)) if !missing_packs.contains(&p) => readable_recipes.push((e, r)),
                _ => rep.damaged_blobs.push(format!("recipe of {} cannot be read (its pack is missing)", e.p)),
            }
        }
        let mut chunk_blobs: HashSet<crate::hash::Hash> = HashSet::new();
        if !readable_recipes.is_empty() {
            let hashes: Vec<_> = readable_recipes.iter().map(|(_, r)| *r).collect();
            let fetched = remote.read_blobs(&hashes, check_conc, ctx)?;
            for (e, r) in readable_recipes {
                let decoded = match fetched.get(&r) {
                    Some(Ok(b)) => crate::manifest::Recipe::decode(b, e.s),
                    Some(Err(err)) => Err(Error::Corrupt(err.to_string())),
                    None => Err(Error::Corrupt("recipe was not returned".into())),
                };
                match decoded {
                    Ok(rc) => chunk_blobs.extend(rc.chunks.iter().map(|c| c.0)),
                    Err(err) => rep.damaged_blobs.push(format!("recipe of {}: {err}", e.p)),
                }
            }
        }
        check_packs(&chunk_blobs, &mut rep, &mut missing_packs, &mut checked_packs)?;
        blobs.extend(chunk_blobs);
        let _ = root_packs;
        rep.blobs_checked = blobs.len() as u64;
        rep.packs_checked = checked_packs.len() as u64;
        rep.missing_packs = missing_packs.iter().map(|p| p.to_hex()).collect();
        rep.missing_packs.sort();
        if deep && rep.missing_packs.is_empty() {
            let dir = tempfile::tempdir().map_err(|e| Error::io("creating temp dir", e))?;
            let all: Vec<_> = blobs.iter().copied().collect();
            if let Err(e) = remote.fetch_blobs(&all, dir.path(), self.cfg.restore.concurrency, ctx) {
                rep.damaged_blobs.push(e.to_string());
            }
        }
        Ok(rep)
    }
}
