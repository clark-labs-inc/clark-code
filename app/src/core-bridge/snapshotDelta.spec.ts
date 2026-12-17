import { describe, expect, it } from "vitest";
import { emptySnapshot, type WireSnapshot } from "./types";
import {
  applySnapshotDelta,
  unwrapSnapshotPayload,
  type WireSnapshotDelta,
} from "./snapshotDelta";

describe("snapshotDelta", () => {
  it("unwraps both framed and legacy bare snapshot payloads", () => {
    const raw: WireSnapshot = { ...emptySnapshot(), session: "s1" };
    expect(unwrapSnapshotPayload({ seq: 4, snapshot: raw })).toEqual({ seq: 4, snapshot: raw });
    expect(unwrapSnapshotPayload(raw)).toEqual({ seq: 0, snapshot: raw });
  });

  it("applies incremental timeline/map updates while sharing untouched maps", () => {
    const base: WireSnapshot = {
      ...emptySnapshot(),
      session: "s1",
      runs: { "r1": { id: "r1", status: "running" } },
      timeline: [
        { item: "message", run: "r1", role: "user", blocks: [{ type: "text", text: "hi" }] },
      ],
      tool_calls: {
        "settled-call": {
          id: "settled-call",
          title: "Read file",
          kind: "read",
          status: "completed",
          locations: [],
          content: [{ type: "text", text: "ok" }],
        },
      },
      pending_permission: {
        id: "perm-1",
        session: "s1",
        title: "Allow?",
        options: [],
      },
      provider_incidents: {},
    };

    const delta: WireSnapshotDelta = {
      seq: 2,
      baseSeq: 1,
      timelineFrom: 1,
      timelineTail: [
        { item: "message", run: "r1", role: "agent", blocks: [{ type: "text", text: "hello" }] },
      ],
      providerIncidents: {
        "inc-1": {
          id: "inc-1",
          status: "retrying",
          scope: "model_request",
          failure_class: "transient_transport",
          category: "timeout",
          message: "Retrying",
          detail: "timeout",
          model: "test",
          provider_route: "openrouter",
          request: {
            idempotency_key: "k1",
            attempts: 1,
            max_attempts: 3,
            retries: { transient: 1, rate_limit: 0, authentication: 0 },
            output_started: false,
            started_at_ms: 1,
          },
          observed_at_ms: 1,
          updated_at_ms: 2,
        },
      },
      scalars: {
        session: "s1",
        starting: false,
        artifacts: [],
      },
    };

    const next = applySnapshotDelta(base, delta, 1);
    expect(next).not.toBeNull();
    expect(next!.tool_calls).toBe(base.tool_calls);
    expect(next!.runs).toBe(base.runs);
    expect(next!.timeline).toHaveLength(2);
    expect(next!.pending_permission).toBeUndefined();
    expect(next!.provider_incidents).toHaveProperty("inc-1");
  });

  it("supports in-place rewrites earlier in the timeline", () => {
    const base: WireSnapshot = {
      ...emptySnapshot(),
      timeline_offset: 10,
      timeline: [
        { item: "execution_checklist", run: "r1", checklist: { revision: 1, steps: [{ title: "A", status: "pending" }] } },
        { item: "message", run: "r1", role: "agent", blocks: [{ type: "text", text: "keep" }] },
      ],
    };
    const next = applySnapshotDelta(base, {
      seq: 5,
      baseSeq: 4,
      timelineFrom: 10,
      timelineTail: [
        { item: "execution_checklist", run: "r1", checklist: { revision: 2, steps: [{ title: "A", status: "completed" }] } },
        { item: "message", run: "r1", role: "agent", blocks: [{ type: "text", text: "keep" }] },
      ],
      scalars: { starting: false, artifacts: [] },
    }, 4);
    expect(next?.timeline[0]).toMatchObject({
      item: "execution_checklist",
      checklist: { steps: [{ status: "completed" }] },
    });
  });

  it("rejects out-of-order and out-of-window deltas", () => {
    const base: WireSnapshot = { ...emptySnapshot(), timeline_offset: 5, timeline: [] };
    expect(applySnapshotDelta(base, {
      seq: 3, baseSeq: 1, timelineFrom: 5, scalars: { starting: false, artifacts: [] },
    }, 2)).toBeNull();
    expect(applySnapshotDelta(base, {
      seq: 3, baseSeq: 2, timelineFrom: 4, scalars: { starting: false, artifacts: [] },
    }, 2)).toBeNull();
    expect(applySnapshotDelta(base, {
      seq: 3, baseSeq: 2, timelineFrom: 6, scalars: { starting: false, artifacts: [] },
    }, 2)).toBeNull();
  });
});
