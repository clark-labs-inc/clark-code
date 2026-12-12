import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { SpecialistConversationRow } from "./SpecialistNavigation";
import navigationSource from "./SpecialistNavigation.tsx?raw";

const conversation = {
  id: "security-1",
  title: "Customer segmentation",
  provider: "specialist" as const,
  createdAt: 1,
  updatedAt: 2,
  specialist: { kind: "security" as const },
};

describe("SpecialistConversationRow", () => {
  it("marks the selected specialist conversation as selected", () => {
    const markup = renderToStaticMarkup(
      <SpecialistConversationRow
        conversation={conversation}
        selected
        opening={false}
        running={false}
        deleting={false}
        confirmingDelete={false}
        onOpen={vi.fn()}
        onRequestDelete={vi.fn()}
        onConfirmDelete={vi.fn()}
        onCancelDelete={vi.fn()}
      />,
    );

    expect(markup).toContain('aria-current="page"');
    expect(markup).toContain("Customer segmentation, selected");
    expect(markup).toContain("bg-accent-subtle font-medium text-ink");
  });

  it("animates and announces real work on the running conversation", () => {
    const markup = renderToStaticMarkup(
      <SpecialistConversationRow
        conversation={conversation}
        selected
        opening={false}
        running
        deleting={false}
        confirmingDelete={false}
        onOpen={vi.fn()}
        onRequestDelete={vi.fn()}
        onConfirmDelete={vi.fn()}
        onCancelDelete={vi.fn()}
      />,
    );

    expect(markup).toContain('aria-busy="true"');
    expect(markup).toContain("Customer segmentation, selected, Clark is working");
    expect(markup).toContain("animate-[spin_1s_linear_infinite]");
    expect(markup).toContain("breathe");
    expect(markup).not.toContain(">Working<");
  });

  it("offers an inline permanent-delete confirmation", () => {
    const hidden = renderToStaticMarkup(
      <SpecialistConversationRow
        conversation={conversation}
        selected={false}
        opening={false}
        running={false}
        deleting={false}
        confirmingDelete={false}
        onOpen={vi.fn()}
        onRequestDelete={vi.fn()}
        onConfirmDelete={vi.fn()}
        onCancelDelete={vi.fn()}
      />,
    );
    const confirming = renderToStaticMarkup(
      <SpecialistConversationRow
        conversation={conversation}
        selected={false}
        opening={false}
        running={false}
        deleting={false}
        confirmingDelete
        onOpen={vi.fn()}
        onRequestDelete={vi.fn()}
        onConfirmDelete={vi.fn()}
        onCancelDelete={vi.fn()}
      />,
    );

    expect(hidden).toContain('aria-label="Delete Customer segmentation"');
    expect(hidden).not.toContain("Permanently delete Customer segmentation");
    expect(confirming).toContain("Permanently delete Customer segmentation");
    expect(confirming).toContain('aria-label="Cancel delete"');
  });
});

describe("SpecialistNavigation layout", () => {
  it("starts expanded by default, stays collapsible, and does not auto-collapse on chat switches", () => {
    expect(navigationSource).toContain("useState(true)");
    expect(navigationSource).toContain("aria-controls=\"specialist-navigation-list\"");
    expect(navigationSource).toContain("aria-expanded={navigationOpen}");
    expect(navigationSource).toContain("if (active !== null) setNavigationOpen(true);");
    expect(navigationSource).not.toContain("setNavigationOpen(active !== null)");
  });
});
