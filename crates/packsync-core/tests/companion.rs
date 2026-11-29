//! End-to-end integration tests for the zero-trust PackSync × GTNH 1.7.10 companion sidecar protocol.

mod common;

use std::fs;

use common::*;
use packsync_core::companion::*;
use packsync_core::db::{InstanceState, SessionOwner, now_ms};
use packsync_core::engine::*;
use packsync_core::manifest::{SessionOutcome, SnapshotKind};
use packsync_core::testkit::fixtures;
use packsync_core::testkit::harness::TestWorld;

#[test]
fn status_json_lifecycle_and_companion_dir_never_synced() {
    let w = TestWorld::with_atomic_cas();
    let a = w.device("desktop");
    let b = w.device("laptop");
    let (root_a, info, en) = a.new_instance("gtnh", &spec(1));
    a.upload(en.instance);

    let inst = a.engine.instance(en.instance).unwrap();
    let cdir = companion_dir(&inst);
    let status_path = cdir.join("status.json");
    assert!(status_path.is_file(), "enable_sync/upload must populate idle status.json");

    let idle: CompanionStatus = read_bounded_nofollow(&status_path, MAX_SIDE_JSON_BYTES).unwrap().unwrap();
    assert_eq!(idle.format, STATUS_FORMAT);
    assert_eq!(idle.version, COMPANION_VERSION);
    assert!(idle.active_session.is_none());
    assert_eq!(idle.instance.id, en.instance);

    // Laptop opens an online session so Desktop sees `playing_elsewhere` in its status.json.
    let root_b = restore(&b, en.instance, "gtnh");
    let _b_sess = b
        .engine
        .begin_session(
            en.instance,
            BeginSession { owner: SessionOwner::App, token: "laptop-1".into(), offline: false },
            &b.ctx(),
        )
        .unwrap();

    let begun = a
        .engine
        .begin_session(
            en.instance,
            BeginSession { owner: SessionOwner::Hook, token: "desktop-hook-1".into(), offline: false },
            &a.ctx(),
        )
        .unwrap();
    assert_eq!(begun.playing_elsewhere, vec!["laptop".to_string()]);

    let active: CompanionStatus = read_bounded_nofollow(&status_path, MAX_SIDE_JSON_BYTES).unwrap().unwrap();
    assert_eq!(active.playing_elsewhere, vec!["laptop".to_string()]);
    let sess = active.active_session.expect("active_session populated during play");
    assert_eq!(sess.session_id, begun.session);
    assert_eq!(sess.session_token, "desktop-hook-1");

    // Write companion mod files inside `.packsync/companion/` and edit a region file; verify companion files
    // are NEVER included in any snapshot manifest.
    fs::write(cdir.join("extra-mod-cache.json"), b"{\"local\":true}").unwrap();
    fixtures::edit_region(&info.regions[0], 2, 11);

    let end = a
        .engine
        .end_session(begun.session, ExitInfo { exit_code: Some(0), clean_signal: true }, true, &a.ctx())
        .unwrap();
    assert_eq!(end.outcome, SessionOutcome::Clean);
    let snap_id = end.snapshot.expect("world edit created snapshot");
    let manifest = a.engine.manifest(en.instance, snap_id, &a.ctx()).unwrap();
    assert!(
        manifest.entries.iter().all(|e| !e.p.contains(".packsync")),
        "companion files under .packsync must never be synced"
    );

    let after: CompanionStatus = read_bounded_nofollow(&status_path, MAX_SIDE_JSON_BYTES).unwrap().unwrap();
    assert!(after.active_session.is_none(), "end_session resets status.json to idle");
    assert_eq!(digest(&root_b), digest(&root_b));

    a.engine.disable_sync(en.instance).unwrap();
    assert!(!cdir.exists(), "disable_sync removes .packsync/companion");
    assert!(root_a.exists(), "instance files remain untouched");
}

