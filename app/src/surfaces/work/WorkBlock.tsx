import { memo } from "react";
import { useReducedMotion } from "motion/react";
import * as m from "motion/react-m";
import { WorkLine } from "./WorkLine";
import { ComputerUseLiveCard, isComputerUseCall } from "./ComputerUseLiveCard";
import { sameContentBlocks } from "../../lib/contentBlocks";
import { summarizeEdits } from "../../lib/diff";
import { FADE, accessibleMotion } from "../../lib/motion";
import type { ToolCall } from "../../core-bridge/types";

/** A contiguous run of agent tool calls + a git-style edit summary. Memoized so
 *  the (often expensive) diff summarization isn't recomputed on every streamed
 *  token of a *later* message — only when these calls themselves change. */
function WorkBlockImpl({
  calls,
  animateEntry = false,
}: {
  calls: ToolCall[];
  animateEntry?: boolean;
}) {
  const reduce = useReducedMotion();
  const entryMotion = accessibleMotion(FADE, reduce);
  const edits = summarizeEdits(calls);
  const computerCalls = calls.filter(isComputerUseCall);
  return (
    <m.div
      initial={animateEntry ? entryMotion.initial : false}
      animate={entryMotion.animate}
      transition={entryMotion.transition}
      className="flex flex-col gap-1"
      data-clark-work-receipt="true"
    >
      {computerCalls.length > 0 && <ComputerUseLiveCard calls={computerCalls} />}
      {calls.map((call) => (
        <WorkLine key={call.id} call={call} active={call.status === "in_progress"} />
      ))}
      {edits && (
        <div className="mt-1 flex items-center gap-2 pl-[1.4rem] text-xs text-ink-faint">
          <span>
            {edits.files} file{edits.files === 1 ? "" : "s"} changed
          </span>
          <span className="font-mono tabular-nums">
            {edits.adds > 0 && <span className="text-success">+{edits.adds}</span>}
            {edits.adds > 0 && edits.dels > 0 && " "}
            {edits.dels > 0 && <span className="text-danger">−{edits.dels}</span>}
          </span>
        </div>
      )}
    </m.div>
  );
}

function sameCalls(a: ToolCall[], b: ToolCall[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    const x = a[i];
    const y = b[i];
    if (
      x.id !== y.id ||
      x.status !== y.status ||
      x.title !== y.title ||
      x.progress?.revision !== y.progress?.revision ||
      !sameContentBlocks(x.content, y.content) ||
      x.locations.length !== y.locations.length
    ) {
      return false;
    }
  }
  return true;
}

export const WorkBlock = memo(
  WorkBlockImpl,
  (a, b) => a.animateEntry === b.animateEntry && sameCalls(a.calls, b.calls),
);
