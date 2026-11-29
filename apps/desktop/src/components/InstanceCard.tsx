import { useState } from "react";
import type { ReactNode } from "react";
import { ApiError, isWorldTooLargeError } from "../api/errors";
import type { InstanceStatus, SyncPhase } from "../api/types";
import { describeLaunch, describeSync, describeUpload } from "../lib/describe";
import { formatBytes, formatRelative, packLine, plural, sentence, worldsLine } from "../lib/format";
import { canPlay, phaseInfo } from "../lib/phases";
import { href, navigate } from "../lib/router";
import { ConflictDialog } from "../dialogs/ConflictDialog";
import { CrashDialog } from "../dialogs/CrashDialog";
import { UnknownDialog } from "../dialogs/UnknownDialog";
import { UploadTooLargeDialog } from "../dialogs/UploadTooLargeDialog";
import { useAction, useAppState, useStore } from "../state/context";
import { Banner, Button, Pill } from "../ui/controls";
import { ErrorNote } from "../ui/ErrorNote";
import { Stepper } from "../ui/Stepper";
import { useRunningJobs } from "./hooks";
import { JobBar } from "./JobBar";

/** Run "Sync now" and report the outcome; shared by the card and the detail page. */
export function useSyncNow(
  inst: { id: string; name: string },
  openConflict: () => void,
  onTooLarge?: (message: string) => void,
) {
  const store = useStore();
  return useAction(async () => {
    try {
      const r = await store.runJob("instance.sync", { instance: inst.id });
      const o = describeSync(r);
      if (r.reconcile.outcome === "conflict") {
        openConflict(); // the dialog says it all; a toast on top of it would only be in the way
      } else {
        store.toast(o.tone === "danger" ? "error" : o.tone === "warn" ? "warn" : "success", o.text, inst.name);
      }
      await store.refreshInstances();
      return r;
    } catch (e) {
      const err = ApiError.from(e);
      if (isWorldTooLargeError(err, store.getState().storage?.kind)) {
        onTooLarge?.(err.message);
      }
      throw err;
    }
  });
}

/** Start the game. `skipSync` is the person's explicit choice to play the local copy without asking the cloud. */
export function usePlay(inst: { id: string; name: string }) {
  const store = useStore();
  return useAction(async (opts?: { skipSync?: boolean }) => {
    const r = await store.runJob("launch.start", { instance: inst.id, options: opts?.skipSync ? { skip_sync: true } : {} });
    const o = describeLaunch(r);
    store.toast(o.tone === "danger" ? "error" : o.tone === "warn" ? "warn" : "success", o.text, inst.name);
    for (const w of r.warnings) store.toast("warn", w, inst.name);
    await store.refreshInstances();
    return r;
  });
}

/** What to offer when Play failed: for "the cloud can't be reached", the explicit choice to play offline. */
export function PlayError({
  error,
  play,
  inst,
  extraActions,
}: {
  error: ApiError | null;
  play: ReturnType<typeof usePlay>;
  inst: { id: string };
  extraActions?: ReactNode;
}) {
  if (!error) return null;
  const offline = error.code === "offline" || error.code === "storage_unavailable";
  return (
    <ErrorNote
      error={error}
      instanceId={inst.id}
      onRetry={() => void play.run()}
      onDismiss={play.reset}
      actions={
        offline || extraActions ? (
          <>
            {offline ? (
              <Button size="sm" variant="primary" onClick={() => void play.run({ skipSync: true })}>
                Play from this computer anyway
              </Button>
            ) : null}
            {extraActions}
          </>
        ) : null
      }
    />
  );
}

/** Upload what is waiting now, even if an earlier failure put a back-off in place: the person asked. */
export function useUploadNow(inst: { id: string; name: string }, onTooLarge?: (message: string) => void) {
  const store = useStore();
  return useAction(async () => {
    try {
      const r = await store.runJob("instance.upload", { instance: inst.id, force: true });
      const o = describeUpload(r);
      store.toast(o.tone === "warn" ? "warn" : "success", o.text, inst.name);
      await store.refreshInstances();
    } catch (e) {
      const err = ApiError.from(e);
      if (isWorldTooLargeError(err, store.getState().storage?.kind)) {
        onTooLarge?.(err.message);
      }
      throw err;
    }
  });
}

/** A coloured tile with the pack's initials; the colour is stable per name. */
export function PackTile({ name }: { name: string }) {
  const words = name.replace(/[^\p{L}\p{N} ]/gu, " ").trim().split(/\s+/).filter(Boolean);
  const initials = (words.length > 1 ? words[0]![0]! + words[1]![0]! : (words[0] ?? "?").slice(0, 2)).toUpperCase();
  let hue = 0;
  for (const ch of name) hue = (hue * 31 + ch.codePointAt(0)!) % 360;
  return (
    <span className="pack-tile" aria-hidden="true" style={{ "--hue": hue } as React.CSSProperties}>
      {initials}
    </span>
  );
}