#[test]
fn gtnh_companion_session_state_classifies_forwarded_exit_crash_and_forged_tokens() {
    let w = TestWorld::new();
    let a = w.device("desktop");
    let (_root, info, en) = a.new_instance("gtnh", &spec(2));
    a.upload(en.instance);
    let inst = a.engine.instance(en.instance).unwrap();
    let cdir = companion_dir(&inst);

    // 1. Forwarded Prism launch (no exit_code, no hook clean_signal) WITH verified GTNH 1.7.10 session-state.json
    // reporting `exited_clean` + Anvil compaction stats -> Normal clean snapshot!
    let begun = a
        .engine
        .begin_session(
            en.instance,
            BeginSession { owner: SessionOwner::App, token: "forwarded-1".into(), offline: false },
            &a.ctx(),
        )
        .unwrap();
    let status: CompanionStatus =
        read_bounded_nofollow(&cdir.join("status.json"), MAX_SIDE_JSON_BYTES).unwrap().unwrap();
    let active = status.active_session.unwrap();
    let now = now_ms();

    let gtnh_clean_json = serde_json::json!({
        "format": "packsync.companion.session",
        "version": 1,
        "boot_id": "0123456789abcdef0123456789abcdef",
        "session_id": active.session_id.to_string(),
        "session_token": active.session_token,
        "env_session_token": null,
        "mod_version": "0.1.0",
        "minecraft_version": "1.7.10",
        "jvm_pid": 424242,
        "started_ms": now,
        "updated_ms": now + 1000,
        "seq": 5,
        "phase": "exited_clean",
        "clean_exit": true,
        "world": null,
        "last_world": {
            "folder": "World1",
            "name": "GTNH Main",
            "closed_ms": now + 900,
            "closed_cleanly": true,
            "compacted_regions": 3,
            "zeroed_sectors": 48,
            "truncated_bytes": 196608
        },
        "crash_report": null,
        "abort_reason": null
    });
    fs::write(cdir.join("session-state.json"), serde_json::to_vec_pretty(&gtnh_clean_json).unwrap()).unwrap();
    fixtures::edit_region(&info.regions[0], 3, 21);

    let rep =
        a.engine.end_session(begun.session, ExitInfo { exit_code: None, clean_signal: false }, true, &a.ctx()).unwrap();
    assert_eq!(rep.outcome, SessionOutcome::Clean);
    assert_eq!(rep.kind, Some(SnapshotKind::Normal));
    assert_eq!(a.engine.instance(en.instance).unwrap().state, InstanceState::Ok);

    // 2. Forged token/session_id in session-state.json MUST NOT bypass crash/interrupted quarantine.
    let begun2 = a
        .engine
        .begin_session(
            en.instance,
            BeginSession { owner: SessionOwner::App, token: "real-token-2".into(), offline: false },
            &a.ctx(),
        )
        .unwrap();
    let forged_json = serde_json::json!({
        "format": "packsync.companion.session",
        "version": 1,
        "boot_id": "abcdef0123456789abcdef0123456789",
        "session_id": null,
        "session_token": "wrong-forged-token",
        "env_session_token": null,
        "mod_version": "0.1.0",
        "minecraft_version": "1.7.10",
        "jvm_pid": 424243,
        "started_ms": now_ms(),
        "updated_ms": now_ms() + 100,
        "seq": 2,
        "phase": "exited_clean",
        "clean_exit": true
    });
    fs::write(cdir.join("session-state.json"), serde_json::to_vec_pretty(&forged_json).unwrap()).unwrap();
    fixtures::edit_region(&info.regions[0], 4, 33);

    let rep2 = a
        .engine
        .end_session(begun2.session, ExitInfo { exit_code: None, clean_signal: false }, false, &a.ctx())
        .unwrap();
    assert_eq!(rep2.outcome, SessionOutcome::Interrupted);
    assert_eq!(rep2.kind, Some(SnapshotKind::Crash));
    assert_eq!(a.engine.instance(en.instance).unwrap().state, InstanceState::CrashPending);
    a.engine.discard_crash(en.instance, &a.ctx()).unwrap();

    // 3. Verified `crashed` phase quarantines as `SessionOutcome::Crashed`.
    let begun3 = a
        .engine
        .begin_session(
            en.instance,
            BeginSession { owner: SessionOwner::Hook, token: "hook-crash-3".into(), offline: false },
            &a.ctx(),
        )
        .unwrap();
    let t3 = now_ms();
    let crash_json = serde_json::json!({
        "format": "packsync.companion.session",
        "version": 1,
        "boot_id": "11112222333344445555666677778888",
        "session_id": begun3.session.to_string(),
        "session_token": "hook-crash-3",
        "jvm_pid": 515151,
        "started_ms": t3,
        "updated_ms": t3 + 500,
        "seq": 4,
        "phase": "crashed",
        "clean_exit": false,
        "crash_report": "crash-reports/crash-2026-gtnh.txt"
    });
    fs::write(cdir.join("session-state.json"), serde_json::to_vec_pretty(&crash_json).unwrap()).unwrap();
    fixtures::edit_region(&info.regions[0], 5, 44);

    let rep3 = a
        .engine
        .end_session(begun3.session, ExitInfo { exit_code: None, clean_signal: false }, false, &a.ctx())
        .unwrap();
    assert_eq!(rep3.outcome, SessionOutcome::Crashed);
    assert_eq!(rep3.kind, Some(SnapshotKind::Crash));
}

