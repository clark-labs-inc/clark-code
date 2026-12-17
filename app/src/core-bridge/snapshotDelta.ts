import type {
  Artifact,
  ExecutionChecklist,
  FanOut,
  GoalState,
  ModelContextCheckpoint,
  PermissionRequest,
  ProposedPlan,
  ProviderIncident,
  RunView,
  TimelineItem,
  ToolCall,
  WireSnapshot,
  WorkspaceFocus,
} from "./types";

export interface WireSnapshotFrame {
  seq: number;
  snapshot: WireSnapshot;
}

export interface WireSnapshotScalars {
  history_checkpoint?: number;
  session?: string;
  starting?: boolean;
  model_context_checkpoint?: ModelContextCheckpoint;
  execution_checklist?: ExecutionChecklist;
  proposed_plan?: ProposedPlan;
  goal?: GoalState;
  pending_permission?: PermissionRequest;
  artifacts: Artifact[];
  focus?: WorkspaceFocus;
  fan_out?: FanOut;
}

export interface WireSnapshotDelta {
  seq: number;
  baseSeq: number;
  timelineFrom: number;
  timelineTail?: TimelineItem[];
  toolCalls?: Record<string, ToolCall>;
  runs?: Record<string, RunView>;
  providerIncidents?: Record<string, ProviderIncident>;
  scalars: WireSnapshotScalars;
}

export function unwrapSnapshotPayload(
  payload: WireSnapshot | WireSnapshotFrame,
): WireSnapshotFrame {
  if (
    "seq" in payload
    && typeof payload.seq === "number"
    && "snapshot" in payload
    && payload.snapshot
  ) {
    return payload;
  }
  return { seq: 0, snapshot: payload as WireSnapshot };
}

export function applySnapshotDelta(
  base: WireSnapshot,
  delta: WireSnapshotDelta,
  heldSeq: number,
): WireSnapshot | null {
  if (heldSeq !== delta.baseSeq) return null;
  const offset = base.timeline_offset ?? 0;
  if (delta.timelineFrom < offset) return null;
  const localFrom = delta.timelineFrom - offset;
  if (localFrom > base.timeline.length) return null;

  const timelineTail = delta.timelineTail ?? [];
  const timeline =
    timelineTail.length === 0 && localFrom === base.timeline.length
      ? base.timeline
      : [...base.timeline.slice(0, localFrom), ...timelineTail];

  const toolCalls =
    delta.toolCalls && Object.keys(delta.toolCalls).length > 0
      ? { ...base.tool_calls, ...delta.toolCalls }
      : base.tool_calls;

  const runs =
    delta.runs && Object.keys(delta.runs).length > 0
      ? { ...base.runs, ...delta.runs }
      : base.runs;

  const providerIncidents =
    delta.providerIncidents && Object.keys(delta.providerIncidents).length > 0
      ? { ...(base.provider_incidents ?? {}), ...delta.providerIncidents }
      : (base.provider_incidents ?? {});

  const { scalars } = delta;
  return {
    timeline_offset: base.timeline_offset,
    timeline,
    tool_calls: toolCalls,
    runs,
    provider_incidents: providerIncidents,
    history_checkpoint: scalars.history_checkpoint,
    session: scalars.session,
    starting: Boolean(scalars.starting),
    model_context_checkpoint: scalars.model_context_checkpoint,
    execution_checklist: scalars.execution_checklist,
    proposed_plan: scalars.proposed_plan,
    goal: scalars.goal,
    pending_permission: scalars.pending_permission,
    artifacts: scalars.artifacts ?? [],
    focus: scalars.focus,
    fan_out: scalars.fan_out,
  };
}
