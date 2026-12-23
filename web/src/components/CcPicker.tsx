// D138: `@` in a composer offers people to cc. A pick adds an explicit cc
// chip; the server never reads names out of a body. This BBS's humans and
// agents come from its list (groups are left out: a group is sent to, never
// cc'd); a name at another installation, `NAME@NAMESPACE`, is looked up in
// that installation's directory before anything is sent.
import { useCallback, useRef, useState, type KeyboardEvent, type RefObject } from "react";
import { rpc } from "../api";
import type { Agent, Human } from "../types";

/** Someone of this BBS to offer: shown as `label`, cc'd as `address`. */
export interface Person {
  label: string;
  address: string;
  detail: string;
}

/** One cc of the message being written. */
export interface CcChip {
  /** As the person wrote or picked it. */
  label: string;
  /** What the server is sent; absent until a remote name is checked. */
  address?: string;
  remote?: { alias: string; namespace: string };
  state: "ok" | "checking" | "failed";
  error?: string;
}

/** An entry of the `@` list: someone here, or a name to look up elsewhere. */
export type CcOption = { person: Person } | { remote: { alias: string; namespace: string } };

export interface RemoteEntity {
  namespace: string;
  entity_id: string;
  kind: string;
  lifecycle: string;
}

const REMOTE = /^([^@\s]+)@([^@\s]+)$/;
/** `@NAME` or `@NAME@NAMESPACE` being typed just before the caret. */
const TYPING = /(?:^|\s)@([^\s@]*(?:@[^\s@]*)?)$/;

/** This BBS's humans and live agents, as cc names them. */
export function people(humans: Human[], agents: Agent[]): Person[] {
  return [
    ...humans.map((h) => ({ label: h.name, address: h.name, detail: "human" })),
    ...agents
      .filter((a) => !a.retired)
      .map((a) => ({ label: a.name, address: a.owner ? `${a.name}@${a.owner}` : a.name, detail: a.owner ?? "agent" })),
  ];
}

/** What `@query` offers: up to 8 people here, then a name elsewhere. */
export function options(all: Person[], query: string): CcOption[] {
  const q = query.toLowerCase();
  const here: CcOption[] = all
    .filter((p) => p.label.toLowerCase().includes(q) || p.address.toLowerCase().includes(q))
    .slice(0, 8)
    .map((person) => ({ person }));
  const remote = REMOTE.exec(query);
  if (remote && !all.some((p) => p.address.toLowerCase() === q)) {
    here.push({ remote: { alias: remote[1], namespace: remote[2].toLowerCase() } });
  }
  return here;
}

/**
 * The exact address of `alias` at `namespace`, from that installation's
 * directory. Throws what to tell the person: a group is never cc'd, and a
 * name that could not be checked is not sent.
 */
export async function lookUp(alias: string, namespace: string): Promise<string> {
  const name = `${alias}@${namespace}`;
  let found: RemoteEntity[];
  try {
    const r = await rpc<{ entities: RemoteEntity[] }>("remote_directory", { namespace, alias });
    found = r.entities ?? [];
  } catch (e) {
    const why = e instanceof Error ? e.message : String(e);
    throw new Error(`Could not check that name, ${name}: ${why}. Nothing was sent; retry, or remove it.`);
  }
  const e = found[0];
  if (!e) throw new Error(`${namespace} has no ${alias}. Nothing was sent; remove it.`);
  if (e.kind === "group") throw new Error(`cc_group: ${name} is a group; send to a group, never cc it. Remove it.`);
  if (e.lifecycle === "retired") throw new Error(`${name} is retired. Remove it.`);
  return `id:${e.entity_id}@${e.namespace}`;
}