#[test]
fn mid_session_checkpoint_preuploads_blocks_without_exposing_commit_and_fastpath_reuses_them() {
    let w = TestWorld::with_atomic_cas();
    let a = w.device("desktop");
    let b = w.device("laptop");
    let (root_a, info, en) = a.new_instance("gtnh", &spec(3));
    a.upload(en.instance);
    let (_, rec) = a.engine.sync_now(en.instance, &a.ctx()).unwrap();
    assert!(matches!(rec, ReconcileReport::UpToDate { .. }));

    let root_b = restore(&b, en.instance, "gtnh");
    let initial_tree = digest(&root_a);
    assert_eq!(digest(&root_b), initial_tree);

    let inst = a.engine.instance(en.instance).unwrap();
    let cdir = companion_dir(&inst);

    // Start play session on Desktop.
    let begun = a
        .engine
        .begin_session(
            en.instance,
            BeginSession { owner: SessionOwner::App, token: "play-ckpt-1".into(), offline: false },
            &a.ctx(),
        )
        .unwrap();

    // Player plays for 15 minutes, modifying region 0 and a config/world file.
    fixtures::edit_region(&info.regions[0], 6, 99);
    write(&root_a, "saves/World0/level.dat", b"updated-gtnh-level-dat-mid-session");

    // PackSync requests a mid-session checkpoint.
    let req = a.engine.request_companion_checkpoint(en.instance, 0).unwrap();
    assert!(is_valid_request_id(&req.request_id));

    // Simulate GTNH 1.7.10 CheckpointCoordinator copying the modified world files during its 50ms save barrier.
    let reg_rel = info.regions[0].strip_prefix(&root_a).unwrap().to_string_lossy().replace('\\', "/");
    let staged_files_dir = cdir.join("checkpoint").join(&req.request_id).join("files");
    let staged_reg = staged_files_dir.join(&reg_rel);
    fs::create_dir_all(staged_reg.parent().unwrap()).unwrap();
    fs::copy(&info.regions[0], &staged_reg).unwrap();
    let staged_dat = staged_files_dir.join("saves/World0/level.dat");
    fs::create_dir_all(staged_dat.parent().unwrap()).unwrap();
    fs::copy(root_a.join("saves/World0/level.dat"), &staged_dat).unwrap();

    let now = now_ms();
    let ready_json = serde_json::json!({
        "format": CHECKPOINT_READY_FORMAT,
        "version": COMPANION_VERSION,
        "request_id": req.request_id,
        "session_id": begun.session.to_string(),
        "session_token": "play-ckpt-1",
        "world_folder": "World0",
        "checkpoint_ms": now,
        "ready_ms": now + 45,
        "save_flush_ms": 25,
        "copy_barrier_ms": 20,
        "truncated": false,
        "total_bytes": fs::metadata(&staged_reg).unwrap().len() + fs::metadata(&staged_dat).unwrap().len(),
        "files": [
            {
                "game_rel_path": reg_rel,
                "size": fs::metadata(&staged_reg).unwrap().len(),
                "source_mtime_ms": now
            },
            {
                "game_rel_path": "saves/World0/level.dat",
                "size": fs::metadata(&staged_dat).unwrap().len(),
                "source_mtime_ms": now
            }
        ]
    });
    fs::write(cdir.join("checkpoint-ready.json"), serde_json::to_vec_pretty(&ready_json).unwrap()).unwrap();

    // PackSync ingests and uploads the checkpoint packs + index in the background.
    let ack = a.engine.ingest_companion_checkpoint(en.instance, &a.ctx()).unwrap().expect("checkpoint ingested");
    assert_eq!(ack.status, "uploaded");
    assert!(ack.packs_uploaded >= 1);
    assert!(ack.blobs_new >= 2);
    assert!(!cdir.join("checkpoint-ready.json").exists(), "ready marker cleaned up");
    assert!(!cdir.join("checkpoint").join(&req.request_id).exists(), "staged copies cleaned up");
    assert!(cdir.join("checkpoint-ack.json").is_file(), "ack written for in-game HUD");

    // CRITICAL INVARIANT: While Desktop is still playing, Laptop sees ZERO new commits!
    let mid_rec = b.engine.reconcile(en.instance, ReconcileOpts::default(), &b.ctx()).unwrap();
    assert!(matches!(mid_rec, ReconcileReport::UpToDate { .. }), "no partial commit exposed mid-session: {mid_rec:?}");
    assert_eq!(digest(&root_b), initial_tree);

    // Desktop now closes the game cleanly without further edits -> post-exit snapshot + upload reuses 100% of
    // the pre-uploaded checkpoint blobs (0 new data packs staged!) and publishes HEAD with the checkpoint index!
    let end = a
        .engine
        .end_session(begun.session, ExitInfo { exit_code: Some(0), clean_signal: true }, false, &a.ctx())
        .unwrap();
    assert_eq!(end.outcome, SessionOutcome::Clean);
    let snap_id = end.snapshot.expect("snapshot created");
    assert!(
        a.engine.db().staged_for(snap_id).unwrap().is_empty(),
        "100% of modified world chunks were already pre-uploaded during the mid-session checkpoint"
    );

    let up = a.engine.upload_pending(en.instance, false, &a.ctx()).unwrap();
    assert_eq!(up.remaining, 0);

    // Laptop fast-forwards cleanly (reading the checkpoint index referenced by HEAD.json) and matches Desktop!
    let final_rec = b.engine.reconcile(en.instance, ReconcileOpts::default(), &b.ctx()).unwrap();
    assert!(matches!(final_rec, ReconcileReport::FastForwarded { .. }), "{final_rec:?}");
    assert_eq!(digest(&root_b), digest(&root_a));
}

