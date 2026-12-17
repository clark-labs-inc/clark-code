import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { emptySnapshot, type Snapshot } from "../core-bridge/types";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import {
  cloudGet,
  configureCloudHistoryCredentials,
  prepareCloudDurability,
  resetCloudHistory,
  scheduleCloudPut,
} from "./cloudHistory";

const creds = { accountScope: "id:streaming-fixture" };

beforeEach(() => {
  resetCloudHistory();
  configureCloudHistoryCredentials(creds);
  invoke.mockReset();
});

afterEach(() => resetCloudHistory());

describe("streaming forwarding to native CloudSyncEngine", () => {
  it("forwards running and idle snapshots to desktop_conv_sync_enqueue with correct status", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "desktop_conv_get") return { id: "reopened", rev: 5, sealedThrough: 240, snapshot: emptySnapshot() };
      if (command === "desktop_conv_sync_enqueue") return undefined;
      if (command === "desktop_conv_sync_flush") return true;
      throw new Error(`unexpected command ${command}`);
    });
    await cloudGet(creds, "reopened");
    const live: Snapshot = {
      ...emptySnapshot(),
      runs: { current: { id: "current", status: "running" } },
      timeline: [
        { item: "message", role: "agent", run: "current", blocks: [{ type: "text", text: "First token" }] },
      ],
    };
    const meta = { id: "reopened", title: "Reopened", provider: "local", createdAt: 1, updatedAt: 1 };
    scheduleCloudPut(creds, meta, live, "running");
    await expect(prepareCloudDurability(1000)).resolves.toBe(true);
    expect(invoke).toHaveBeenCalledWith("desktop_conv_sync_enqueue", {
      request: expect.objectContaining({ id: "reopened", status: "running", snapshot: live }),
    });
    expect(invoke).toHaveBeenCalledWith("desktop_conv_sync_flush", {
      timeoutMs: expect.any(Number),
    });
  });
});
