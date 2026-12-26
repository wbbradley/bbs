// origins.v1: which device a message or an agent came from.
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import * as api from "./test/fakeApi";
import { DevicesButton } from "./components/Devices";
import { MessageView } from "./components/MessageView";
import { Board, INFO } from "./test/setup";
import type { Message, ServerInfo } from "./types";

const WITH = { ...INFO, capabilities: [...INFO.capabilities, "origins.v1"] } as ServerInfo;
const flush = () => act(async () => {});
const message = (extra: Partial<Message>) =>
  ({
    id: 1,
    created_at: "2026-12-26T10:00:00Z",
    from_kind: 1,
    from_name: "Mateo",
    from_owner: "ada",
    to_name: "ada",
    read_at: "2026-12-26T10:00:00Z",
    body: "hello",
    ...extra,
  }) as Message;

beforeEach(() => {
  api.reset();
  localStorage.clear();
});
afterEach(cleanup);

it("names the device an agent's message came from, and its address", async () => {
  const view = (m: Message) => <MessageView m={m} me="ada" mode={{ kind: "agent", agent: "Mateo" }} />;
  const { rerender } = render(view(message({ origin_address: "100.64.0.9", origin_device: "obsidian" })));
  expect(screen.getByText("from obsidian · 100.64.0.9")).toBeTruthy();
  rerender(view(message({ origin_address: "10.0.0.1", origin_device: null })));
  expect(screen.getByText("from 10.0.0.1")).toBeTruthy();
  rerender(view(message({})));
  expect(screen.queryByText(/^from /)).toBeNull();
});

it("lists an agent's devices", async () => {
  render(
    <Board info={WITH}>
      <DevicesButton agent={{ id: 7, name: "Mateo" }} />
    </Board>,
  );
  await flush();
  fireEvent.click(screen.getByRole("button", { name: "Devices" }));
  const call = api.take("list_origins");
  expect(call.req).toEqual({ agent_id: 7 });
  const seen = { kind: 1, name: "Mateo", first_seen: "2026-12-26T10:00:00Z", last_seen: "2026-12-26T10:00:00Z" };
  await act(async () =>
    call.resolve({
      origins: [
        { ...seen, address: "100.64.0.9", device: "obsidian" },
        { ...seen, address: "10.0.0.1", device: null },
      ],
    }),
  );
  expect(screen.getByText("obsidian")).toBeTruthy();
  expect(screen.getByText("unknown")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Close" }));
  expect(screen.queryByRole("dialog")).toBeNull();
});

it("offers no devices on an older server", async () => {
  render(
    <Board>
      <DevicesButton />
    </Board>,
  );
  await flush();
  expect(screen.queryByRole("button", { name: "Devices" })).toBeNull();
});
