import { useCallback, useEffect, useRef, useState } from "react";
import { useSessionStore } from "../store/sessionStore";
import {
  acknowledgeComposerDraft,
  adoptComposerDraft,
  adoptComposerDraftAck,
  loadComposerDraftRecord,
  reconcileComposerDraft,
} from "./composerDraft";
import {
  clearSubmittedCloudComposerDraft,
  cloudComposerDraftBaseRevision,
  cloudComposerDraftGet,
  cloudComposerDraftPut,
  type CloudDraftClearResult,
} from "./cloudComposerDraft";
import { cloudCreds, type CloudCreds } from "./cloudHistory";

export type ComposerDraftCloudStatus =
  | "local"
  | "loading"
  | "saving"
  | "saved"
  | "offline"
  | "conflict";

interface SyncConfig {
  creds: CloudCreds;
  owner: string;
  conversationId: string | null;
  generation: number;
}

const SAVE_DEBOUNCE_MS = 500;
const RETRY_INTERVAL_MS = 15_000;

export function useCloudComposerDraft({
  owner,
  conversationId,
  text,
  onHydrate,
}: {
  owner: string;
  conversationId: string | null;
  text: string;
  onHydrate: (text: string) => void;
}) {
  const auth = useSessionStore((state) => state.auth);
  const [status, setStatus] = useState<ComposerDraftCloudStatus>("local");
  const configRef = useRef<SyncConfig | null>(null);
  const generationRef = useRef(0);
  const discardedGenerationRef = useRef<number | null>(null);
  const readyRef = useRef(false);
  const desiredTextRef = useRef(text);
  const syncedTextRef = useRef("");
  const revRef = useRef(0);
  const inflightPromiseRef = useRef<Promise<void> | null>(null);
  const inflightGenerationRef = useRef<number | null>(null);
  const conflictPausedRef = useRef(false);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const onHydrateRef = useRef(onHydrate);
  onHydrateRef.current = onHydrate;

  /** Serialize the next pending text toward the cloud, compare-and-swap on the
   * last observed server revision. Never hard-loops: a conflict pauses writes
   * so this scope cannot silently overwrite another device's edit. */
  const syncLatest = useCallback((): Promise<void> => {
    const config = configRef.current;
    if (!config || !readyRef.current || conflictPausedRef.current) {
      return Promise.resolve();
    }
    if (inflightPromiseRef.current && inflightGenerationRef.current === config.generation) {
      return inflightPromiseRef.current;
    }
    let syncPromise: Promise<void> | null = null;
    syncPromise = (async () => {
      try {
        while (
          configRef.current?.generation === config.generation
          && desiredTextRef.current !== syncedTextRef.current
        ) {
          const sending = desiredTextRef.current;
          setStatus("saving");
          const result = await cloudComposerDraftPut(
            config.creds,
            config.conversationId,
            sending,
            revRef.current,
          );
          if (configRef.current?.generation !== config.generation) return;
          revRef.current = result.draft.rev;
          if (result.conflict) {
            if (result.draft.text === sending) {
              syncedTextRef.current = sending;
              acknowledgeComposerDraft(config.owner, config.conversationId, {
                rev: result.draft.rev,
                text: sending,
              });
              setStatus("saved");
              continue;
            }
            // The current revision changed after our read. Retrying against
            // that newer revision would silently overwrite another device's
            // edit. Keep the local text in its local draft record and pause
            // cloud writes for this mounted scope.
            conflictPausedRef.current = true;
            syncedTextRef.current = result.draft.text;
            setStatus("conflict");
            return;
          }
          conflictPausedRef.current = false;
          syncedTextRef.current = sending;
          acknowledgeComposerDraft(config.owner, config.conversationId, {
            rev: result.draft.rev,
            text: sending,
          });
          setStatus("saved");
        }
      } catch {
        if (configRef.current?.generation === config.generation) setStatus("offline");
      } finally {
        if (inflightPromiseRef.current === syncPromise) {
          inflightPromiseRef.current = null;
          inflightGenerationRef.current = null;
        }
      }
    })();
    inflightPromiseRef.current = syncPromise;
    inflightGenerationRef.current = config.generation;
    return syncPromise;
  }, []);

  useEffect(() => {
    generationRef.current += 1;
    const generation = generationRef.current;
    discardedGenerationRef.current = null;
    const creds = cloudCreds(auth);
    desiredTextRef.current = text;
    readyRef.current = false;
    conflictPausedRef.current = false;
    revRef.current = 0;
    syncedTextRef.current = "";
    if (timerRef.current) clearTimeout(timerRef.current);
    if (!creds) {
      configRef.current = null;
      setStatus("local");
      return;
    }
    const config = { creds, owner, conversationId, generation };
    configRef.current = config;
    setStatus("loading");
    let active = true;
    void cloudComposerDraftGet(creds, conversationId)
      .then((remote) => {
        if (!active || configRef.current?.generation !== generation) return;
        const local = loadComposerDraftRecord(owner, conversationId);
        // The base for the next write is always the server's current revision
        // (or 0 to recreate a row the service no longer has). It is independent
        // of who wins the text reconciliation.
        revRef.current = cloudComposerDraftBaseRevision(remote);
        syncedTextRef.current = remote?.text ?? "";
        if (discardedGenerationRef.current === generation) {
          desiredTextRef.current = "";
          readyRef.current = true;
          setStatus(syncedTextRef.current ? "saving" : "saved");
          if (syncedTextRef.current) void syncLatest();
          return;
        }
        const decision = reconcileComposerDraft(
          local,
          remote ? { text: remote.text, rev: remote.rev } : null,
        );
        switch (decision.outcome) {
          case "adopt":
            adoptComposerDraft(owner, conversationId, decision.text, decision.rev);
            desiredTextRef.current = decision.text;
            syncedTextRef.current = decision.text;
            onHydrate(decision.text);
            break;
          case "acknowledge":
            adoptComposerDraftAck(owner, conversationId, {
              rev: decision.rev,
              text: decision.text,
            });
            syncedTextRef.current = decision.text;
            break;
          case "conflict":
            desiredTextRef.current = local.text;
            conflictPausedRef.current = true;
            break;
          case "local":
            desiredTextRef.current = local.text;
            break;
        }
        readyRef.current = true;
        if (conflictPausedRef.current) {
          setStatus("conflict");
        } else if (desiredTextRef.current !== syncedTextRef.current) {
          setStatus("saving");
          void syncLatest();
        } else {
          setStatus("saved");
        }
      })
      .catch(() => {
        if (!active || configRef.current?.generation !== generation) return;
        readyRef.current = true;
        setStatus("offline");
      });
    return () => {
      active = false;
    };
  }, [auth, conversationId, onHydrate, owner, syncLatest]);

  useEffect(() => {
    const activeGeneration = configRef.current?.generation;
    if (
      activeGeneration !== undefined
      && discardedGenerationRef.current === activeGeneration
      && text
    ) {
      // `acceptSubmitted()` already made the desired cloud value empty, while
      // this effect is still seeing the previous render's non-empty prop. Do
      // not enqueue that stale render after the clear; the textarea's empty
      // render will arrive next and release the guard.
      return;
    }
    if (!text && discardedGenerationRef.current === activeGeneration) {
      discardedGenerationRef.current = null;
    }
    desiredTextRef.current = text;
    if (!readyRef.current || !configRef.current) return;
    if (text === syncedTextRef.current) {
      if (conflictPausedRef.current) {
        conflictPausedRef.current = false;
        adoptComposerDraftAck(owner, conversationId, {
          rev: revRef.current,
          text,
        });
      }
      setStatus("saved");
      return;
    }
    if (conflictPausedRef.current) {
      setStatus("conflict");
      return;
    }
    setStatus("saving");
    if (timerRef.current) clearTimeout(timerRef.current);
    timerRef.current = setTimeout(() => void syncLatest(), SAVE_DEBOUNCE_MS);
    return () => {
      if (timerRef.current) clearTimeout(timerRef.current);
    };
  }, [conversationId, owner, syncLatest, text]);

  useEffect(() => {
    const retry = () => {
      if (
        readyRef.current
        && !conflictPausedRef.current
        && desiredTextRef.current !== syncedTextRef.current
      ) {
        void syncLatest();
      }
    };
    const timer = window.setInterval(retry, RETRY_INTERVAL_MS);
    window.addEventListener("online", retry);
    window.addEventListener("blur", retry);
    return () => {
      window.clearInterval(timer);
      window.removeEventListener("online", retry);
      window.removeEventListener("blur", retry);
    };
  }, [syncLatest]);

  /** Settle pending writes, then conditionally remove only the submitted text.
   * A newer edit from another device is preserved and a repeatedly rejected
   * current revision is surfaced instead of entering a tight 409 loop. */
  const acceptSubmitted = useCallback(async (
    targetConversationId: string | null,
    submittedText: string,
  ): Promise<CloudDraftClearResult | null> => {
    desiredTextRef.current = "";
    if (timerRef.current) clearTimeout(timerRef.current);
    const config = configRef.current;
    if (config && config.conversationId === targetConversationId) {
      discardedGenerationRef.current = config.generation;
      if (readyRef.current) {
        setStatus("saving");
        await syncLatest();
      } else if (inflightPromiseRef.current) {
        await inflightPromiseRef.current;
      }
    }
    const creds = cloudCreds(useSessionStore.getState().auth);
    if (!creds) return null;
    const result = await clearSubmittedCloudComposerDraft(
      creds,
      targetConversationId,
      submittedText,
    );
    const active = configRef.current;
    if (active && active.conversationId === targetConversationId) {
      revRef.current = result.draft?.rev ?? 0;
      syncedTextRef.current = result.draft?.text ?? "";
      if (result.outcome === "preserved_newer") {
        // Submission consumed the visible local text. A different cloud value
        // may be a real edit from another device or stale residue from an older
        // send; the draft API cannot distinguish those cases. Never inject it
        // into the now-empty composer. Pause with the submitted local state as
        // the visible winner until the user explicitly chooses which copy to
        // keep.
        discardedGenerationRef.current = null;
        conflictPausedRef.current = true;
        desiredTextRef.current = "";
        setStatus("conflict");
      } else {
        conflictPausedRef.current = false;
        acknowledgeComposerDraft(active.owner, targetConversationId, {
          rev: result.draft?.rev ?? 0,
          text: result.draft?.text ?? "",
        });
        setStatus("saved");
      }
    }
    return result;
  }, [syncLatest]);

  /** The visible local draft is the explicit winner. Its next CAS uses the
   * server revision captured by the conflict, so a still-newer edit pauses
   * again instead of being overwritten silently. */
  const keepCurrentDraft = useCallback(() => {
    if (!configRef.current || !conflictPausedRef.current) return;
    discardedGenerationRef.current = null;
    conflictPausedRef.current = false;
    if (desiredTextRef.current === syncedTextRef.current) {
      setStatus("saved");
      return;
    }
    setStatus("saving");
    void syncLatest();
  }, [syncLatest]);

  /** The last server value captured by the conflict is the explicit winner.
   * It becomes both the visible local value and its acknowledged cloud base. */
  const useSyncedDraft = useCallback(() => {
    const config = configRef.current;
    if (!config || !conflictPausedRef.current) return;
    const syncedText = syncedTextRef.current;
    discardedGenerationRef.current = null;
    conflictPausedRef.current = false;
    desiredTextRef.current = syncedText;
    adoptComposerDraft(config.owner, config.conversationId, syncedText, revRef.current);
    onHydrateRef.current(syncedText);
    setStatus("saved");
  }, []);

  return { status, acceptSubmitted, keepCurrentDraft, useSyncedDraft };
}
