import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { LaterDrawer } from "./components/LaterDrawer";
import { laterFor } from "./store";
import { Board, INFO } from "./test/setup";
import type { LaterMessage, ServerInfo } from "./types";
import { loadDraft } from "./util";

const WITH_LATER = { ...INFO, capabilities: [...INFO.capabilities, "later-queue.v1"] } as unknown as ServerInfo;

/** A server's queue: list, add, send and delete answered from `saved`. */
function server(saved: LaterMessage[]) {
  let revision = 0;
  let next = 100;
  const sent: string[] = [];
  const drop = (id: unknown) => {
    const i = saved.findIndex((m) => m.id === id);
    if (i < 0) throw new Error(`no saved message ${id}; it was already sent or discarded`);
    return saved.splice(i, 1)[0];
  };
  api.auto.set("list_later", () => ({ messages: [...saved], revision }));
  api.auto.set("add_later", (req) => {
    const m: LaterMessage = {
      id: next++,
      agent_id: req.agent_id as number,
      agent: "Mateo",
      retired: false,
      body: req.body as string,
      created_at: "2026-12-11T12:00:00Z",
    };
    saved.push(m);
    return { message: m, revision: ++revision };
  });
  api.auto.set("send_later", (req) => {
    sent.push(drop(req.id).body);
    return { sent: { to: "Mateo", id: 1 }, revision: ++revision };
  });
  api.auto.set("delete_later", (req) => {
    drop(req.id);
    return { revision: ++revision };
  });
  return { saved, sent };
}

const message = (id: number, body: string, agent_id = 7): LaterMessage => ({
  id,
  agent_id,
  agent: "Mateo",
  retired: false,
  body,
  created_at: "2026-12-11T11:00:00Z",
});

function drawer() {
  render(
    <Board info={WITH_LATER}>
      <LaterDrawer agentId={7} agent="Mateo" onClose={() => {}} />
    </Board>,
  );
}

beforeEach(() => {
  api.reset();
  localStorage.clear();
});
afterEach(cleanup);

/** Let the answered calls, all already settled, land on the page. */
const settle = () => act(async () => {});

describe("later queue", () => {
  it("lists only this agent's saved messages, and saves a new one", async () => {
    const s = server([message(1, "after the release"), message(2, "for someone else", 9)]);
    drawer();
    await settle();
    expect(screen.getByText("after the release")).toBeTruthy();
    expect(screen.queryByText("for someone else")).toBeNull();
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "then the docs" } });
    expect(loadDraft("later:7")).toBe("then the docs");
    fireEvent.click(screen.getByText("Save for later"));
    await settle();
    expect(screen.getByText("then the docs")).toBeTruthy();
    expect(s.saved.map((m) => m.body)).toEqual(["after the release", "for someone else", "then the docs"]);
    expect((screen.getByRole("textbox") as HTMLTextAreaElement).value).toBe("");
    expect(loadDraft("later:7")).toBe("");
  });

  it("sends a message as a DM and removes it; delete discards one", async () => {
    const s = server([message(1, "send me"), message(2, "drop me")]);
    drawer();
    await settle();
    expect(screen.getByText("send me")).toBeTruthy();
    fireEvent.click(screen.getAllByText("Send")[0]);
    await settle();
    expect(screen.queryByText("send me")).toBeNull();
    expect(s.sent).toEqual(["send me"]);
    fireEvent.click(screen.getByText("Delete"));
    await settle();
    expect(screen.queryByText("drop me")).toBeNull();
    expect(s.sent).toEqual(["send me"]);
    expect(s.saved).toEqual([]);
  });

  it("shows why a send failed, and lists again so a message sent elsewhere goes", async () => {
    const s = server([message(1, "sent in another tab")]);
    drawer();
    await settle();
    expect(screen.getByText("sent in another tab")).toBeTruthy();
    // Another tab sends it first.
    s.saved.splice(0, 1);
    fireEvent.click(screen.getByText("Send"));
    await settle();
    expect(screen.getByText(/already sent or discarded/)).toBeTruthy();
    expect(screen.queryByText("sent in another tab")).toBeNull();
  });

  it("sends once on a double click", async () => {
    server([message(1, "only once")]);
    api.auto.delete("send_later");
    drawer();
    await settle();
    expect(screen.getByText("only once")).toBeTruthy();
    const send = screen.getByText("Send");
    fireEvent.click(send);
    fireEvent.click(send);
    expect(api.pending("send_later")).toHaveLength(1);
    await act(async () => api.take("send_later").resolve({ sent: { to: "Mateo", id: 1 }, revision: 1 }));
  });

  it("never offers Send for a retired agent's message", async () => {
    server([{ ...message(1, "too late"), retired: true }]);
    drawer();
    await settle();
    expect(screen.getByText("too late")).toBeTruthy();
    expect((screen.getByText("Send") as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByText("Delete") as HTMLButtonElement).disabled).toBe(false);
  });

  it("lists again when the summary's later revision grows", async () => {
    const s = server([]);
    drawer();
    await settle();
    expect(screen.getByText(/Nothing saved/)).toBeTruthy();
    s.saved.push(message(5, "saved in another browser"));
    api.auto.set("list_later", () => ({ messages: [...s.saved], revision: 3 }));
    await act(async () => api.stream("summary").push({ agents: [], notes_revision: 0, later_revision: 3 }));
    expect(screen.getByText("saved in another browser")).toBeTruthy();
  });

  it("counts an agent's saved messages", () => {
    const later = [message(1, "a"), message(2, "b"), message(3, "c", 9)];
    expect(laterFor(later, 7)).toBe(2);
    expect(laterFor(later, null)).toBe(0);
    expect(laterFor(null, 7)).toBe(0);
  });
});
