import {
  type SessionState,
  type ClientResponse,
  type ConversationMeta,
  type NewProjectTarget,
  type Session,
  type SessionGet,
  type SessionOptions,
  type SkillReferenceBlock,
  type SessionSet,
  MAX_ATTACHMENT_BYTES,
  LOCAL_ATTACHMENT_KINDS,
  attachmentKind,
  bindCloudTrajectory,
  cloudCreds,
  cloudShare,
  cloudUnshare,
  codeKeyAccountBinding,
  copyText,
  deriveTitle,
  effectiveApprovalPolicy,
  effectiveCollaborationMode,
  effectiveModelSettings,
  emptySnapshot,
  epochStale,
  fileToAttachment,
  isBusy,
  liveSessions,
  localConnectConfig,
  newLiveEntry,
  nextApprovalPolicy,
  nextSessionEpoch,
  normalizeCodingModel,
  normalizeReasoningEffort,
  notify,
  pickAllowOption,
  pickFolder,
  remoteTarget,
  resetFanOut,
  restorePendingAttachments,
  restoreQueuedAfterDispatchFailure,
  revokeAttachmentPreviews,
  saveApprovalPolicy,
  saveApprovalPolicies,
  saveChatModels,
  saveCollaborationMode,
  saveCollaborationModes,
  saveLocalSettings,
  saveOutputStyle,
  sessionEpoch,
  scheduleCloudPut,
  snapshotBeforeTimelineItem,
  snapshotCache,
  toUpload,
  wouldAutoApprove,
} from "./sessionStore.runtime";
import { activeSpecialistContext } from "./specialistStore";
import { specialistModelSettings } from "../lib/specialistModel";
import {
} from "../lib/specialists";
import { authAccountMatches } from "../lib/account";
import { setCodeRemotePreferences } from "../lib/mobileRemote";
import { saveApprovalPolicyUpdatedAt } from "../lib/permissions";
import { mergedOf } from "./sessionStore.runtime";
import type { ResumeTranscript } from "../core-bridge/types";
import { isQuickChatProject, projectDisplayName } from "../lib/projectSidebar";
import { quickChatModelSettings } from "../lib/localAgent";
import {
  loadSshHosts,
  saveSshHosts,
  hostReady,
  type SshHost,
} from "../lib/sshHosts";

const RAPID_DUPLICATE_WINDOW_MS = 750;
const modelReconfigureChains = new Map<string, Promise<void>>();
let sideQuestionToken = 0;

function isExplicitStopCommand(text: string): boolean {
  return /^(?:\/stop|stop|cancel|abort)[.!]?$/i.test(text.trim());
}

function queueModelReconfigure(
  id: string,
  task: () => Promise<void>,
): Promise<void> {
  const previous = modelReconfigureChains.get(id) ?? Promise.resolve();
  const entry = liveSessions.get(id);
  if (entry) entry.reconfiguring = true;

  let tracked: Promise<void>;
  tracked = previous
    .catch(() => undefined)
    .then(task)
    .finally(() => {
      if (modelReconfigureChains.get(id) !== tracked) return;
      modelReconfigureChains.delete(id);
      if (entry && liveSessions.get(id) === entry) entry.reconfiguring = false;
    });
  modelReconfigureChains.set(id, tracked);
  return tracked;
}

function drainQueuedPromptAfterReconfigure(
  id: string,
  bridge: NonNullable<SessionState["bridge"]>,
  get: SessionGet,
  set: SessionSet,
): void {
  const entry = liveSessions.get(id);
  if (
    !entry ||
    entry.reconfiguring ||
    entry.dispatching ||
    isBusy(entry.live) ||
    entry.live.pending_permission ||
    entry.queued.length === 0
  ) return;

  const [next, ...rest] = entry.queued;
  entry.dispatching = true;
  entry.queued = rest;
  if (get().session?.id === id) set({ queued: rest });
  void bridge
    .prompt(id, [{ type: "text", text: next.text }, ...next.skills], next.uploads)
    .catch((error) => {
      entry.dispatching = false;
      restoreQueuedAfterDispatchFailure(entry, next);
      if (get().session?.id === id) {
        set((state) => ({
          error: String(error),
          queued: entry.queued,
          // Same as `send`: a rejected invoke can leave the host's transient
          // `starting` flag set, so retire it here too.
          snapshot: state.snapshot.starting === true
            ? { ...state.snapshot, starting: false }
            : state.snapshot,
        }));
      }
    });
}

type InteractionActions = Pick<
  SessionState,
  | "updateModelSettings"
  | "setComposerPrefill"
  | "shareConversation"
  | "unshareConversation"
  | "addFiles"
  | "removeAttachment"
  | "resendFrom"
  | "compactConversation"
  | "send"
  | "continueProviderIncident"
  | "steerQueued"
  | "removeQueued"
  | "setApprovalPolicy"
  | "setConversationApprovalPolicy"
  | "setDefaultApprovalPolicy"
  | "cycleApprovalPolicy"
  | "setCollaborationMode"
  | "decidePlan"
  | "setOutputStyle"
  | "clearGoal"
  | "toggleTerminal"
  | "setTerminalOpen"
  | "openProjectTerminal"
  | "startNewProject"
  | "setMcpOpen"
  | "setSshOpen"
  | "setNewProjectOpen"
  | "setSettingsOpen"
  | "setPaletteOpen"
  | "togglePalette"
  | "toggleSidebar"
  | "setSidebarCollapsed"
  | "cancelActive"
  | "resolvePermission"
  | "askSideQuestion"
  | "dismissSideQuestion"
>;

