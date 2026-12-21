// D138: reply to everyone a message went to. The server plans it: in a Hub
// group, a follow-up in the thread, cc'ing the original sender and cc; else
// a reply to the sender with the others as cc, quoting the message for a cc
// who never got it. When reply-all is not offered it says why, and a plain
// reply is offered instead.
import { useRef, useState } from "react";
import { rpc } from "../api";
import { CcField, useCc } from "./CcPicker";

export interface PlanReplyResponse {
  to: string;
  cc: string[];
  quote: string;
  group: { namespace: string; entity_id: string } | null;
  thread_root: string;
  in_reply_to: string;
  offer: string;
}

type State =
  | { kind: "closed" }
  | { kind: "planning" }
  | { kind: "planned"; plan: PlanReplyResponse }
  | { kind: "sent"; note: string };

export function ReplyAll({ id }: { id: number }) {
  const [state, setState] = useState<State>({ kind: "closed" });
  const [body, setBody] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const box = useRef<HTMLTextAreaElement>(null);
  const cc = useCc(box, setBody);

  const open = async () => {
    setState({ kind: "planning" });
    setError(null);
    try {
      const plan = await rpc<PlanReplyResponse>("plan_reply", { message_id: id, all: true });
      cc.set(plan.cc ?? []);
      setState({ kind: "planned", plan });
    } catch (e) {
      setState({ kind: "closed" });
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const send = async (plan: PlanReplyResponse) => {
    setBusy(true);
    setError(null);
    try {
      // A cc that could not be checked holds the reply; its chip says why.
      const list = await cc.settle();
      if (list === null) return;
      const withCc = list.length > 0 ? { cc: list } : {};
      const shown = list.length > 0 ? ` cc ${list.join(", ")}` : "";
      if (plan.group && !plan.offer) {
        await rpc("hub_group_post", {
          group: plan.group,
          sender: "",
          body,
          thread_root: plan.thread_root,
          ...(plan.in_reply_to ? { in_reply_to: plan.in_reply_to } : {}),
          ...withCc,
        });
        setState({ kind: "sent", note: `Replied to all in thread ${plan.thread_root}${shown}.` });
      } else {
        // The quote follows the cc as sent, not as first planned: a cc
        // added since may never have had the message, and one removed
        // needs none.
        const now = await rpc<PlanReplyResponse>("plan_reply", { message_id: id, ...withCc });
        await rpc("send", { reply_to: id, body: `${now.quote ?? ""}${body}`, ...withCc });
        setState({ kind: "sent", note: `Replied to ${plan.to}${shown}.` });
      }
      setBody("");
      cc.clear();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const close = () => {
    setState({ kind: "closed" });
    setBody("");
    setError(null);
    cc.clear();
  };

  return (
    <div className="msg-actions">
      {(state.kind === "closed" || state.kind === "sent") && (
        <button className="link" onClick={open}>
          Reply all
        </button>
      )}
      {state.kind === "sent" && <span className="faint"> · {state.note}</span>}
      {state.kind === "planning" && <span className="faint">Planning the reply…</span>}
      {state.kind === "planned" && (
        <div className="reply-all">
          {state.plan.offer ? (
            <div className="notice">
              {state.plan.offer}. Nothing is sent as a reply-all; this sends a plain reply to {state.plan.to}.
            </div>
          ) : (
            <div className="faint">
              {state.plan.group
                ? `In thread ${state.plan.thread_root} of ${state.plan.to}`
                : `To ${state.plan.to}`}
            </div>
          )}
          {state.plan.quote && <div className="quote faint">{state.plan.quote}</div>}
          <CcField cc={cc} disabled={busy} />
          <textarea
            ref={box}
            className="textarea"
            aria-label="Reply"
            value={body}
            onChange={(e) => {
              setBody(e.target.value);
              cc.edit(e.target.value, e.target.selectionStart);
            }}
            onBlur={() => cc.close()}
            onKeyDown={(e) => {
              cc.key(e);
            }}
            rows={3}
          />
          <div>
            <button className="btn primary small" disabled={busy || !body.trim()} onClick={() => send(state.plan)}>
              {state.plan.offer ? "Send plain reply" : "Send to all"}
            </button>{" "}
            <button className="btn small ghost" disabled={busy} onClick={close}>
              Cancel
            </button>
          </div>
        </div>
      )}
      {error && <div className="notice error">{error}</div>}
    </div>
  );
}