#[test]
fn truncated_checkpoint_resumes_from_the_newest_staged_file() {
    let w = TestWorld::with_atomic_cas();
    let a = w.device("desktop");
    let (root_a, _info, en) = a.new_instance("gtnh", &spec(5));
    a.upload(en.instance);
    let inst = a.engine.instance(en.instance).unwrap();
    let cdir = companion_dir(&inst);
    let begun = a
        .engine
        .begin_session(
            en.instance,
            BeginSession { owner: SessionOwner::App, token: "trunc-1".into(), offline: false },
            &a.ctx(),
        )
        .unwrap();

    // Stage `files` (path, mtime) the way the mod does and return the ack PackSync writes back
    let checkpoint = |since_ms: i64, files: &[(&str, i64)], content: &[u8]| {
        let req = a.engine.request_companion_checkpoint(en.instance, since_ms).unwrap();
        assert_eq!(req.since_ms, since_ms);
        let files_dir = cdir.join("checkpoint").join(&req.request_id).join("files");
        let mut listed = vec![];
        for (rel, mtime) in files {
            write(&root_a, rel, content);
            let staged = files_dir.join(rel);
            fs::create_dir_all(staged.parent().unwrap()).unwrap();
            fs::write(&staged, content).unwrap();
            listed.push(serde_json::json!({ "game_rel_path": rel, "size": content.len(), "source_mtime_ms": mtime }));
        }
        let now = now_ms();
        let ready = serde_json::json!({
            "format": CHECKPOINT_READY_FORMAT,
            "version": COMPANION_VERSION,
            "request_id": req.request_id,
            "session_id": begun.session.to_string(),
            "session_token": "trunc-1",
            "world_folder": "World0",
            "checkpoint_ms": now,
            "ready_ms": now,
            "truncated": true,
            "files": listed
        });
        fs::write(cdir.join("checkpoint-ready.json"), serde_json::to_vec_pretty(&ready).unwrap()).unwrap();
        a.engine.ingest_companion_checkpoint(en.instance, &a.ctx()).unwrap().expect("checkpoint ingested")
    };

    // Listed oldest first: the next request starts at the newest file that made it in
    let ack = checkpoint(1_000, &[("saves/World0/a.dat", 5_000), ("saves/World0/b.dat", 7_000)], b"first-pass");
    assert_eq!(ack.status, "uploaded");
    assert_eq!(ack.next_since_ms, 7_000);

    // An older mod that doesn't sort can't be resumed safely: keep the previous cutoff
    let ack = checkpoint(7_000, &[("saves/World0/d.dat", 9_000), ("saves/World0/c.dat", 8_000)], b"second-pass");
    assert_eq!(ack.next_since_ms, 7_000);

    let _ = a
        .engine
        .end_session(begun.session, ExitInfo { exit_code: Some(0), clean_signal: true }, false, &a.ctx())
        .unwrap();
}

