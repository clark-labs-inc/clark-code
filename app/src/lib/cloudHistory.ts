// Product-cloud storage for conversation history.
//
// The cloud database is the SOURCE OF TRUTH for chats: the list comes from
// `cloudList`, transcripts from `cloudGet`, and mutations use `scheduleCloudPut` /
// `cloudSetArchived` / `cloudDelete`. Native `CloudSyncEngine` owns revision
// monotonicity, bounded live throttling, coalescing, SQLite durability, retry
// scheduling, and conflict/delete fencing. The WebView stays a thin boundary.

import { invoke } from "@tauri-apps/api/core";
import { normalizeSnapshot, type Snapshot, type TranscriptPage } from "../core-bridge/types";
import { migratePlanningSnapshot, type ConversationMeta } from "./history";
import type { AuthSession } from "./auth";
import { codeKeyAccountBinding } from "./account";
import {
  metaFromDetail,
  metaFromSummary,
  type CloudDetail,
  type CloudSummary,
} from "./cloudHistoryTypes";
import { repositoryFingerprintForRoot } from "./repositoryKnowledge";
import {
  configureArtifactCloudCredentials,
  prepareArtifactCloudDurability,
  forgetArtifactCloudConversation,
  resetArtifactCloudSync,
  scheduleArtifactCloudSync,
  snapshotForArtifactCloud,
} from "./cloudArtifacts";