function accentWidth(phase: SyncPhase): number {
  switch (phase) {
    case "ready_on_other_devices":
    case "conflict":
    case "crash_pending":
    case "unavailable":
      return 100;
    case "cloud_published":
      return 82;
    case "cloud_ahead":
    case "restoring":
      return 70;
    case "upload_pending":
      return 52;
    case "local_snapshot_complete":
      return 34;
    default:
      return 18;
  }
}

export function InstanceCard({ inst }: { inst: InstanceStatus }) {
  const store = useStore();
  const storage = useAppState((s) => s.storage);
  const [dialog, setDialog] = useState<"conflict" | "crash" | "unknown" | "too_large" | null>(null);
  const [tooLargeDetail, setTooLargeDetail] = useState<string | null>(null);
  const openTooLarge = (detail?: string | null) => {
    setTooLargeDetail(detail ?? null);
    setDialog("too_large");
  };
  const jobs = useRunningJobs(inst.id);
  const sync = useSyncNow(inst, () => setDialog("conflict"), openTooLarge);
  const play = usePlay(inst);
  const upload = useUploadNow(inst, openTooLarge);
  const resetSync = useAction(async () => {
    await store.call("instances.disable", { instance: inst.id });
    await Promise.all([store.refreshInstances(), store.refreshDiscovered()]);
    store.toast("info", "Removed old sync link. Start syncing it again under your current cloud below.", inst.name);
  });
  const errorActions = (err: ApiError | null) => {
    if (!err) return null;
    if (err.code === "config" && err.message.includes("synced with a different storage")) {
      return (
        <Button size="sm" variant="primary" busy={resetSync.busy} onClick={() => void resetSync.run()}>
          Remove old sync link
        </Button>
      );
    }
    if (err.code === "quota_exceeded") {
      return (
        <Button size="sm" variant="primary" onClick={() => openTooLarge(err.message)}>
          Upload options…
        </Button>
      );
    }
    return null;
  };
  const lastErrorTooLarge = Boolean(
    inst.last_error &&
      (/our servers|server limit|too large/i.test(inst.last_error) ||
        (storage?.kind === "hosted" && /quota|full/i.test(inst.last_error))),
  );
  const info = phaseInfo(inst.phase);
  const busy = jobs.length > 0 || sync.busy || play.busy || upload.busy || resetSync.busy;
  const nonPreemptibleJobs = jobs.filter((j) => j.method !== "instance.reconcile" && j.method !== "launch.start");
  const playBlocked = nonPreemptibleJobs.length > 0 || sync.busy || upload.busy || resetSync.busy;
  const playing = jobs.find((j) => j.method === "launch.start");
  const playPhase = useAppState((s) => (playing ? s.progress[playing.id]?.phase : undefined));
  const playLabel =
    playPhase === "snapshot"
      ? "Saving…"
      : playPhase === "upload" || playPhase === "publish"
        ? "Uploading…"
        : "Playing…";
  const attention = inst.phase === "conflict" || inst.phase === "crash_pending" || inst.phase === "unavailable";

  return (
    <article className={`card instance-card ${attention ? "attention" : ""}`} aria-label={inst.name} data-phase={inst.phase}>
      <div className="row" style={{ alignItems: "center", gap: 10 }}>
        <PackTile name={inst.name} />
        <span className="spacer" />
        <Pill tone={info.tone}>{info.label}</Pill>
      </div>

      <div className="col" style={{ gap: 4 }}>
        <a className="instance-title" href={href({ name: "instance", id: inst.id, tab: null })}>
          {inst.name}
        </a>
        <div className="meta">
          {packLine(inst.pack)}
          <span className="sep">·</span>
          {worldsLine(inst.worlds)}
          <span className="sep">·</span>
          {formatBytes(inst.total_bytes)}
        </div>
      </div>

      <p className="meta">
        {info.summary}
        {inst.last_synced_ms ? (
          <>
            {" "}
            Last synced {formatRelative(inst.last_synced_ms)}
            {inst.last_synced_by ? ` from ${inst.last_synced_by}` : ""}.
          </>
        ) : null}
      </p>

      <Stepper phase={inst.phase} />
      {inst.unknown.length > 0 ? (
        <Banner
          tone="info"
          title="New mod data found"
          actions={
            <Button size="sm" variant="primary" onClick={() => setDialog("unknown")}>
              Review
            </Button>
          }
        >
          {plural(inst.unknown.length, "folder")} PackSync doesn't recognise yet, like <code>{inst.unknown[0]!.path}</code>.
          Choose what to sync to your other computers.
        </Banner>
      ) : null}
      {inst.pending_snapshots > 0 ? (
        <p className="meta" data-testid="pending">
          {plural(inst.pending_snapshots, "snapshot")} ({formatBytes(inst.pending_pack_bytes)}) waiting to upload.
        </p>
      ) : null}

      {(inst.phase === "upload_pending" || inst.phase === "local_snapshot_complete") && inst.last_error && !sync.error && !upload.error ? (
        <Banner
          tone="warn"
          title={lastErrorTooLarge ? "World couldn't be uploaded to our servers" : "The last upload did not finish"}
          actions={
            lastErrorTooLarge ? (
              <Button size="sm" variant="primary" onClick={() => openTooLarge(inst.last_error)}>
                Upload options…
              </Button>
            ) : undefined
          }
        >
          {sentence(inst.last_error)}
          {inst.next_retry_ms ? ` It will retry ${formatRelative(inst.next_retry_ms)}.` : ""}
        </Banner>
      ) : null}
      {inst.playing_elsewhere.length > 0 ? (
        <Banner tone="warn" title={`Possibly being played on ${inst.playing_elsewhere.join(", ")}`}>
          Playing on two computers at once leads to conflicts. Close it there first, or continue if that is old news.
        </Banner>
      ) : null}
      {inst.phase === "conflict" ? (
        <Banner tone="danger" title="Two versions need your decision" actions={<Button size="sm" variant="primary" onClick={() => setDialog("conflict")}>Choose a version…</Button>}>
          {inst.state_detail ?? "This computer and the cloud both changed."}
        </Banner>
      ) : null}
      {inst.phase === "crash_pending" ? (
        <Banner tone="danger" title="The last session did not end normally" actions={<Button size="sm" variant="primary" onClick={() => setDialog("crash")}>Review the crash save…</Button>}>
          {inst.state_detail ?? "PackSync saved what it found and is waiting for your decision."}
        </Banner>
      ) : null}
      {inst.phase === "unavailable" ? <Banner tone="danger" title="Folder not available">{inst.state_detail ?? inst.root}</Banner> : null}

      {jobs.map((j) => (
        <JobBar key={j.id} jobId={j.id} cancellable={j.method !== "launch.start"} />
      ))}
      {sync.error ? (
        <ErrorNote
          error={sync.error}
          instanceId={inst.id}
          onRetry={() => void sync.run()}
          onDismiss={sync.reset}
          onSignIn={() => navigate({ name: "settings" })}
          actions={errorActions(sync.error)}
        />
      ) : null}
      {upload.error ? (
        <ErrorNote
          error={upload.error}
          instanceId={inst.id}
          onRetry={() => void upload.run()}
          onDismiss={upload.reset}
          onSignIn={() => navigate({ name: "settings" })}
          actions={errorActions(upload.error)}
        />
      ) : null}
      <PlayError error={play.error} play={play} inst={inst} extraActions={errorActions(play.error)} />

      <div className="row wrap">
        <Button
          variant="primary"
          icon="play"
          busy={play.busy || Boolean(playing)}
          disabled={!canPlay(inst) || playBlocked || inst.phase === "conflict" || inst.phase === "crash_pending"}
          title={inst.phase === "conflict" ? "Resolve the conflict first" : inst.phase === "crash_pending" ? "Decide about the crash save first" : undefined}
          onClick={() => void play.run()}
        >
          {playing ? playLabel : "Play"}
        </Button>
        <Button icon="refresh" busy={sync.busy} disabled={busy || inst.state === "unavailable"} onClick={() => void sync.run()}>
          Sync now
        </Button>
        {inst.pending_snapshots > 0 ? (
          <Button icon="upload" busy={upload.busy} disabled={busy} onClick={() => void upload.run()}>
            Upload now
          </Button>
        ) : null}
        <a className="btn ghost" href={href({ name: "instance", id: inst.id, tab: null })}>
          Details
        </a>
      </div>

      <div className={`card-accent-bar ${info.tone === "neutral" ? "" : info.tone}`} aria-hidden="true">
        <span style={{ width: `${accentWidth(inst.phase)}%` }} />
      </div>

      {dialog === "conflict" ? <ConflictDialog instance={inst} onClose={() => setDialog(null)} /> : null}
      {dialog === "crash" ? <CrashDialog instance={inst} onClose={() => setDialog(null)} /> : null}
      {dialog === "unknown" ? <UnknownDialog inst={inst} onClose={() => setDialog(null)} /> : null}
      {dialog === "too_large" ? (
        <UploadTooLargeDialog instanceName={inst.name} detail={tooLargeDetail} onClose={() => setDialog(null)} />
      ) : null}
    </article>
  );
}
