import { beforeEach, describe, expect, it, vi } from "vitest";

import type { CoreBridge } from "../core-bridge/bridge";
import { emptySnapshot, type Session, type Snapshot } from "../core-bridge/types";
import type { CodeRemoteCommand } from "../lib/mobileRemote";
import { buildResumeTranscript } from "../lib/history";
import { useSessionStore } from "../store/sessionStore";
import {
  liveSessions,
  snapshotCache,
} from "../store/sessionStore.runtime";
import {
  cancelRun,
  compactConversation,
  editAndResend,
  resolvePermission,
  setApprovalPolicy,
  steerRun,
} from "./MobileRemoteAgent";

const session: Session = {
  id: "mobile-parity-session",
  provider: "local",
  capabilities: {
    streaming: true,
    permissions: true,
    fs: true,
    terminal: true,
    load_session: false,
    modes: [],
    collaboration_modes: ["default", "plan"],
  },
  collaboration_mode: "default",
  environment: {
    checkout_root: "/tmp/project",
    workspace_roots: ["/tmp/project"],
    remote: false,
  },
};
const originalOpenConversation = useSessionStore.getState().openConversation;

function bridgeStub(): CoreBridge {
  return {
    listProviders: async () => [{ id: "local", label: "Clark Code", capabilities: session.capabilities }],
    openSession: vi.fn(async () => session),
    resumeTranscript: async (snapshot) => buildResumeTranscript(snapshot),
    closeSession: vi.fn(async () => {}),
    prompt: vi.fn(async () => ({ runId: "rerun-from-phone" })),
    cancel: vi.fn(async () => {}),
    compact: vi.fn(async () => {}),
    respond: vi.fn(async () => {}),
    setMode: vi.fn(async () => {}),
    steer: vi.fn(async () => {}),
    subscribe: () => () => {},
  };
}

function command(
  commandType: CodeRemoteCommand["command_type"],
  request: Record<string, unknown>,
): CodeRemoteCommand {
  return {
    command_id: `command-${commandType}`,
    host_id: "host-1",
    project_id: "local:%2Ftmp%2Fproject",
    desktop_id: session.id,
    command_type: commandType,
    request,
    status: "delivered",
    created_at: "2026-07-26T00:00:00Z",
    updated_at: "2026-07-26T00:00:01Z",
  };
}

async function openWithSnapshot(snapshot: Snapshot): Promise<CoreBridge> {
  const bridge = bridgeStub();
  useSessionStore.setState({ bridge });
  await useSessionStore.getState().startSession();
  const entry = liveSessions.get(session.id);
  if (!entry) throw new Error("test session did not become live");
  entry.live = snapshot;
  useSessionStore.setState({ snapshot });
  return bridge;
}

beforeEach(() => {
  useSessionStore.getState().endSession({ force: true });
  liveSessions.clear();
  snapshotCache.clear();
  useSessionStore.setState({
    bridge: null,
    activeProvider: "local",
    session: null,
    snapshot: emptySnapshot(),
    auth: null,
    connecting: false,
    opening: null,
    openConversation: originalOpenConversation,
    attachments: [],
    queued: [],
    conversations: [],
    localSettings: {
      cwd: "/tmp/project",
      model: "local-model",
      reasoningEffort: "max",
    },
    chatModels: {},
    activeRemote: null,
    activeRemoteHost: null,
    activeProjectRoot: null,
    approvalPolicy: "auto",
  });
});

