import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useSessionStore } from "../store/sessionStore";
import { authConnection } from "../lib/auth";
import { cloudCreds } from "../lib/cloudHistory";
import {
  CODE_REMOTE_CAPABILITIES,
  CODE_REMOTE_PROTOCOL_VERSION,
  type CodeRemoteCommand,
  type CodeRemotePreferences,
} from "../lib/mobileRemote";
import {
  loadApprovalPolicyUpdatedAt,
  normalizeApprovalPolicy,
} from "../lib/permissions";
import {
  discoverRepositories,
  projectKnowledgeEnabled,
  syncRepositoriesUnderRoot,
} from "../lib/repositoryKnowledge";
import { codeKeyAccountBinding } from "../lib/account";
import { currentProjects, runCommand } from "./MobileRemoteAgent";
import { desktopRemoteModels } from "../lib/mobileRemoteModelSettings";

interface NativeMobileRemoteStatus {
  registrationFailed: boolean;
  pollingFailed: boolean;
}

interface NativeMobileRemoteCommandEvent {
  hostId: string;
  instanceId: string;
  command: CodeRemoteCommand;
}

export function MobileRemoteAgent() {
  const [registrationFailed, setRegistrationFailed] = useState(false);
  const [pollingFailed, setPollingFailed] = useState(false);
  const auth = useSessionStore((state) => state.auth);
  const cwd = useSessionStore((state) => state.localSettings.cwd);
  const activeProjectRoot = useSessionStore((state) => state.activeProjectRoot);
  const owner = codeKeyAccountBinding(auth);
  const connection = authConnection(auth);
  const configureNativeRef = useRef<(() => void) | null>(null);

  useEffect(() => {
    setRegistrationFailed(false);
    setPollingFailed(false);
    if (!owner) return;
    const effectOwner = owner;
    let stopped = false;
    let repositoryBusy = false;
    let commandQueue: Promise<void> = Promise.resolve();

    const accountStillCurrent = () => {
      const currentOwner = codeKeyAccountBinding(useSessionStore.getState().auth);
      return Boolean(effectOwner && effectOwner === currentOwner);
    };

    const syncRepositories = async () => {
      if (stopped || !accountStillCurrent() || repositoryBusy || navigator.onLine === false) return;
      const creds = cloudCreds(useSessionStore.getState().auth);
      const root = useSessionStore.getState().localSettings.cwd.trim();
      if (!creds || !root || !projectKnowledgeEnabled(creds.accountScope)) return;
      repositoryBusy = true;
      try {
        await discoverRepositories(root, creds.accountScope);
        if (stopped || !accountStillCurrent()) return;
        const currentCreds = cloudCreds(useSessionStore.getState().auth);
        if (currentCreds) await syncRepositoriesUnderRoot(currentCreds, root);
      } catch {
        /* Repository indexing retries on the next presence trigger. */
      } finally {
        repositoryBusy = false;
      }
    };

    const pushNativeConfig = () => {
      if (stopped || !accountStillCurrent()) return;
      const creds = cloudCreds(useSessionStore.getState().auth);
      if (!creds) {
        setRegistrationFailed(true);
        return;
      }
      void invoke("mobile_remote_configure", {
        config: {
          accountScope: creds.accountScope,
          projects: currentProjects(),
          models: desktopRemoteModels(),
          capabilities: CODE_REMOTE_CAPABILITIES,
          protocolVersion: CODE_REMOTE_PROTOCOL_VERSION,
          os: navigator.platform || "desktop",
        },
      }).catch(() => {
        if (!stopped && accountStillCurrent()) setRegistrationFailed(true);
      });
    };

    configureNativeRef.current = pushNativeConfig;
    pushNativeConfig();
    void syncRepositories();

    const unlistenStatus = listen<NativeMobileRemoteStatus>("mobile-remote-status", (event) => {
      if (stopped || !accountStillCurrent()) return;
      setRegistrationFailed(event.payload.registrationFailed);
      setPollingFailed(event.payload.pollingFailed);
    });

    const unlistenPrefs = listen<CodeRemotePreferences>("mobile-remote-preferences", (event) => {
      if (stopped || !accountStillCurrent()) return;
      const creds = cloudCreds(useSessionStore.getState().auth);
      if (!creds || !event.payload?.default_approval_policy) return;
      const cloudPolicy = normalizeApprovalPolicy(event.payload.default_approval_policy);
      const cloudUpdatedAt = typeof event.payload.updated_at === "string"
        ? event.payload.updated_at
        : null;
      const localUpdatedAt = loadApprovalPolicyUpdatedAt(creds.accountScope);
      const cloudMs = cloudUpdatedAt ? Date.parse(cloudUpdatedAt) : NaN;
      const localMs = localUpdatedAt ? Date.parse(localUpdatedAt) : NaN;
      const shouldAdopt = Boolean(cloudPolicy) && (
        !localUpdatedAt
        || (Number.isFinite(cloudMs) && (!Number.isFinite(localMs) || cloudMs > localMs))
      );
      if (cloudPolicy && shouldAdopt) {
        useSessionStore.getState().setDefaultApprovalPolicy(cloudPolicy, {
          syncToCloud: false,
          updatedAt: cloudUpdatedAt,
        });
      }
    });

    const unlistenCommand = listen<NativeMobileRemoteCommandEvent>("mobile-remote-command", (event) => {
      if (stopped || !accountStillCurrent()) return;
      const { hostId, instanceId, command } = event.payload;
      commandQueue = commandQueue.catch(() => {}).then(async () => {
        const creds = cloudCreds(useSessionStore.getState().auth);
        if (stopped || !creds || !accountStillCurrent()) return;
        try {
          await runCommand(
            creds,
            hostId,
            instanceId,
            command,
            () => !stopped && (
              cloudCreds(useSessionStore.getState().auth)?.accountScope === creds.accountScope
            ),
            async () => {
              pushNativeConfig();
              await syncRepositories();
            },
          );
        } finally {
          void invoke("mobile_remote_command_settled", {
            commandId: command.command_id,
          }).catch(() => {});
        }
      });
    });

    const resumeAfterOutage = () => {
      if (stopped || !accountStillCurrent()) return;
      void invoke("mobile_remote_refresh").catch(() => {});
    };
    const resumeWhenVisible = () => {
      if (document.visibilityState === "visible") resumeAfterOutage();
    };
    window.addEventListener("online", resumeAfterOutage);
    window.addEventListener("focus", resumeAfterOutage);
    document.addEventListener("visibilitychange", resumeWhenVisible);

    return () => {
      stopped = true;
      configureNativeRef.current = null;
      void unlistenStatus.then((fn) => fn());
      void unlistenPrefs.then((fn) => fn());
      void unlistenCommand.then((fn) => fn());
      window.removeEventListener("online", resumeAfterOutage);
      window.removeEventListener("focus", resumeAfterOutage);
      document.removeEventListener("visibilitychange", resumeWhenVisible);
      void invoke("mobile_remote_stop").catch(() => {});
    };
  }, [owner, connection]);

  // Folder changes must publish choices without abandoning an accepted command.
  useEffect(() => {
    configureNativeRef.current?.();
  }, [cwd, activeProjectRoot]);

  if (!auth || connection !== "ready" || (!registrationFailed && !pollingFailed)) return null;
  return (
    <div role="status" className="border-b border-border bg-surface px-4 py-2 text-sm text-ink">
      Phone access to this computer is unavailable. Clark Code is retrying.
      <button
        className="ml-3 underline"
        onClick={() => useSessionStore.getState().setSettingsOpen(true)}
      >
        Settings
      </button>
    </div>
  );
}