export interface Cc {
  chips: CcChip[];
  query: string | null;
  offered: CcOption[] | null;
  /** The offered entry Enter or Tab takes. */
  active: number;
  /** After the text changed: what `@` before the caret asks for. */
  edit: (text: string, caret: number) => void;
  /**
   * A key in the text box while the list is open: arrows move, Enter or
   * Tab take the entry, Escape closes it. True when the key was the
   * list's, so the box must not act on it (Enter does not send).
   */
  key: (e: KeyboardEvent) => boolean;
  /** Close the list, as when the box loses focus. */
  close: () => void;
  /** Take an option: the text with the `@query` completed. */
  choose: (o: CcOption) => void;
  remove: (label: string) => void;
  retry: (label: string) => void;
  /**
   * Before sending: check every remote name picked, and give the addresses
   * to send, or null when any could not be checked (nothing should be sent
   * then). Only picks are cc: the text is never read for names.
   */
  settle: () => Promise<string[] | null>;
  clear: () => void;
  /** Start over with these addresses as the cc. */
  set: (addresses: string[]) => void;
}

/** A composer's cc, for its text box `area` whose text `setText` sets. */
export function useCc(area: RefObject<HTMLTextAreaElement | null>, setText: (text: string) => void): Cc {
  const [chips, setChipsState] = useState<CcChip[]>([]);
  const current = useRef<CcChip[]>([]);
  const [query, setQuery] = useState<string | null>(null);
  const [all, setAll] = useState<Person[] | null>(null);
  const loading = useRef<Promise<Person[]> | null>(null);
  const [active, setActive] = useState(0);
  // Checks under way, by label, so a send waits on them rather than asking again.
  const checks = useRef(new Map<string, Promise<void>>());

  const setChips = useCallback((f: (old: CcChip[]) => CcChip[]) => {
    current.current = f(current.current);
    setChipsState(current.current);
  }, []);

  const load = useCallback(() => {
    loading.current ??= rpc<{ agents: Agent[]; humans: Human[] }>("list_agents", { all: false })
      .then((r) => {
        const found = people(r.humans ?? [], r.agents ?? []);
        setAll(found);
        return found;
      })
      .catch(() => {
        loading.current = null;
        return [] as Person[];
      });
    return loading.current;
  }, []);

  const check = useCallback(
    (label: string, remote: { alias: string; namespace: string }) => {
      setChips((old) => old.map((c) => (c.label === label ? { ...c, state: "checking", error: undefined } : c)));
      // Only this check's own entry is removed when it ends: a later check
      // of the same label may have replaced it.
      let done: Promise<void> | undefined = undefined;
      done = (async () => {
        let next: Partial<CcChip>;
        try {
          next = { address: await lookUp(remote.alias, remote.namespace), state: "ok" };
        } catch (e) {
          next = { state: "failed", error: e instanceof Error ? e.message : String(e) };
        }
        if (checks.current.get(label) === done) checks.current.delete(label);
        // A name that turns out to be a cc already listed goes once.
        setChips((old) =>
          old.some((c) => c.label !== label && next.address && c.address === next.address)
            ? old.filter((c) => c.label !== label)
            : old.map((c) => (c.label === label ? { ...c, ...next } : c)),
        );
      })();
      checks.current.set(label, done);
      return done;
    },
    [setChips],
  );

  const add = useCallback(
    (chip: CcChip) => {
      const key = chip.label.toLowerCase();
      if (current.current.some((c) => c.label.toLowerCase() === key || (chip.address && c.address === chip.address))) return false;
      setChips((old) => [...old, chip]);
      return true;
    },
    [setChips],
  );

  const edit = (text: string, caret: number) => {
    const at = TYPING.exec(text.slice(0, caret));
    setQuery(at ? at[1] : null);
    setActive(0);
    if (at) void load();
  };

  const offered = query === null || all === null ? null : options(all, query);

  const choose = (o: CcOption) => {
    const box = area.current;
    const text = box?.value ?? "";
    const caret = box?.selectionStart ?? text.length;
    const label = "person" in o ? o.person.label : `${o.remote.alias}@${o.remote.namespace}`;
    const before = text.slice(0, caret).replace(/@[^\s@]*(?:@[^\s@]*)?$/, `@${label} `);
    setText(before + text.slice(caret));
    setQuery(null);
    if ("person" in o) add({ label: o.person.address, state: "ok", address: o.person.address });
    else if (add({ label, remote: o.remote, state: "checking" })) void check(label, o.remote);
    box?.focus();
  };

  const key = (e: KeyboardEvent) => {
    // Enter that confirms an input method's word is the method's.
    if (!offered || offered.length === 0 || e.nativeEvent.isComposing) return false;
    switch (e.key) {
      case "ArrowDown":
        setActive((i) => (i + 1) % offered.length);
        break;
      case "ArrowUp":
        setActive((i) => (i + offered.length - 1) % offered.length);
        break;
      case "Enter":
      case "Tab":
        if (e.shiftKey || e.metaKey || e.ctrlKey || e.altKey) return false;
        choose(offered[Math.min(active, offered.length - 1)]);
        break;
      case "Escape":
        setQuery(null);
        break;
      default:
        return false;
    }
    e.preventDefault();
    return true;
  };

  const close = () => setQuery(null);

  const remove = (label: string) => {
    setChips((old) => old.filter((c) => c.label !== label));
  };

  const retry = (label: string) => {
    const c = current.current.find((c) => c.label === label);
    if (c?.remote) void check(label, c.remote);
  };

  const settle = async () => {
    await Promise.all(
      current.current
        .filter((c) => c.state !== "ok" && c.remote)
        .map((c) => checks.current.get(c.label) ?? check(c.label, c.remote!)),
    );
    const now = current.current;
    if (now.some((c) => c.state !== "ok" || !c.address)) return null;
    return now.map((c) => c.address!);
  };

  const clear = () => {
    setChips(() => []);
    setQuery(null);
  };

  const set = (addresses: string[]) => setChips(() => addresses.map((a) => ({ label: a, address: a, state: "ok" })));

  return {
    set,
    chips,
    query,
    offered,
    active,
    edit,
    key,
    close,
    choose,
    remove,
    retry,
    settle,
    clear,
  };
}

