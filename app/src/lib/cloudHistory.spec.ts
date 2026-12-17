import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Snapshot } from "../core-bridge/types";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import {
  cloudGet,
  cloudDelete,
  configureCloudHistoryCredentials,
  onCloudHistoryWarning,
  prepareCloudDurability,
  resetCloudHistory,
  scheduleCloudPut,
} from "./cloudHistory";

const creds = { accountScope: "id:account-one" };

function commandCalls(command: string): unknown[][] {
  return invoke.mock.calls.filter(([calledCommand]) => calledCommand === command);
}

beforeEach(() => {
  resetCloudHistory();
  configureCloudHistoryCredentials(creds);
  invoke.mockReset();
});

afterEach(() => {
  vi.unstubAllGlobals();
  resetCloudHistory();
});

describe("cloudHistory thin native bridge", () => {
  it("drops a cloud read that finishes after the account partition changes", async () => {
    let finishRead!: (value: unknown) => void;
    invoke.mockImplementationOnce(
      () => new Promise((resolve) => {
        finishRead = resolve;
      }),
    );
    const accountOne = { ...creds, accountScope: "id:account-one" };
    const accountTwo = { accountScope: "id:account-two" };
    resetCloudHistory();
    configureCloudHistoryCredentials(accountOne);

    const reading = cloudGet(accountOne, "old-account-chat");
    resetCloudHistory();
    configureCloudHistoryCredentials(accountTwo);
    finishRead({
      id: "old-account-chat",
      title: "Old account",
      provider: "local",
      createdAt: 1,
      updatedAt: 1,
      rev: 3,
      snapshot: {
        runs: {},
        timeline: [],
        tool_calls: {},
        artifacts: [],
        provider_incidents: {},
      },
    });

    await expect(reading).resolves.toBeNull();
    expect(invoke).toHaveBeenCalledOnce();
  });

  it("migrates legacy planning timeline rows before a native session resume", async () => {
    invoke.mockResolvedValueOnce({
      id: "legacy-plan",
      title: "Legacy plan",
      provider: "local",
      createdAt: 1,
      updatedAt: 1,
      rev: 3,
      snapshot: {
        runs: {},
        timeline: [{
          item: "plan",
          run: "run-1",
          plan: { phases: [{ title: "Inspect", status: "completed" }] },
        }],
        plan: { phases: [{ title: "Inspect", status: "completed" }] },
        tool_calls: {},
        artifacts: [],
      },
    });

    const snapshot = await cloudGet(creds, "legacy-plan");

    expect(snapshot?.timeline).toEqual([{
      item: "execution_checklist",
      run: "run-1",
      checklist: {
        revision: 0,
        steps: [{ title: "Inspect", status: "completed" }],
      },
    }]);
    expect(snapshot?.execution_checklist).toEqual({
      revision: 0,
      steps: [{ title: "Inspect", status: "completed" }],
    });
    expect("plan" in (snapshot as Snapshot & { plan?: unknown })).toBe(false);
  });

  it("forwards a recovered terminal snapshot to desktop_conv_sync_enqueue", async () => {
    const snapshot: Snapshot = {
      history_checkpoint: 9,
      runs: {
        "run-1": {
          id: "run-1",
          status: "failed",
          outcome: { status: "failed", failure_kind: "runtime_interrupted" },
        },
      },
      timeline: [],
      tool_calls: {},
      artifacts: [],
      provider_incidents: {},
      goal: {
        id: "goal-1",
        objective: "finish the work",
        status: "blocked",
        run: "run-1",
        tokens_used: 0,
        time_used_seconds: 0,
        continuations: 0,
        updated_at_ms: 9,
        blocker_reason: "the agent restarted before the goal finished.",
      },
    };
    invoke.mockImplementation(async (command: string) => {
      if (command === "desktop_conv_get") return {
        id: "recovered-terminal",
        title: "Recovered terminal run",
        provider: "local",
        createdAt: 1,
        updatedAt: 1,
        rev: 7,
        status: "running",
        snapshotRecoveryRequired: true,
        snapshotPendingMutationId: "recovered-mutation",
        snapshot,
      };
      if (command === "desktop_conv_sync_enqueue") return undefined;
      throw new Error(`unexpected command ${command}`);
    });

    await expect(cloudGet(creds, "recovered-terminal")).resolves.toMatchObject({
      runs: { "run-1": { status: "failed" } },
      goal: { status: "blocked" },
    });
    await vi.waitFor(() => expect(commandCalls("desktop_conv_sync_enqueue")).toHaveLength(1));

    expect(invoke).toHaveBeenCalledWith("desktop_conv_sync_enqueue", {
      request: expect.objectContaining({
        id: "recovered-terminal",
        status: "idle",
        fallbackRev: 7,
        mutationId: "recovered-mutation",
        snapshot: expect.objectContaining({
          runs: expect.objectContaining({
            "run-1": expect.objectContaining({ status: "failed" }),
          }),
          goal: expect.objectContaining({ status: "blocked" }),
        }),
      }),
    });
  });

  it("permanently republishes a sanitized provider-contaminated snapshot", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "desktop_conv_get") return {
        id: "provider-residue",
        title: "Provider residue",
        provider: "local",
        createdAt: 1,
        updatedAt: 1,
        rev: 4,
        snapshot: {
          runs: {},
          timeline: [{
            item: "message",
            run: "run-1",
            role: "agent",
            blocks: [{ type: "text", text: "prefix <|begin__of__sentence|> residue" }],
          }],
          model_context_checkpoint: {
            timeline_index: 1,
            transcript: { truncated: false, items: [] },
          },
          tool_calls: {},
          artifacts: [],
          provider_incidents: {},
        },
      };
      if (command === "desktop_conv_sync_enqueue") return undefined;
      throw new Error(`unexpected command ${command}`);
    });

    await expect(cloudGet(creds, "provider-residue")).resolves.toMatchObject({
      timeline: [],
    });
    await vi.waitFor(() => expect(commandCalls("desktop_conv_sync_enqueue")).toHaveLength(1));

    const payload = commandCalls("desktop_conv_sync_enqueue")[0]?.[1] as {
      request: { fallbackRev: number; snapshot: Snapshot };
    };
    expect(payload.request.fallbackRev).toBe(4);
    expect(payload.request.snapshot.timeline).toEqual([]);
    expect(payload.request.snapshot.model_context_checkpoint).toBeUndefined();
  });

  it("awaits in-flight enqueue chains before flushing native durability", async () => {
    const order: string[] = [];
    let releaseEnqueue!: () => void;
    invoke.mockImplementation((command: string) => {
      order.push(command);
      if (command === "desktop_conv_sync_enqueue") {
        return new Promise<void>((resolve) => {
          releaseEnqueue = resolve;
        });
      }
      if (command === "desktop_conv_sync_flush") return Promise.resolve(true);
      throw new Error(`unexpected command ${command}`);
    });

    const snapshot: Snapshot = {
      runs: {},
      timeline: [{
        item: "message",
        run: "r1",
        role: "user",
        blocks: [{ type: "text", text: "hello" }],
      }],
      tool_calls: {},
      artifacts: [],
      provider_incidents: {},
    };
    scheduleCloudPut(creds, {
      id: "flush-ordering",
      title: "Flush ordering",
      provider: "local",
      createdAt: 1,
      updatedAt: 1,
    }, snapshot, "idle");

    const flushing = prepareCloudDurability(1000);
    await vi.waitFor(() => expect(commandCalls("desktop_conv_sync_enqueue")).toHaveLength(1));
    expect(commandCalls("desktop_conv_sync_flush")).toHaveLength(0);

    releaseEnqueue();
    await expect(flushing).resolves.toBe(true);
    expect(order).toEqual(["desktop_conv_sync_enqueue", "desktop_conv_sync_flush"]);
  });

  it("cancels pending enqueues and waits before deleting in native", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "desktop_conv_sync_enqueue") return undefined;
      if (command === "desktop_conv_delete") return undefined;
      throw new Error(`unexpected command ${command}`);
    });

    scheduleCloudPut(creds, {
      id: "delete-race",
      title: "Delete race",
      provider: "local",
      createdAt: 1,
      updatedAt: 1,
    }, { runs: {}, timeline: [], tool_calls: {}, artifacts: [], provider_incidents: {} });

    await cloudDelete(creds, "delete-race");
    expect(invoke).toHaveBeenCalledWith("desktop_conv_delete", { id: "delete-race" });
  });

  it("routes enqueue transport failures through the warning callback", async () => {
    const warning = vi.fn();
    const unsubscribe = onCloudHistoryWarning(warning);
    invoke.mockRejectedValueOnce(new Error("bridge closed"));

    scheduleCloudPut(creds, {
      id: "warn-case",
      title: "Warn",
      provider: "local",
      createdAt: 1,
      updatedAt: 1,
    }, { runs: {}, timeline: [], tool_calls: {}, artifacts: [], provider_incidents: {} });

    await vi.waitFor(() => expect(warning).toHaveBeenCalledWith(expect.stringContaining("bridge closed")));
    unsubscribe();
  });

  it("notifies native sync reset on sign-out inside Tauri", () => {
    vi.stubGlobal("window", { __TAURI_INTERNALS__: {} });
    invoke.mockResolvedValue(undefined);

    resetCloudHistory();
    expect(invoke).toHaveBeenCalledWith("desktop_conv_sync_reset");
  });
});
