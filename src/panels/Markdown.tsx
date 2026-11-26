// Markdown-lite renderer for assistant text (paragraphs, headings, bold, italic, inline code, code blocks, lists).
// Parsing is pure (state/insights.ts) and memoised per text; no HTML is ever injected.

import { memo, useMemo } from "react";
import { parseMarkdown, type Inline } from "../state/insights.ts";

function Inlines({ inl }: { inl: Inline[] }) {
  return (
    <>
      {inl.map((x, i) =>
        x.t === "b" ? (
          <strong key={i}>{x.s}</strong>
        ) : x.t === "i" ? (
          <em key={i}>{x.s}</em>
        ) : x.t === "code" ? (
          <code key={i}>{x.s}</code>
        ) : (
          <span key={i}>{x.s}</span>
        ),
      )}
    </>
  );
}

export const Markdown = memo(function Markdown({ text }: { text: string }) {
  const blocks = useMemo(() => parseMarkdown(text), [text]);
  return (
    <div className="md">
      {blocks.map((b, i) => {
        switch (b.type) {
          case "p":
            return (
              <p key={i}>
                <Inlines inl={b.inl} />
              </p>
            );
          case "h":
            return (
              <p key={i} className="md-h">
                <Inlines inl={b.inl} />
              </p>
            );
          case "code":
            return <pre key={i}>{b.text}</pre>;
          case "ul":
          case "ol": {
            const L = b.type;
            return (
              <L key={i}>
                {b.items.map((it, k) => (
                  <li key={k}>
                    <Inlines inl={it} />
                  </li>
                ))}
              </L>
            );
          }
          default:
            return null;
        }
      })}
    </div>
  );
});
