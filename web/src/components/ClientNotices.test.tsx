import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
vi.mock("../api", () => import("../test/fakeApi"));
import * as api from "../test/fakeApi";
import { ClientNotices } from "./ClientNotices";

beforeEach(() => api.reset());
afterEach(cleanup);

const box = () => screen.getByRole("checkbox") as HTMLInputElement;

it("reads the server's setting and turns notices off and on", async () => {
  render(<ClientNotices />);
  expect(box().disabled).toBe(true);
  const read = api.take("client_notices");
  expect(read.req).toEqual({});
  await act(async () => read.resolve({ enabled: true }));
  expect(box().checked).toBe(true);
  fireEvent.click(box());
  const off = api.take("client_notices");
  expect(off.req).toEqual({ enabled: false });
  await act(async () => off.resolve({ enabled: false }));
  expect(box().checked).toBe(false);
  fireEvent.click(box());
  const on = api.take("client_notices");
  expect(on.req).toEqual({ enabled: true });
  await act(async () => on.resolve({ enabled: true }));
  expect(box().checked).toBe(true);
});

it("keeps the setting and shows the error when a change fails", async () => {
  render(<ClientNotices />);
  await act(async () => api.take("client_notices").resolve({ enabled: true }));
  fireEvent.click(box());
  await act(async () => api.take("client_notices").reject(new Error("offline")));
  expect(screen.getByRole("alert").textContent).toContain("offline");
  expect(box().checked).toBe(true);
});
