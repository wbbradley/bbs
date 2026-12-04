import { createContext, memo, useContext, useEffect, useState, type ReactNode } from "react";
import ReactMarkdown, { type Components, type ExtraProps } from "react-markdown";
import remarkGfm from "remark-gfm";

// Agent text is untrusted. react-markdown builds React elements from the
// Markdown tree and never renders raw HTML (no rehype-raw), so a message can
// format but not script. Links open in a new tab without a referrer.
const components: Components = {
  a: ({ href, children }) => (
    <a href={href} target="_blank" rel="noreferrer noopener">
      {children}
    </a>
  ),
  img: ({ alt }) => <span className="faint">[image{alt ? `: ${alt}` : ""}]</span>,
};

// The text a code block holds, as written: the code element's text without
// the newline Markdown adds after its last line, so a pasted last line doesn't run.
type Node = { type: string; value?: string; children?: Node[] };
const rawText = (n: Node): string => (n.type === "text" ? (n.value ?? "") : (n.children ?? []).map(rawText).join(""));

// Called once a code block's text is on the clipboard.
const Copied = createContext<(() => void) | undefined>(undefined);

function CodeBlock({ node, children }: { children?: ReactNode } & ExtraProps) {
  const onCopied = useContext(Copied);
  const [state, setState] = useState<"idle" | "copied" | "failed">("idle");
  useEffect(() => {
    if (state === "idle") return;
    const t = setTimeout(() => setState("idle"), 1500);
    return () => clearTimeout(t);
  }, [state]);
  const copy = () => {
    const raw = node ? rawText(node as unknown as Node).replace(/\n$/, "") : "";
    // Outside a secure context navigator.clipboard is undefined; starting from a
    // resolved promise turns that, or any synchronous throw, into a failure.
    Promise.resolve()
      .then(() => navigator.clipboard.writeText(raw))
      .then(
        () => {
          setState("copied");
          onCopied?.();
        },
        () => setState("failed"),
      );
  };
  return (
    <div className="code-block">
      <pre>{children}</pre>
      <button type="button" className="btn small code-copy" aria-live="polite" onClick={copy}>
        {state === "copied" ? "Copied" : state === "failed" ? "Copy failed" : "Copy"}
      </button>
    </div>
  );
}

const withCopy: Components = { ...components, pre: CodeBlock };

const safe = (url: string) => (/^(https?:|mailto:|#|\/)/i.test(url) ? url : "");

/** Renders untrusted Markdown. With copyCode, each code block gets a Copy
 * button that puts its raw text on the clipboard, then calls onCopied. */
export const Markdown = memo(function Markdown({
  text,
  copyCode = false,
  onCopied,
}: {
  text: string;
  copyCode?: boolean;
  onCopied?: () => void;
}) {
  return (
    <div className="md">
      <Copied.Provider value={onCopied}>
        <ReactMarkdown remarkPlugins={[remarkGfm]} components={copyCode ? withCopy : components} urlTransform={safe}>
          {text}
        </ReactMarkdown>
      </Copied.Provider>
    </div>
  );
});