describe("the agent Mobile parity commands", () => {
  it.each([true, false])("resolves a live running permission with approved=%s", async (approved) => {
    const snapshot: Snapshot = {
      ...emptySnapshot(),
      session: session.id,
      runs: { "run-active": { id: "run-active", status: "running" } },
      timeline: [{ item: "tool_call", id: "shell-1", run: "run-active" }],
      pending_permission: {
        id: "perm-shell-1", session: session.id, tool_call: "shell-1", title: "Run a shell command?",
        options: [
          { id: "once", kind: "allow_once", label: "Allow once" },
          { id: "reject", kind: "reject_once", label: "Reject" },
        ],
      },
    };
    const bridge = await openWithSnapshot(snapshot);

    await resolvePermission(command("resolve_permission", {
      run_id: "run-active", action_id: "perm-shell-1", approved,
    }));

    expect(bridge.respond).toHaveBeenCalledWith(session.id, {
      kind: "permission", request: "perm-shell-1", option: approved ? "once" : "reject",
    });
  });

  it("classifies a recovered stale run without reopening its large transcript", async () => {
    const restored = {
      ...emptySnapshot(),
      session: session.id,
      runs: { "run-interrupted": { id: "run-interrupted", status: "failed" } },
    } as Snapshot;
    snapshotCache.set(session.id, restored);
    const openConversation = vi.fn(async () => {});
    useSessionStore.setState({ openConversation });

    await expect(cancelRun(command("cancel_run", {
      run_id: "run-interrupted",
    }))).rejects.toMatchObject({
      code: "stale_run",
      retryable: false,
    });

    expect(openConversation).not.toHaveBeenCalled();
  });

  it("injects an explicit phone steer into the exact active run", async () => {
    const snapshot = {
      ...emptySnapshot(),
      session: session.id,
      runs: { "run-active": { id: "run-active", status: "running" } },
    } as Snapshot;
    const bridge = await openWithSnapshot(snapshot);

    await steerRun(command("steer_run", {
      run_id: "run-active",
      text: "focus on the failing test",
    }));

    expect(bridge.steer).toHaveBeenCalledWith(session.id, [
      { type: "text", text: "focus on the failing test" },
    ]);
  });

  it("compacts the exact idle live conversation", async () => {
    const bridge = await openWithSnapshot({
      ...emptySnapshot(),
      session: session.id,
    });

    await compactConversation(command("compact_conversation", {}));

    expect(bridge.compact).toHaveBeenCalledWith(session.id);
  });

  it("rejects snapshot drift and reruns from the exact edited phone turn", async () => {
    const snapshot: Snapshot = {
      session: session.id,
      runs: {
        r1: { id: "r1", status: "done" },
        r2: { id: "r2", status: "failed" },
      },
      timeline: [
        { item: "message", run: "user-1", role: "user", blocks: [{ type: "text", text: "first" }] },
        { item: "message", run: "r1", role: "agent", blocks: [{ type: "text", text: "first reply" }] },
        { item: "message", run: "user-2", role: "user", blocks: [{ type: "text", text: "old second" }] },
        { item: "message", run: "r2", role: "agent", blocks: [{ type: "text", text: "failed reply" }] },
      ],
      tool_calls: {},
      artifacts: [],
      provider_incidents: {},
    };
    const bridge = await openWithSnapshot(snapshot);
    const edit = command("edit_and_resend", {
      text: "edited second",
      payload: {
        timeline_index: 2,
        expected_text: "old second",
      },
    });

    const stale = {
      ...edit,
      request: {
        ...edit.request,
        payload: { timeline_index: 2, expected_text: "different text" },
      },
    };
    await expect(editAndResend(stale)).rejects.toMatchObject({ code: "stale_edit" });

    await expect(editAndResend(edit)).resolves.toEqual({ runId: "rerun-from-phone" });
    expect(bridge.prompt).toHaveBeenCalledWith(
      session.id,
      [{ type: "text", text: "edited second" }],
      [],
    );
    expect(useSessionStore.getState().snapshot.timeline).toEqual(snapshot.timeline.slice(0, 2));
  });

  it("switches one conversation to full access and auto-approves its pending network permission", async () => {
    const snapshot: Snapshot = {
      ...emptySnapshot(),
      session: session.id,
      runs: { "run-active": { id: "run-active", status: "running" } },
      timeline: [{ item: "tool_call", id: "shell-1", run: "run-active" }],
      pending_permission: {
        id: "perm-net-1",
        session: session.id,
        tool_call: "shell-1",
        title: "Allow this command to use the network?",
        risk: "network",
        options: [
          { id: "once", kind: "allow_once", label: "Allow once" },
          { id: "reject", kind: "reject_once", label: "Reject" },
        ],
      },
    };
    const bridge = await openWithSnapshot(snapshot);
    useSessionStore.setState({ session: { ...session, id: "other-focused-chat" } });

    await expect(setApprovalPolicy(command("set_approval_policy", {
      payload: { approval_policy: "full" },
    }))).resolves.toEqual({ approvalPolicy: "full", scope: "conversation" });

    expect(useSessionStore.getState().approvalPolicies[session.id]).toBe("full");
    expect(useSessionStore.getState().approvalPolicy).toBe("auto");
    expect(bridge.setMode).toHaveBeenCalledWith(session.id, "full");
    expect(bridge.respond).toHaveBeenCalledTimes(1);
    expect(bridge.respond).toHaveBeenCalledWith(session.id, {
      kind: "permission",
      request: "perm-net-1",
      option: "once",
    });
  });

  it("updates only the global default approval policy for default-scoped commands", async () => {
    useSessionStore.setState({
      approvalPolicy: "auto",
      approvalPolicies: { [session.id]: "ask" },
    });

    await expect(setApprovalPolicy({
      ...command("set_approval_policy", {
        payload: { approval_policy: "full", scope: "default" },
      }),
      desktop_id: null,
    })).resolves.toEqual({ approvalPolicy: "full", scope: "default" });

    expect(useSessionStore.getState().approvalPolicy).toBe("full");
    expect(useSessionStore.getState().approvalPolicies[session.id]).toBe("ask");
  });

  it("upgrades conversation policy during resolve_permission without double-responding", async () => {
    const snapshot: Snapshot = {
      ...emptySnapshot(),
      session: session.id,
      runs: { "run-active": { id: "run-active", status: "running" } },
      timeline: [{ item: "tool_call", id: "shell-1", run: "run-active" }],
      pending_permission: {
        id: "perm-net-2",
        session: session.id,
        tool_call: "shell-1",
        title: "Allow this command to use the network?",
        risk: "network",
        options: [
          { id: "once", kind: "allow_once", label: "Allow once" },
          { id: "reject", kind: "reject_once", label: "Reject" },
        ],
      },
    };
    const bridge = await openWithSnapshot(snapshot);

    await resolvePermission(command("resolve_permission", {
      run_id: "run-active",
      action_id: "perm-net-2",
      approved: true,
      payload: { approval_policy: "full" },
    }));

    expect(useSessionStore.getState().approvalPolicies[session.id]).toBe("full");
    expect(bridge.setMode).toHaveBeenCalledWith(session.id, "full");
    expect(bridge.respond).toHaveBeenCalledTimes(1);
    expect(bridge.respond).toHaveBeenCalledWith(session.id, {
      kind: "permission",
      request: "perm-net-2",
      option: "once",
    });
  });
});