export function createInteractionActions(set: SessionSet, get: SessionGet): InteractionActions {
  return {
  updateModelSettings: async ({ model, reasoningEffort }) => {
    const { session, chatModels, localSettings, auth, snapshot } = get();
    if (session?.provider === "specialist" || activeSpecialistContext()) return;
    const id = session?.id;
    const liveEntry = id ? liveSessions.get(id) : undefined;
    if (
      id &&
      session?.provider === "local" &&
      (
        isBusy(snapshot) ||
        (liveEntry ? isBusy(liveEntry.live) : false) ||
        liveEntry?.starting ||
        liveEntry?.dispatching
      )
    ) {
      get().flashNotice("Finish the current run before changing models.");
      return;
    }
    if (
      id
      && session?.provider === "local"
      && isQuickChatProject(get().activeProjectRoot ?? undefined, id)
    ) {
      const quickChatSettings = quickChatModelSettings(localSettings);
      const nextChatModels = {
        ...chatModels,
        [id]: {
          model: quickChatSettings.model,
          reasoningEffort: quickChatSettings.reasoningEffort,
        },
      };
      saveChatModels(nextChatModels, codeKeyAccountBinding(auth));
      set({ chatModels: nextChatModels });
      return;
    }

    // Resolve the new effective values for the target. When a chat is open,
    // the change scopes to THAT chat: start from its current effective values
    // (or the global default) and apply the patch. Other chats are untouched.
    // With no open chat (the start screen), edit the global default instead.
    let nextChatModels = chatModels;
    let effectiveModel: string;
    let effectiveEffort: string;
    let nextLocal = localSettings;

    if (id) {
      const ov = chatModels[id] ?? {
        model: localSettings.model,
        reasoningEffort: localSettings.reasoningEffort,
      };
      effectiveModel = normalizeCodingModel(model !== undefined ? model : ov.model);
      effectiveEffort = normalizeReasoningEffort(
        effectiveModel,
        reasoningEffort !== undefined ? reasoningEffort : ov.reasoningEffort,
      );
      nextChatModels = {
        ...chatModels,
        [id]: { model: effectiveModel, reasoningEffort: effectiveEffort },
      };
      saveChatModels(nextChatModels, codeKeyAccountBinding(get().auth));
      set({ chatModels: nextChatModels });
    } else {
      const nextModel = normalizeCodingModel(model !== undefined ? model : localSettings.model);
      nextLocal = {
        ...localSettings,
        model: nextModel,
        reasoningEffort: normalizeReasoningEffort(
          nextModel,
          reasoningEffort !== undefined ? reasoningEffort : localSettings.reasoningEffort,
        ),
      };
      effectiveModel = nextLocal.model;
      effectiveEffort = nextLocal.reasoningEffort;
      saveLocalSettings(nextLocal, codeKeyAccountBinding(get().auth));
      set({ localSettings: nextLocal });
    }

    // Hot-swap the live provider's LLM. `reconfigure` re-runs connect on the
    // EXISTING instance, so the model-visible transcript survives and the next
    // turn continues with full context on the new model.
    const { bridge, activeRemote } = get();
    if (!bridge?.reconfigure || !session || session.provider !== "local") return;
    // Build the connect config from the chat's EFFECTIVE settings so a remote
    // root + per-chat model both survive the hot-swap.
    const effSettings = { ...nextLocal, model: effectiveModel, reasoningEffort: effectiveEffort };
    try {
      const config = activeRemote
        ? localConnectConfig(
          effSettings,
          remoteTarget(activeRemote),
          activeSpecialistContext()?.kind,
          codeKeyAccountBinding(get().auth),
          specialistModelSettings(activeSpecialistContext()) ?? undefined,
        )
        : localConnectConfig(
          effSettings,
          undefined,
          activeSpecialistContext()?.kind,
          codeKeyAccountBinding(get().auth),
          specialistModelSettings(activeSpecialistContext()) ?? undefined,
        );
      await queueModelReconfigure(session.id, () => bridge.reconfigure!(session.id, config));
      drainQueuedPromptAfterReconfigure(session.id, bridge, get, set);
    } catch (e) {
      if (!authAccountMatches(auth, get().auth)) return;
      const message = String(e);
      if (message.toLowerCase().includes("tool registry is still in use")) {
        get().flashNotice("Finish the current run before changing models.");
      } else {
        set({ error: `Model switch failed: ${message}` });
      }
    }
  },

  setComposerPrefill: (text, timelineIndex) =>
    set({ composerPrefill: text === null ? null : { text, timelineIndex } }),

  shareConversation: async () => {
    const { session, auth } = get();
    const id = session?.id;
    const creds = cloudCreds(auth);
    if (!id) return;
    if (!creds) {
      set({ error: "Sign in to share — links serve the cloud copy of the conversation." });
      return;
    }
    try {
      const url = await cloudShare(creds, id);
      if (!authAccountMatches(auth, get().auth)) return;
      const copied = await copyText(url);
      if (!authAccountMatches(auth, get().auth)) return;
      get().flashNotice(
        copied ? "Share link copied — anyone with it can view this chat." : "Sharing on — link ready to copy.",
      );
      void notify("Share link copied", "Anyone with the link can view this conversation.");
    } catch (e) {
      if (!authAccountMatches(auth, get().auth)) return;
      set({ error: `Sharing failed: ${String(e)}` });
    }
  },

  unshareConversation: async () => {
    const { session, auth } = get();
    const id = session?.id;
    const creds = cloudCreds(auth);
    if (!id || !creds) return;
    try {
      await cloudUnshare(creds, id);
      if (!authAccountMatches(auth, get().auth)) return;
      get().flashNotice("Sharing stopped — the public link no longer works.");
      void notify("Sharing stopped", "The public link no longer works.");
    } catch (e) {
      if (!authAccountMatches(auth, get().auth)) return;
      set({ error: `Stopping the share failed: ${String(e)}` });
    }
  },

  addFiles: async (files) => {
    const state = get();
    const requestAuth = state.auth;
    const requestEpoch = sessionEpoch;
    const providerId = state.session?.provider ?? state.activeProvider ?? "local";
    const providerCapabilities = state.session?.capabilities
      ?? state.providers.find((provider) => provider.id === providerId)?.capabilities;
    const supportedKinds = new Set(
      providerCapabilities?.attachment_kinds
      ?? (providerId === "local" ? LOCAL_ATTACHMENT_KINDS : []),
    );
    const supported = files.filter((file) => supportedKinds.has(attachmentKind(file.name, file.type)));
    const unsupported = files.length - supported.length;
    const incoming = supported.filter((file) => file.size <= MAX_ATTACHMENT_BYTES);
    const tooBig = supported.length - incoming.length;
    if (unsupported > 0) {
      set({ error: `${unsupported} file(s) skipped — this provider cannot ingest that attachment type.` });
    }
    if (tooBig > 0) {
      set({ error: `${tooBig} file(s) skipped — over ${MAX_ATTACHMENT_BYTES / 1024 / 1024}MB.` });
    }
    const prepared = await Promise.all(incoming.map(fileToAttachment));
    if (epochStale(requestEpoch) || !authAccountMatches(requestAuth, get().auth)) {
      for (const attachment of prepared) {
        if (attachment.previewUrl) URL.revokeObjectURL(attachment.previewUrl);
      }
      return;
    }
    set((s) => ({ attachments: [...s.attachments, ...prepared] }));
  },

  removeAttachment: (id) => {
    const a = get().attachments.find((x) => x.id === id);
    if (a?.previewUrl) URL.revokeObjectURL(a.previewUrl);
    set((s) => ({ attachments: s.attachments.filter((x) => x.id !== id) }));
  },

  resendFrom: async (timelineIndex, text, skills = []) => {
    let state = get();
    const { bridge, session, snapshot } = state;
    if (!bridge || !session) return null;
    if (state.updateWaiting || state.updateApplying) {
      get().flashNotice("Clark Code is finishing active work before updating; edit after it relaunches.");
      return null;
    }
    const rejectEdit = (error: string) =>
      set({ error, composerPrefill: { text, timelineIndex } });
    if (session.provider !== "local") {
      rejectEdit("Editing earlier turns is currently available in Clark Code only.");
      return null;
    }
    if (!text.trim() && state.attachments.length === 0) return null;
    if (isBusy(snapshot)) {
      rejectEdit("Stop the current run before editing an earlier message.");
      return null;
    }
    const target = snapshot.timeline[timelineIndex];
    if (target?.item !== "message" || target.role !== "user") {
      rejectEdit("That message changed before it could be edited. Try again.");
      return null;
    }
    const checkpoint = snapshot.model_context_checkpoint;
    const absoluteIndex = (snapshot.timeline_offset ?? 0) + timelineIndex;
    if ((snapshot.timeline_offset ?? 0) > 0 && (!checkpoint || absoluteIndex < checkpoint.timeline_index)) {
      rejectEdit("This earlier turn is outside the retained model context and cannot be edited here.");
      return null;
    }
    const previousEntry = liveSessions.get(session.id);
    if (!previousEntry) {
      rejectEdit("This conversation is no longer live. Reopen it and try again.");
      return null;
    }
    const requestAuth = state.auth;
    const operationEpoch = nextSessionEpoch();

    await get().ensureCodeKey();
    if (
      epochStale(operationEpoch)
      || !authAccountMatches(requestAuth, get().auth)
      || liveSessions.get(session.id) !== previousEntry
    ) return null;
    state = get();
    const projectRoot = previousEntry.projectRoot || state.activeProjectRoot;
    if (!projectRoot) {
      rejectEdit("This conversation has no project folder to resume from.");
      return null;
    }

    const prefix = snapshotBeforeTimelineItem(snapshot, timelineIndex);
    const historyPrefix = prefix.timeline.length > 0 ? prefix : null;
    let resume: ResumeTranscript | null;
    try {
      resume = await bridge.resumeTranscript(prefix);
    } catch (error) {
      rejectEdit(`Could not prepare the earlier conversation: ${String(error)}`);
      return null;
    }
    if (
      epochStale(operationEpoch)
      || !authAccountMatches(requestAuth, get().auth)
      || liveSessions.get(session.id) !== previousEntry
    ) return null;
    const effective = effectiveModelSettings(state.localSettings, state.chatModels, session.id);
    const settings = { ...state.localSettings, ...effective, cwd: projectRoot };
    const previousMeta = state.conversations.find((conversation) => conversation.id === session.id);
    const config = previousEntry.remote
      ? localConnectConfig(
        settings,
        remoteTarget(previousEntry.remote),
        previousMeta?.specialist?.kind,
        codeKeyAccountBinding(state.auth),
        specialistModelSettings(previousMeta?.specialist) ?? undefined,
      )
      : localConnectConfig(
        settings,
        undefined,
        previousMeta?.specialist?.kind,
        codeKeyAccountBinding(state.auth),
        specialistModelSettings(previousMeta?.specialist) ?? undefined,
      );
    const sessionApprovalPolicy = effectiveApprovalPolicy(
      state.approvalPolicy,
      state.approvalPolicies,
      session.id,
    );
    const options: SessionOptions = {
      cwd: projectRoot,
      mode: sessionApprovalPolicy,
      collaboration_mode: effectiveCollaborationMode(
        state.collaborationMode,
        state.collaborationModes,
        session.id,
      ),
      ...(resume ? { resume } : {}),
    };
    const submittedAttachments = state.attachments;
    const uploads = submittedAttachments.map(toUpload);
    const meta: ConversationMeta = previousMeta ?? {
      id: session.id,
      title: deriveTitle(snapshot),
      provider: "local",
      project: projectRoot,
      remoteHost: previousEntry.remoteHost ?? undefined,
      mode: session.mode,
      createdAt: Date.now(),
      updatedAt: Date.now(),
    };

    let detached = false;
    let replaced = false;
    let ready = false;
    let opened: Session | null = null;
    set({ connecting: true, error: null });
    try {
      // Ignore the clean snapshot emitted while the replacement session is
      // registered. Otherwise it can be routed into the old live entry and
      // briefly restore the abandoned branch before this function swaps it.
      liveSessions.delete(session.id);
      detached = true;
      opened = await bridge.openSession("local", config, {
        kind: "new",
        options,
        bindId: session.id,
      });
      replaced = true;
      if (epochStale(operationEpoch) || !authAccountMatches(requestAuth, get().auth)) {
        void bridge.closeSession?.(opened.id);
        return null;
      }
      await bindCloudTrajectory(bridge, opened, meta, state.auth, {
        resumed: true,
        editedFromTimelineIndex: timelineIndex,
        projectMode: previousEntry.remote ? "remote" : "local",
        model: previousMeta?.specialist
          ? specialistModelSettings(previousMeta.specialist)?.model
          : effective.model,
        reasoningEffort: previousMeta?.specialist
          ? specialistModelSettings(previousMeta.specialist)?.reasoningEffort
          : effective.reasoningEffort,
        approvalPolicy: sessionApprovalPolicy,
        outputStyle: state.outputStyle,
      }, prefix);
      if (epochStale(operationEpoch) || !authAccountMatches(requestAuth, get().auth)) {
        void bridge.closeSession?.(opened.id);
        return null;
      }

      const nextEntry = newLiveEntry(opened, {
        historyPrefix,
        remote: previousEntry.remote,
        remoteHost: previousEntry.remoteHost,
        projectRoot,
      });
      liveSessions.set(session.id, nextEntry);
      snapshotCache.set(session.id, prefix);
      resetFanOut();
      set({
        session: opened,
        snapshot: prefix,
        historyPrefix,
        attachments: [],
        queued: [],
        connecting: false,
        runningIds: get().runningIds.filter((id) => id !== session.id),
        dismissedFailedRuns: [],
      });

      const creds = cloudCreds(state.auth);
      if (creds) scheduleCloudPut(creds, meta, prefix, "idle");
      ready = true;
      nextEntry.starting = true;
      try {
        const receipt = await bridge.prompt(
          session.id,
          [{ type: "text", text }, ...skills],
          uploads,
        );
        revokeAttachmentPreviews(submittedAttachments);
        return receipt;
      } finally {
        nextEntry.starting = false;
      }
    } catch (error) {
      if (epochStale(operationEpoch) || !authAccountMatches(requestAuth, get().auth)) {
        if (ready) revokeAttachmentPreviews(submittedAttachments);
        if (opened) void bridge.closeSession?.(opened.id);
        return null;
      }
      if (ready) {
        set((current) => ({
          error: String(error),
          connecting: false,
          composerPrefill: { text, timelineIndex },
          attachments: restorePendingAttachments(
            submittedAttachments,
            current.attachments,
          ),
        }));
        return null;
      }
      if (detached && !replaced) liveSessions.set(session.id, previousEntry);
      if (replaced) {
        liveSessions.delete(session.id);
        if (opened) void bridge.closeSession?.(opened.id);
        set({
          session: null,
          snapshot: emptySnapshot(),
          historyPrefix: null,
          activeRemote: null,
          activeRemoteHost: null,
          activeProjectRoot: null,
        });
      }
      set({
        error: String(error),
        connecting: false,
        composerPrefill: { text, timelineIndex },
      });
      return null;
    }
  },

  compactConversation: async () => {
    const { attachments, auth, bridge, session, snapshot } = get();
    if (!bridge || !session) return;
    if (session.provider !== "local" || !bridge.compact) {
      get().flashNotice("Context compaction is available only in Clark Code conversations.");
      return;
    }
    if (attachments.length > 0) {
      get().flashNotice("Remove attachments before compacting this conversation.");
      return;
    }
    if (isBusy(snapshot)) {
      get().flashNotice("Wait for the agent to finish before compacting this conversation.");
      return;
    }
    try {
      await bridge.compact(session.id);
    } catch (error) {
      if (!authAccountMatches(auth, get().auth) || get().session?.id !== session.id) return;
      set({ error: String(error) });
    }
  },

  send: async (text, skills: SkillReferenceBlock[] = []) => {
    const { auth, bridge, session, attachments, snapshot } = get();
    if (!bridge || !session) return { kind: "not_sent" };
    if (get().updateWaiting || get().updateApplying) {
      get().flashNotice("Clark Code is finishing active work before updating; send after it relaunches.");
      return { kind: "not_sent" };
    }
    if (!text.trim() && attachments.length === 0 && skills.length === 0) {
      return { kind: "not_sent" };
    }
    const entry = liveSessions.get(session.id);
    if (get().unavailableConversation?.id === session.id) {
      set({ error: "Reconnect this conversation before sending a message." });
      return { kind: "not_sent" };
    }
    const normalizedText = text.trim();
    const activeRunId = Object.values(snapshot.runs).find(
      (run) => run.status === "running" || run.status === "queued",
    )?.id;
    if (
      activeRunId &&
      attachments.length === 0 &&
      skills.length === 0 &&
      isExplicitStopCommand(normalizedText)
    ) {
      set({ error: null });
      try {
        await bridge.cancel(session.id, activeRunId);
        return { kind: "cancelled" };
      } catch (error) {
        set({ error: `Stopping the agent failed: ${String(error)}` });
        return { kind: "not_sent" };
      }
    }
    const rapidDuplicate =
      entry &&
      entry.lastSubmittedText === normalizedText &&
      Date.now() - entry.lastSubmittedAt < RAPID_DUPLICATE_WINDOW_MS;
    const duplicateStillStarting =
      entry?.starting === true && entry.lastSubmittedText === normalizedText;
    if (rapidDuplicate || duplicateStillStarting) return { kind: "not_sent" };
    if (entry) {
      entry.lastSubmittedText = normalizedText;
      entry.lastSubmittedAt = Date.now();
    }
    const uploads = attachments.map(toUpload);
    set({ attachments: [], error: null });
    // A run is active in THIS conversation: queue by default. The queue drains
    // in order after each run settles, so a follow-up never changes the work
    // already in progress unless the user explicitly chooses "Steer" on it.
    if (
      isBusy(snapshot) ||
      entry?.starting ||
      entry?.dispatching ||
      entry?.reconfiguring
    ) {
      const queuedMessage = { id: crypto.randomUUID(), text, uploads, skills };
      if (entry) entry.queued = [...entry.queued, queuedMessage];
      set((s) => ({ queued: [...s.queued, queuedMessage] }));
      revokeAttachmentPreviews(attachments);
      return { kind: "queued", queueId: queuedMessage.id };
    }
    const optimisticRun = text.trim() ? `optimistic-user-${crypto.randomUUID()}` : null;
    if (optimisticRun) {
      set((state) => ({
        snapshot: {
          ...state.snapshot,
          timeline: [
            ...state.snapshot.timeline,
            {
              item: "message",
              run: optimisticRun,
              role: "user",
              blocks: [{ type: "text", text }],
            },
          ],
        },
      }));
    }
    try {
      if (entry) entry.starting = true;
      try {
        const receipt = await bridge.prompt(
          session.id,
          [{ type: "text", text }, ...skills],
          uploads,
        );
        revokeAttachmentPreviews(attachments);
        return { kind: "started", receipt };
      } finally {
        if (entry) entry.starting = false;
      }
    } catch (e) {
      if (entry && entry.lastSubmittedText === normalizedText) {
        entry.lastSubmittedText = null;
        entry.lastSubmittedAt = 0;
      }
      // Surface the failure instead of silently doing nothing.
      if (!authAccountMatches(auth, get().auth) || get().session?.id !== session.id) {
        revokeAttachmentPreviews(attachments);
        return { kind: "not_sent" };
      }
      set((state) => ({
        error: String(e),
        composerPrefill: { text },
        attachments: restorePendingAttachments(attachments, state.attachments),
        snapshot: {
          ...state.snapshot,
          // A rejected invoke can leave the transient `starting` flag set if
          // the host's own rejection clear (or RunStarted) never landed here;
          // retire it so the activity row doesn't stay animated under the error.
          starting: state.snapshot.starting === true ? false : state.snapshot.starting,
          timeline: state.snapshot.timeline.filter(
            (item) => !optimisticRun || !(item.item === "message" && item.run === optimisticRun),
          ),
        },
      }));
      return { kind: "not_sent" };
    }
  },

  continueProviderIncident: async (incidentId) => {
    const { snapshot } = get();
    const incident = snapshot.provider_incidents[incidentId];
    const incidentIndex = snapshot.timeline.findIndex(
      (item) => item.item === "provider_incident" && item.id === incidentId,
    );
    if (!incident || incidentIndex < 0 || incidentIndex !== snapshot.timeline.length - 1) {
      set({ error: "That provider incident is no longer the latest saved recovery point." });
      return;
    }
    if (incident.status !== "failed" && incident.status !== "interrupted") return;
    if (isBusy(snapshot)) {
      set({ error: "Wait for the active run to finish before continuing saved progress." });
      return;
    }
    const { bridge, session } = get();
    if (bridge?.resumeSavedProgress && session) {
      try {
        await bridge.resumeSavedProgress(session.id);
      } catch (error) {
        set({ error: String(error) });
      }
      return;
    }
    await get().send(
      "Continue from the saved progress. Re-read current state, do not repeat completed writes, "
      + "and finish the task.",
    );
  },

  steerQueued: async (id) => {
    const { auth, bridge, session, queued, snapshot } = get();
    const message = queued.find((candidate) => candidate.id === id);
    if (!bridge || !session || session.provider !== "local" || !message) return;
    if (message.uploads.length > 0 || message.skills.length > 0) {
      get().flashNotice("Messages with attachments or skills stay queued until the agent finishes.");
      return;
    }
    if (!isBusy(snapshot)) return;
    const activeRunId = Object.values(snapshot.runs).find(
      (run) => run.status === "running" || run.status === "queued",
    )?.id;
    if (!activeRunId) return;
    const stopping = Boolean(activeRunId && isExplicitStopCommand(message.text));
    try {
      // Steering is an explicit redirect: stop the current run and leave this
      // message in the ordinary follow-up queue. The existing idle-snapshot
      // drain sends it exactly once after cancellation settles. Keeping one
      // queue avoids the old hidden handoff where the UI removed a message
      // before the provider had actually consumed it between tool batches.
      await bridge.cancel(session.id, activeRunId);
      if (!authAccountMatches(auth, get().auth) || get().session?.id !== session.id) return;
      if (stopping) {
        get().removeQueued(id);
      } else {
        get().flashNotice("Stopping current work; your message will send next.");
      }
    } catch (error) {
      // Keep the message safely queued. If the run settled before cancellation,
      // the normal idle-snapshot drain will still send it next.
      if (authAccountMatches(auth, get().auth) && get().session?.id === session.id) {
        if (stopping) {
          set({ error: `Stopping the agent failed: ${String(error)}` });
        } else {
          get().flashNotice("Could not stop the current work; your message remains queued.");
        }
      }
    }
  },

  removeQueued: (id) => {
    const session = get().session;
    const entry = session ? liveSessions.get(session.id) : undefined;
    if (entry) entry.queued = entry.queued.filter((q) => q.id !== id);
    set((s) => ({ queued: s.queued.filter((q) => q.id !== id) }));
  },

  setConversationApprovalPolicy: async (conversationId, mode) => {
    const { auth, bridge, session, approvalPolicies, conversations } = get();
    const accountScope = codeKeyAccountBinding(auth);
    const nextPolicies = { ...approvalPolicies, [conversationId]: mode };
    saveApprovalPolicies(nextPolicies, accountScope);

    const entry = liveSessions.get(conversationId);
    if (entry && entry.session.provider === "local") {
      entry.session = { ...entry.session, mode };
    }
    const isFocusedLocal = session?.id === conversationId && session.provider === "local";
    const nextConversations = conversations.some((c) => c.id === conversationId)
      ? conversations.map((c) => (c.id === conversationId ? { ...c, mode } : c))
      : conversations;
    set({
      approvalPolicies: nextPolicies,
      conversations: nextConversations,
      ...(isFocusedLocal && session ? { session: { ...session, mode } } : {}),
    });

    const isLocalLive = entry ? entry.session.provider === "local" : isFocusedLocal;
    if (isLocalLive && bridge?.setMode) {
      await bridge.setMode(conversationId, mode).catch((error) => {
        if (authAccountMatches(auth, get().auth)) set({ error: String(error) });
      });
    }

    const snap = entry
      ? mergedOf(entry)
      : session?.id === conversationId
        ? get().snapshot
        : snapshotCache.get(conversationId) ?? null;

    // If a prompt is open in this chat and the new mode would grant it,
    // resolve it immediately — even if this chat is running in the background.
    const pend = snap?.pending_permission;
    if (bridge && pend && wouldAutoApprove(mode, pend)) {
      const opt = pickAllowOption(pend);
      if (opt && entry?.autoResolvedId !== pend.id) {
        if (entry) entry.autoResolvedId = pend.id;
        await bridge
          .respond(conversationId, { kind: "permission", request: pend.id, option: opt.id })
          .catch((e) => {
            if (entry && entry.autoResolvedId === pend.id) entry.autoResolvedId = null;
            if (authAccountMatches(auth, get().auth)) set({ error: String(e) });
          });
      }
    }

    // Push the updated conversation mode to cloud immediately so Mobile reflects
    // the new approval policy without waiting for the next turn.
    const creds = cloudCreds(get().auth);
    if (creds && snap) {
      const prev = get().conversations.find((c) => c.id === conversationId);
      if (prev) {
        const meta: ConversationMeta = { ...prev, mode };
        scheduleCloudPut(creds, meta, snap, isBusy(snap) ? "running" : "idle");
      }
    }
  },

  setApprovalPolicy: (mode) => {
    const { session } = get();
    // With an open local chat, change THAT chat's level — not every live
    // conversation's. Other chats keep running under whatever they were pinned
    // with; only the focused conversation's override (and its host mode) move.
    // With no open chat (the start screen) edit the global default instead; the
    // next chat pins it for itself when it goes live.
    if (session?.provider === "local") {
      void get().setConversationApprovalPolicy(session.id, mode);
    } else {
      get().setDefaultApprovalPolicy(mode);
    }
  },

  setDefaultApprovalPolicy: (mode, options) => {
    // Only the account-wide default moves — never a chat's own override and
    // never a live session's host mode. Pinned chats keep their own level, so
    // this only affects the next chat that goes live (same invariant as the
    // model default).
    const auth = get().auth;
    const accountScope = codeKeyAccountBinding(auth);
    saveApprovalPolicy(mode, accountScope);
    if (options?.updatedAt) {
      saveApprovalPolicyUpdatedAt(options.updatedAt, accountScope);
    }
    set({ approvalPolicy: mode });
    if (options?.syncToCloud !== false) {
      const creds = cloudCreds(auth);
      if (creds) {
        void setCodeRemotePreferences(creds, mode)
          .then((saved) => {
            if (saved?.updated_at && authAccountMatches(auth, get().auth)) {
              saveApprovalPolicyUpdatedAt(saved.updated_at, accountScope);
            }
          })
          .catch(() => undefined);
      }
    }
  },

  cycleApprovalPolicy: () => {
    const { approvalPolicy, approvalPolicies, setApprovalPolicy, session, activeProvider } = get();
    // Permission modes only govern the local engine; with a cloud session (or
    // a cloud target on the start screen) the pill is hidden and Shift+Tab
    // cycling an invisible mode would just surprise the next local session.
    const isLocalTarget = session ? session.provider === "local" : activeProvider === "local";
    if (!isLocalTarget) return;
    // Cycle the FOCUSED chat's effective level — its own override if it has
    // one, otherwise the account's global default — so Shift+Tab changes only
    // the chat in front of you, never a sibling you can't see.
    const current = effectiveApprovalPolicy(approvalPolicy, approvalPolicies, session?.id);
    setApprovalPolicy(nextApprovalPolicy(current));
  },

  setCollaborationMode: (mode) => {
    const { auth, bridge, session } = get();
    if (session) {
      // A chat is in focus — pin the mode to THAT conversation only, never the
      // account-wide default, so switching plan mode here doesn't travel to a
      // sibling session. The non-focused start screen keeps the global default.
      const next = { ...get().collaborationModes, [session.id]: mode };
      saveCollaborationModes(next, codeKeyAccountBinding(auth));
      const liveEntry = liveSessions.get(session.id);
      if (liveEntry) {
        liveEntry.session = { ...liveEntry.session, collaboration_mode: mode };
      }
      set({
        collaborationModes: next,
        session: { ...session, collaboration_mode: mode },
      });
      if (bridge?.setCollaborationMode) {
        void bridge.setCollaborationMode(session.id, mode).catch((error) => {
          if (authAccountMatches(auth, get().auth)) set({ error: String(error) });
        });
      }
    } else {
      // No open chat — this is the account's global default.
      saveCollaborationMode(mode, codeKeyAccountBinding(auth));
      set({ collaborationMode: mode });
    }
  },

  clearGoal: async () => {
    const { auth, bridge, session, historyPrefix } = get();
    if (!session || !bridge?.clearGoal) return;
    const entry = session.id ? liveSessions.get(session.id) : undefined;
    // The host journals the removal, but the restore prefix this session was
    // reopened on still carries the goal. Clear it there too so the live/prefix
    // merge can't resurrect the receipt the user just removed.
    if (entry?.historyPrefix?.goal) {
      entry.historyPrefix = { ...entry.historyPrefix, goal: undefined };
    }
    set({
      snapshot: { ...get().snapshot, goal: undefined },
      ...(historyPrefix?.goal
        ? { historyPrefix: { ...historyPrefix, goal: undefined } }
        : {}),
    });
    try {
      await bridge.clearGoal(session.id);
    } catch (error) {
      if (authAccountMatches(auth, get().auth)) set({ error: String(error) });
    }
  },

  decidePlan: async (planId, decision) => {
    const { auth, bridge, session } = get();
    if (!bridge || !session) return;
    try {
      await bridge.respond(session.id, {
        kind: "plan_decision",
        plan_id: planId,
        decision,
      });
      if (!authAccountMatches(auth, get().auth) || get().session?.id !== session.id) return;
      if (decision.action === "implement") {
        saveCollaborationModes(
          { ...get().collaborationModes, [session.id]: "default" },
          codeKeyAccountBinding(get().auth),
        );
        const liveEntry = liveSessions.get(session.id);
        if (liveEntry) {
          liveEntry.session = { ...liveEntry.session, collaboration_mode: "default" };
        }
        set((state) => ({
          collaborationModes: { ...state.collaborationModes, [session.id]: "default" },
          session: state.session ? { ...state.session, collaboration_mode: "default" } : null,
          snapshot: state.snapshot.proposed_plan?.id === planId
            ? {
                ...state.snapshot,
                proposed_plan: { ...state.snapshot.proposed_plan, status: "approved" },
                timeline: state.snapshot.timeline.map((item) =>
                  item.item === "proposed_plan" && item.plan.id === planId
                    ? { ...item, plan: { ...item.plan, status: "approved" } }
                    : item,
                ),
              }
            : state.snapshot,
        }));
        await get().send("Implement the approved plan.");
      } else if (decision.feedback?.trim()) {
        await get().send(decision.feedback.trim());
      }
    } catch (error) {
      if (!authAccountMatches(auth, get().auth) || get().session?.id !== session.id) return;
      set({ error: String(error) });
      throw error;
    }
  },

  setOutputStyle: (style) => {
    saveOutputStyle(style, codeKeyAccountBinding(get().auth));
    set({ outputStyle: style });
    const { bridge, session } = get();
    if (bridge?.setOutputStyle && session) {
      void bridge.setOutputStyle(session.id, style).catch(() => {});
    }
  },

  toggleTerminal: () => set((s) => ({
    terminalOpen: s.activeRemote || s.unavailableConversation ? false : !s.terminalOpen,
  })),
  setTerminalOpen: (open) => set({ terminalOpen: open }),
  openProjectTerminal: async (path) => {
    const requestAuth = get().auth;
    const requestEpoch = sessionEpoch;
    let target = path?.trim();
    if (!target) {
      try {
        target = (await pickFolder(get().localSettings.cwd || undefined))?.trim() || undefined;
      } catch (e) {
        if (epochStale(requestEpoch) || !authAccountMatches(requestAuth, get().auth)) return;
        set({ error: String(e) });
        return;
      }
    }
    if (epochStale(requestEpoch) || !authAccountMatches(requestAuth, get().auth)) return;
    if (!target) return;
    const cwd = target;
    // Move the composer to the picked project: detach a live session bound to a
    // different root (it keeps running in the sidebar pool). Without this the
    // composer stays pinned to the old session's activeProjectRoot and the next
    // message would still go to the previous project.
    const { session: live, runningIds, activeProjectRoot } = get();
    const previousRoot = activeProjectRoot?.trim() ?? "";
    const previousRunning = Boolean(live && runningIds.includes(live.id));
    if (previousRoot && previousRoot !== cwd) {
      get().endSession();
      if (previousRunning) {
        get().flashNotice(
          `Composer moved to ${projectDisplayName(cwd)}. ${projectDisplayName(previousRoot)} is still running in the sidebar.`,
        );
      }
    }
    get().setProjectFolder(cwd);
    // Record a launch for the picked project (a terminal that is already open
    // adds a fresh tab rooted here), but do NOT force the terminal drawer open:
    // opening a project and opening a terminal are separate actions.
    set((s) => ({
      terminalLaunch: { cwd, nonce: (s.terminalLaunch?.nonce ?? 0) + 1 },
    }));
  },
  startNewProject: async (target: NewProjectTarget) => {
    const requestAuth = get().auth;
    const { bridge, session, runningIds, activeProjectRoot } = get();
    if (!bridge) {
      set({ error: "Starting a project session requires Clark Code native workspace." });
      return;
    }
    const previousRoot = activeProjectRoot?.trim() ?? "";
    const previousRunning = Boolean(session && runningIds.includes(session.id));
    try {
      if (target.kind === "local") {
        const cwd = target.path.trim();
        if (!cwd) return;
        get().selectProvider("local");
        get().setProjectMode("local");
        get().setProjectFolder(cwd);
        get().setManagedWorktreeBase(target.base);
      } else {
        const host: SshHost = target.host;
        if (!hostReady(host)) {
          set({ error: "This host needs an SSH destination and remote folder before starting." });
          return;
        }
        // Persist the chosen remote folder on the host so the first session
        // opens rooted exactly there.
        const accountScope = codeKeyAccountBinding(requestAuth);
        const hosts = loadSshHosts(accountScope);
        const exists = hosts.some((candidate) => candidate.id === host.id);
        saveSshHosts(
          exists
            ? hosts.map((candidate) => candidate.id === host.id ? host : candidate)
            : [...hosts, host],
          accountScope,
        );
        get().selectProvider("local");
        get().setProjectMode("remote");
        get().setSelectedHostId(host.id);
      }
      // Detach any session the composer was pinned to — it keeps running in the
      // sidebar pool — so the new project's first session is what's on screen.
      get().endSession();
      if (previousRunning && previousRoot) {
        get().flashNotice(
          `${projectDisplayName(previousRoot)} is still running in the sidebar.`,
        );
      }
      // Auto-start the first session for the new project.
      await get().startSession();
    } catch (e) {
      if (!authAccountMatches(requestAuth, get().auth)) return;
      set({ error: String(e) });
    }
  },
  setMcpOpen: (open) => set({ mcpOpen: open }),
  setSshOpen: (open, purpose = "manage") => set({
    sshOpen: open,
    sshOpenPurpose: open ? purpose : "manage",
  }),
  setNewProjectOpen: (open) => set({ newProjectOpen: open }),
  setSettingsOpen: (open, section) =>
    set({ settingsOpen: open, ...(section ? { settingsSection: section } : {}) }),
  setPaletteOpen: (open) => set({ paletteOpen: open }),
  togglePalette: () => set((s) => ({ paletteOpen: !s.paletteOpen })),
  toggleSidebar: () => set((s) => ({ sidebarCollapsed: !s.sidebarCollapsed })),
  setSidebarCollapsed: (collapsed) => set({ sidebarCollapsed: collapsed }),

  cancelActive: async () => {
    const { bridge, session, snapshot } = get();
    if (!bridge || !session) return;
    const runId = Object.values(snapshot.runs).find(
      (r) => r.status === "running" || r.status === "queued",
    )?.id;
    if (!runId) return;
    set({ error: null });
    try {
      await bridge.cancel(session.id, runId);
    } catch (error) {
      set({ error: `Stopping the agent failed: ${String(error)}` });
    }
  },

  resolvePermission: async (option) => {
    const { bridge, session, snapshot } = get();
    if (!bridge || !session || !snapshot.pending_permission) return;
    const response: ClientResponse = {
      kind: "permission",
      request: snapshot.pending_permission.id,
      option,
    };
    try {
      await bridge.respond(session.id, response);
    } catch (e) {
      // Without this the click silently does nothing and the gate just sits
      // there — surface it like every other failed action.
      set({ error: String(e) });
      throw e; // let the gate re-enable its buttons
    }
  },

  askSideQuestion: async (question) => {
    const text = question.trim();
    if (!text) return;
    const { bridge, session } = get();
    if (!bridge || !session) return;
    // The fork lives on the host; if this bridge can't fork, surface it in the
    // overlay rather than as a generic app error.
    if (!bridge.sideQuestion) {
      set({
        sideQuestion: {
          sessionId: session.id,
          question: text,
          answer: null,
          error: "Side questions aren't available here.",
          loading: false,
          token: ++sideQuestionToken,
        },
      });
      return;
    }
    const token = ++sideQuestionToken;
    set({
      sideQuestion: {
        sessionId: session.id,
        question: text,
        answer: null,
        error: null,
        loading: true,
        token,
      },
    });
    try {
      const answer = await bridge.sideQuestion(session.id, text);
      // Drop a stale result: the user dismissed or asked a newer question.
      const current = get().sideQuestion;
      if (!current || current.sessionId !== session.id || current.token !== token) return;
      set({ sideQuestion: { ...current, answer, error: null, loading: false } });
    } catch (e) {
      const current = get().sideQuestion;
      if (!current || current.sessionId !== session.id || current.token !== token) return;
      set({ sideQuestion: { ...current, answer: null, error: String(e), loading: false } });
    }
  },

  dismissSideQuestion: () => {
    // Clearing the uniquely-tokened overlay makes every in-flight completion
    // stale. Never touches the main run's cancellation path.
    set({ sideQuestion: null });
  },

  };
}