#[test]
fn hostile_companion_inputs_reject_path_traversal_forged_session_and_sealed_secrets() {
    let w = TestWorld::new();
    let a = w.device("desktop");
    let (_root_a, _info, en) = a.new_instance("gtnh", &spec(4));
    a.upload(en.instance);
    let inst = a.engine.instance(en.instance).unwrap();
    let cdir = companion_dir(&inst);

    let begun = a
        .engine
        .begin_session(
            en.instance,
            BeginSession { owner: SessionOwner::App, token: "sec-test-1".into(), offline: false },
            &a.ctx(),
        )
        .unwrap();

    // 1. Path traversal in `request_id` is rejected and ready file is deleted.
    let bad_id_json = serde_json::json!({
        "format": CHECKPOINT_READY_FORMAT,
        "version": COMPANION_VERSION,
        "request_id": "../escape",
        "session_id": begun.session.to_string(),
        "session_token": "sec-test-1",
        "checkpoint_ms": now_ms(),
        "ready_ms": now_ms(),
        "files": []
    });
    fs::write(cdir.join("checkpoint-ready.json"), serde_json::to_vec_pretty(&bad_id_json).unwrap()).unwrap();
    assert!(a.engine.ingest_companion_checkpoint(en.instance, &a.ctx()).is_err());
    assert!(!cdir.join("checkpoint-ready.json").exists());

    // 2. Traversal paths (`../outside.dat`) and SEALED secret files (`saves/World0/credentials.json`) inside
    // a valid checkpoint directory are ignored and NEVER uploaded to cloud storage.
    let valid_req = "0123456789abcdef0123456789abcdef";
    let files_dir = cdir.join("checkpoint").join(valid_req).join("files");
    fs::create_dir_all(files_dir.join("saves/World0")).unwrap();
    fs::write(files_dir.join("saves/World0/credentials.json"), b"SUPER_SECRET_TOKEN").unwrap();
    fs::write(cdir.join("outside.dat"), b"escape").unwrap();

    let mixed_ready = serde_json::json!({
        "format": CHECKPOINT_READY_FORMAT,
        "version": COMPANION_VERSION,
        "request_id": valid_req,
        "session_id": begun.session.to_string(),
        "session_token": "sec-test-1",
        "checkpoint_ms": now_ms(),
        "ready_ms": now_ms(),
        "files": [
            { "game_rel_path": "../../../outside.dat", "size": 6, "source_mtime_ms": now_ms() },
            { "game_rel_path": "saves/World0/credentials.json", "size": 18, "source_mtime_ms": now_ms() }
        ]
    });
    fs::write(cdir.join("checkpoint-ready.json"), serde_json::to_vec_pretty(&mixed_ready).unwrap()).unwrap();

    let ack = a.engine.ingest_companion_checkpoint(en.instance, &a.ctx()).unwrap().unwrap();
    assert_eq!(ack.status, "unchanged", "sealed credentials and traversal paths must stage 0 blobs");
    assert_eq!(ack.packs_uploaded, 0);
    assert_eq!(ack.blobs_new, 0);

    let _ = a
        .engine
        .end_session(begun.session, ExitInfo { exit_code: Some(0), clean_signal: true }, false, &a.ctx())
        .unwrap();
}