function isTauri(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export interface CloudCreds {
  /** Stable local partition key for account-bound client caches. */
  accountScope: string;
}

/** Non-secret cloud descriptor, or null outside a signed-in desktop host. */
export function cloudCreds(auth: AuthSession | null): CloudCreds | null {
  if (!isTauri()) return null;
  const accountScope = codeKeyAccountBinding(auth);
  if (!accountScope) return null;
  return { accountScope };
}

/** List the user's cloud conversations (metadata only). */
export async function cloudList(c: CloudCreds): Promise<ConversationMeta[]> {
  const epoch = cloudHistoryEpoch;
  const rows = await invoke<CloudSummary[] | null>("desktop_conv_list");
  if (epoch !== cloudHistoryEpoch || !sameCloudOwner(configuredCreds, c)) return [];
  return (rows ?? []).map(metaFromSummary);
}

/** Fetch one cloud conversation's snapshot, or null if absent. */
export async function cloudGet(c: CloudCreds, id: string): Promise<Snapshot | null> {
  const epoch = cloudHistoryEpoch;
  const detail = await invoke<CloudDetail | null>("desktop_conv_get", { id });
  if (epoch !== cloudHistoryEpoch || !sameCloudOwner(configuredCreds, c)) return null;
  // Durable cloud history can outlive the snapshot schema that produced it.
  // Normalize legacy planning rows before the snapshot crosses the native
  // `session_configure_cloud` boundary.
  const normalizedWire = detail?.snapshot ? normalizeSnapshot(detail.snapshot) : null;
  const providerOutputQuarantined = Boolean(
    detail?.snapshot
      && normalizedWire
      && (normalizedWire.timeline.length < detail.snapshot.timeline.length
        || Object.keys(normalizedWire.tool_calls).length
          < Object.keys(detail.snapshot.tool_calls).length
        || (detail.snapshot.model_context_checkpoint
          && !normalizedWire.model_context_checkpoint)),
  );
  const snapshot = normalizedWire ? migratePlanningSnapshot(normalizedWire) : null;
  if (detail && (detail.snapshotRecoveryRequired || providerOutputQuarantined) && snapshot) {
    const meta = metaFromDetail(detail);
    if (meta) {
      // Native recovery already wrote the terminal events to its durable outbox.
      // Publish the recovered projection so mobile stops seeing a stale running
      // state, or permanently scrub quarantined provider residue.
      scheduleCloudPut(c, meta, snapshot, "idle", detail.snapshotPendingMutationId);
    }
  }
  return snapshot;
}

/** Fetch at most eight immutable pages before an absolute timeline index. */
export async function cloudGetTranscriptPages(
  c: CloudCreds,
  id: string,
  beforeIndex: number,
  limit = 4,
): Promise<TranscriptPage[]> {
  const epoch = cloudHistoryEpoch;
  const pages = await invoke<TranscriptPage[]>("desktop_conv_transcript_pages", {
    id,
    beforeIndex,
    limit: Math.min(8, Math.max(1, limit)),
  });
  if (epoch !== cloudHistoryEpoch || !sameCloudOwner(configuredCreds, c)) return [];
  return pages;
}

const enqueueChains = new Map<string, Promise<void>>();
const deleting = new Set<string>();
const deleteGenerations = new Map<string, number>();
let cloudHistoryEpoch = 0;
let nextDeleteGeneration = 0;
let configuredCreds: CloudCreds | null = null;
let conflictHandler: ((conversationId: string) => void) | null = null;
let warningHandler: ((message: string) => void) | null = null;

function sameCreds(left: CloudCreds | null, right: CloudCreds | null): boolean {
  return left?.accountScope === right?.accountScope;
}

function sameCloudOwner(left: CloudCreds | null, right: CloudCreds | null): boolean {
  return Boolean(left && right && left.accountScope === right.accountScope);
}

/** Bind queued snapshot writes to the currently authenticated Desktop account.
 * Refreshes retain the queue; sign-out and account changes must call
 * `resetCloudHistory` first so no stale job can inherit another account's JWT. */
export function configureCloudHistoryCredentials(creds: CloudCreds | null): void {
  configuredCreds = creds ? { ...creds } : null;
  configureArtifactCloudCredentials(configuredCreds);
}

/** Stop all queued sync work at an account boundary. */
export function resetCloudHistory(): void {
  const wasActive = configuredCreds !== null || enqueueChains.size > 0;
  cloudHistoryEpoch += 1;
  configuredCreds = null;
  enqueueChains.clear();
  deleting.clear();
  deleteGenerations.clear();
  resetArtifactCloudSync();
  if (wasActive && isTauri()) {
    void invoke("desktop_conv_sync_reset").catch(() => {});
  }
}

/** Compatibility hook retained alongside native `cloud-conversation-conflict`. */
export function onCloudHistoryConflict(handler: (conversationId: string) => void): () => void {
  conflictHandler = handler;
  return () => {
    if (conflictHandler === handler) conflictHandler = null;
  };
}

/** Subscribe to client-side artifact sync warnings routed from `cloudArtifacts`. */
export function onCloudHistoryWarning(handler: (message: string) => void): () => void {
  warningHandler = handler;
  return () => {
    if (warningHandler === handler) warningHandler = null;
  };
}

/** Forward a snapshot update to native `CloudSyncEngine`. */
export function scheduleCloudPut(
  creds: CloudCreds,
  meta: ConversationMeta,
  snapshot: Snapshot,
  status: "running" | "idle" = "idle",
  pendingMutationId?: string,
  artifactsAlreadyScheduled = false,
): void {
  if (!sameCreds(configuredCreds, creds) || deleting.has(meta.id)) return;
  if (!artifactsAlreadyScheduled) {
    scheduleArtifactCloudSync(creds, meta.id, snapshot, () => {
      const current = configuredCreds;
      if (current) scheduleCloudPut(current, meta, snapshot, status, undefined, true);
    }, warningHandler ?? undefined, status === "idle");
  }
  const cloudSafeSnapshot = snapshotForArtifactCloud(meta.id, snapshot);
  const epoch = cloudHistoryEpoch;
  const previous = enqueueChains.get(meta.id) ?? Promise.resolve();
  const next = previous.catch(() => {}).then(async () => {
    if (epoch !== cloudHistoryEpoch || deleting.has(meta.id) || !sameCloudOwner(configuredCreds, creds)) {
      return;
    }
    const repositoryFingerprint = meta.project
      ? await repositoryFingerprintForRoot(meta.project, creds.accountScope)
      : null;
    if (epoch !== cloudHistoryEpoch || deleting.has(meta.id) || !sameCloudOwner(configuredCreds, creds)) {
      return;
    }
    await invoke("desktop_conv_sync_enqueue", {
      request: {
        id: meta.id,
        title: meta.title,
        provider: meta.provider,
        project: meta.project ?? null,
        repositoryFingerprint,
        remoteHost: meta.remoteHost ?? null,
        mode: meta.mode ?? null,
        titleLocked: meta.titleLocked ?? false,
        specialistContext: meta.specialist ?? null,
        fallbackRev: meta.rev ?? null,
        status,
        mutationId: pendingMutationId ?? null,
        snapshot: cloudSafeSnapshot,
      },
    });
  }).catch((error) => {
    if (epoch === cloudHistoryEpoch && !deleting.has(meta.id)) {
      warningHandler?.(`This conversation could not sync: ${String(error)}`);
    }
  });
  enqueueChains.set(meta.id, next);
  void next.finally(() => {
    if (enqueueChains.get(meta.id) === next) enqueueChains.delete(meta.id);
  });
}

/** Wait until every queued snapshot and artifact has crossed the native
 * durable boundary. */
export async function prepareCloudDurability(timeoutMs = 5000): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  if (!(await prepareArtifactCloudDurability(timeoutMs))) return false;
  const pendingEnqueues = [...enqueueChains.values()];
  if (pendingEnqueues.length > 0) {
    const remainingForEnqueue = deadline - Date.now();
    if (remainingForEnqueue <= 0) return false;
    let settled = false;
    await Promise.race([
      Promise.allSettled(pendingEnqueues).then(() => { settled = true; }),
      new Promise<void>((resolve) => setTimeout(resolve, remainingForEnqueue)),
    ]);
    if (!settled) return false;
  }
  const remaining = Math.max(1, deadline - Date.now());
  return invoke<boolean>("desktop_conv_sync_flush", { timeoutMs: remaining });
}

/** Delete a conversation from the cloud. Native `desktop_conv_delete` waits for
 * any in-flight PUT under `CloudSyncEngine` before issuing cloud DELETE. */
export async function cloudDelete(c: CloudCreds, id: string): Promise<void> {
  if (!sameCreds(configuredCreds, c)) return;
  const epoch = cloudHistoryEpoch;
  const generation = ++nextDeleteGeneration;
  deleting.add(id);
  forgetArtifactCloudConversation(id);
  deleteGenerations.set(id, generation);
  try {
    await enqueueChains.get(id)?.catch(() => {});
    const creds = configuredCreds;
    if (epoch !== cloudHistoryEpoch || !creds) return;
    await invoke("desktop_conv_delete", { id });
  } finally {
    if (deleteGenerations.get(id) === generation) {
      deleteGenerations.delete(id);
      deleting.delete(id);
    }
  }
}

export { cloudSetArchived, cloudShare, cloudUnshare } from "./cloudHistoryMutations";
