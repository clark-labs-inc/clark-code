import { memo } from "react";
import { AnimatePresence, useReducedMotion } from "motion/react";
import * as m from "motion/react-m";
import { FADE, TEXT_SWAP, accessibleMotion } from "../lib/motion";

export const ConversationLoadingSkeleton = memo(function ConversationLoadingSkeleton() {
  const reduce = useReducedMotion();
  return (
    <m.div
      key="loading-history"
      role="status"
      aria-label="Loading conversation"
      {...accessibleMotion(FADE, reduce)}
      className="space-y-4 py-4"
    >
      <div className="ml-auto skeleton h-8 w-2/5 rounded-2xl" />
      <div className="space-y-2">
        <div className="skeleton h-4 w-5/6" />
        <div className="skeleton h-4 w-3/4" />
        <div className="skeleton h-4 w-1/2" />
      </div>
      <div className="ml-auto skeleton h-8 w-1/3 rounded-2xl" />
      <div className="space-y-2">
        <div className="skeleton h-4 w-4/5" />
        <div className="skeleton h-4 w-2/3" />
      </div>
    </m.div>
  );
});

/** Status changes share one line of tail space, including the idle state.
 * Predicting an answer's height made narration/tool handoffs resize the whole
 * bottom-pinned transcript. Prose now owns only its actual rendered height. */
export const ConversationActivity = memo(function ConversationActivity({
  show,
  label,
  detail,
}: {
  show: boolean;
  label: string;
  detail?: string;
}) {
  const reduce = useReducedMotion();
  const displayLabel = label || "Thinking…";
  const textKey = `${displayLabel}\u0000${detail ?? ""}`;
  return (
    <div className="h-6 shrink-0" data-qa="conversation-activity" aria-hidden={!show}>
      <AnimatePresence initial={false}>
        {show && (
          <m.div {...accessibleMotion(FADE, reduce)} key="activity" className="flex h-6 items-center gap-2.5 text-sm text-ink-muted">
            <span className="activity-dots flex shrink-0 items-center gap-[3px]" aria-hidden>
              <span className="size-1.5 rounded-full bg-accent" />
              <span className="size-1.5 rounded-full bg-accent" />
              <span className="size-1.5 rounded-full bg-accent" />
            </span>
            <AnimatePresence mode="wait" initial={false}>
              <m.span
                key={textKey}
                {...accessibleMotion(TEXT_SWAP, reduce)}
                className="min-w-0 truncate"
              >
                {displayLabel}
                {detail && <span className="ml-1.5 font-mono text-xs text-ink-faint">{detail}</span>}
              </m.span>
            </AnimatePresence>
          </m.div>
        )}
      </AnimatePresence>
    </div>
  );
});