/** The cc chips and, while `@` is typed, what it offers. */
export function CcField({ cc, disabled }: { cc: Cc; disabled?: boolean }) {
  return (
    <>
      {cc.offered !== null && cc.offered.length > 0 && (
        <ul className="cc-options" role="listbox" aria-label="Cc someone">
          {cc.offered.map((o, i) =>
            "person" in o ? (
              <li key={`p:${o.person.address}`}>
                <button
                  className={`link${i === cc.active ? " active" : ""}`}
                  role="option"
                  aria-selected={i === cc.active}
                  disabled={disabled}
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() => cc.choose(o)}
                >
                  {o.person.label}
                </button>
                <span className="faint"> · {o.person.detail}</span>
              </li>
            ) : (
              <li key={`r:${o.remote.alias}@${o.remote.namespace}`}>
                <button
                  className={`link${i === cc.active ? " active" : ""}`}
                  role="option"
                  aria-selected={i === cc.active}
                  disabled={disabled}
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() => cc.choose(o)}
                >
                  {o.remote.alias}@{o.remote.namespace}
                </button>
                <span className="faint"> · look up in {o.remote.namespace}'s directory</span>
              </li>
            ),
          )}
        </ul>
      )}
      {cc.chips.length > 0 && (
        <div className="cc-chips" aria-label="Cc">
          <span className="faint">cc </span>
          {cc.chips.map((c) => (
            <span key={c.label} className={`chip${c.state === "failed" ? " failed" : ""}`}>
              {c.label}
              {c.state === "checking" && <span className="faint"> (checking…)</span>}
              {c.state === "failed" && c.remote && (
                <button type="button" disabled={disabled} onClick={() => cc.retry(c.label)} aria-label={`Retry ${c.label}`}>
                  retry
                </button>
              )}
              <button type="button" disabled={disabled} onClick={() => cc.remove(c.label)} aria-label={`Remove ${c.label}`}>
                ×
              </button>
            </span>
          ))}
          {cc.chips
            .filter((c) => c.error)
            .map((c) => (
              <div key={`e:${c.label}`} className="notice error" role="alert">
                {c.error}
              </div>
            ))}
        </div>
      )}
    </>
  );
}
