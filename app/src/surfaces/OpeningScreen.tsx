import { Loader2, Server, MessageSquare, Laptop } from "lucide-react";
import { useReducedMotion } from "motion/react";
import * as m from "motion/react-m";
import { useSessionStore } from "../store/sessionStore";
import { RISE_SMALL, accessibleMotion } from "../lib/motion";

/** Full-pane feedback only when a remote host connection or cold open has no
 * target surface to render yet. Local starts keep the start/specialist screen
 * and composer mounted inline, avoiding a blank flash or jarring full-pane swap. */
export function OpeningScreen() {
  const opening = useSessionStore((s) => s.opening);
  const cancel = useSessionStore((s) => s.endSession);
  const reduceMotion = useReducedMotion();
  if (!opening) return null;

  const isStart = opening.kind === "start";
  const Icon = opening.remoteHost ? Server : isStart ? Laptop : MessageSquare;
  const status = opening.remoteHost
    ? `${isStart ? "Connecting" : "Reconnecting"} to ${opening.remoteHost}…`
    : isStart
      ? "Starting session…"
      : "Opening conversation…";

  return (
    <div
      role="status"
      aria-live="polite"
      className="flex flex-1 flex-col items-center justify-center p-6 text-center"
    >
      <m.div
        {...accessibleMotion(RISE_SMALL, reduceMotion)}
        className="flex max-w-sm flex-col items-center gap-3"
      >
        <span className="relative grid size-12 place-items-center rounded-2xl border border-border-subtle bg-bg-elevated">
          <Loader2
            className="absolute -inset-1 size-14 animate-[spin_1s_linear_infinite] text-accent/35"
            aria-hidden="true"
          />
          <Icon className="size-4 text-ink-secondary" aria-hidden="true" />
        </span>
        <div className="min-w-0 max-w-xs">
          <p className="truncate text-sm font-medium text-ink">{opening.title}</p>
          <p className="mt-1 text-xs text-ink-muted">{status}</p>
        </div>
        <button
          type="button"
          onClick={() => cancel()}
          className="mt-1 rounded-lg px-3 py-1.5 text-xs font-medium text-ink-muted transition hover:bg-bg-hover hover:text-ink"
        >
          Cancel
        </button>
      </m.div>
    </div>
  );
}
