import { act, fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";

vi.mock("./api", () => import("./test/fakeApi"));

import { SettingsPage } from "./pages/Settings";
import { PrefsProvider, THEMES } from "./store";
import css from "./styles.css?raw";
import { Board } from "./test/setup";

it("applies a color scheme chosen in Settings and keeps it in this browser", async () => {
  render(<PrefsProvider><Board><SettingsPage openNav={() => {}} /></Board></PrefsProvider>);
  await act(async () => {});
  const menu = screen.getByRole("combobox", { name: "Color scheme" }) as HTMLSelectElement;
  expect(menu.value).toBe("dark");
  for (const theme of Object.keys(THEMES).reverse()) {
    await act(async () => fireEvent.change(menu, { target: { value: theme } }));
    expect(document.documentElement.dataset.theme).toBe(theme);
    expect(JSON.parse(localStorage.getItem("bbs-prefs")!).theme).toBe(theme);
  }
});

it("gives every scheme the same set of colors", () => {
  const colors = (selector: string) =>
    [...css.split(`${selector} {`)[1].split("}")[0].matchAll(/--([\w-]+): #/g)].map((m) => m[1]).sort();
  const base = colors(":root");
  for (const theme of Object.keys(THEMES).filter((t) => t !== "dark")) {
    expect(colors(`:root[data-theme="${theme}"]`)).toEqual(base);
  }
});
