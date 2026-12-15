import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { MARKDOWN_CLASSES, MarkdownContent } from "./MarkdownContent";
import { useSessionStore } from "../store/sessionStore";

describe("MarkdownContent", () => {
  it("uses the same semantic renderer for static and streaming content", () => {
    const staticMarkup = renderToStaticMarkup(
      <MarkdownContent>Static **meaning**.</MarkdownContent>,
    );
    const streamingMarkup = renderToStaticMarkup(
      <MarkdownContent
        mode="streaming"
        animated={{ animation: "fadeIn", duration: 200, sep: "word", stagger: 18 }}
        isAnimating
      >
        Streaming **meaning**.
      </MarkdownContent>,
    );

    expect(staticMarkup).toContain("<strong>meaning</strong>");
    expect(streamingMarkup).toContain("<strong><span");
    expect(streamingMarkup).toContain('data-sd-animate="true"');
  });

  it("keeps math support on the canonical static renderer", () => {
    const markup = renderToStaticMarkup(
      <MarkdownContent math>{"$x^2$"}</MarkdownContent>,
    );

    expect(markup).toContain("katex");
    expect(markup).toContain("x");
  });

  it("repairs unfinished Markdown when a document requests best-effort rendering", () => {
    const markup = renderToStaticMarkup(
      <MarkdownContent repairIncomplete>{"A **partially written document"}</MarkdownContent>,
    );

    expect(markup).toContain("<strong>partially written document</strong>");
  });

  it("stops repairing incomplete syntax when the streaming renderer settles", () => {
    const text = "A **partial answer";
    const live = renderToStaticMarkup(
      <MarkdownContent mode="streaming" isAnimating>{text}</MarkdownContent>,
    );
    const settled = renderToStaticMarkup(
      <MarkdownContent mode="streaming">{text}</MarkdownContent>,
    );

    expect(live).toContain("<strong>partial answer</strong>");
    expect(settled).toContain(text);
    expect(settled).not.toContain("<strong>");
  });

  it("turns a project-local Markdown image into an inline actionable preview", () => {
    useSessionStore.setState({ activeProjectRoot: "/workspace/project", activeRemote: null });

    const markup = renderToStaticMarkup(
      <MarkdownContent>{"![Spectrogram](/workspace/project/results/spectro.png)"}</MarkdownContent>,
    );

    expect(markup).toContain('data-local-image="/workspace/project/results/spectro.png"');
    expect(markup).toContain("Spectrogram");
    expect(markup).toContain("Open");
    expect(markup).toContain("Save a Copy");
    expect(markup).toContain("Copy Path");
  });

  it("renders tables as a readable semantic ledger in static and streaming modes", () => {
    const markdown = [
      "| Field | Value |",
      "| --- | --- |",
      "| Vendor ID | `0x17E9` (6121) |",
      "| Connection | Running through USB |",
    ].join("\n");
    const staticMarkup = renderToStaticMarkup(
      <MarkdownContent>{markdown}</MarkdownContent>,
    );
    const streamingMarkup = renderToStaticMarkup(
      <MarkdownContent mode="streaming">{markdown}</MarkdownContent>,
    );
    const mathMarkup = renderToStaticMarkup(
      <MarkdownContent math>{markdown}</MarkdownContent>,
    );

    for (const markup of [staticMarkup, streamingMarkup, mathMarkup]) {
      expect(markup).toContain('data-markdown-table="true"');
      expect(markup).toContain('aria-label="Scrollable table"');
      expect(markup).toContain('class="markdown-data-table"');
      expect(markup).toContain("<thead>");
      expect(markup).toContain("<tbody>");
      expect(markup).toContain('<th dir="auto">Field</th>');
      expect(markup).toContain('<td dir="auto">Vendor ID</td>');
      expect(markup).toContain('<code dir="ltr">0x17E9</code>');
    }

    const incompleteMarkup = renderToStaticMarkup(
      <MarkdownContent mode="streaming" isAnimating>
        {"| Field | Value |\n| --- | --- |\n| Vendor ID | `0x17"}
      </MarkdownContent>,
    );
    expect(incompleteMarkup).toContain('data-markdown-table="true"');
    expect(incompleteMarkup).toContain('<td dir="auto">Vendor ID</td>');
  });

  it("sets per-block dir=auto for Arabic and Farsi text while keeping code dir=ltr", () => {
    const markdown = [
      "# مرحبا بكم",
      "",
      "این یک متن آزمایشی به زبان فارسی است.",
      "",
      "- مورد اول",
      "",
      "> اقتباس عربي",
      "",
      "```ts",
      "const x = 1;",
      "```",
    ].join("\n");

    const markup = renderToStaticMarkup(
      <MarkdownContent>{markdown}</MarkdownContent>,
    );

    expect(markup).toContain('<h1 dir="auto">مرحبا بكم</h1>');
    expect(markup).toContain('<p dir="auto">این یک متن آزمایشی به زبان فارسی است.</p>');
    expect(markup).toContain('<ul dir="auto">');
    expect(markup).toContain('<li dir="auto">مورد اول</li>');
    expect(markup).toContain('<blockquote dir="auto">');
    expect(markup).toContain('<div dir="ltr" class="group/code relative">');
    expect(MARKDOWN_CLASSES).toContain("[&_ul]:ps-5");
    expect(MARKDOWN_CLASSES).toContain("[&_blockquote]:border-s-2");
    expect(MARKDOWN_CLASSES).toContain("[&_blockquote]:ps-3");
  });
});
