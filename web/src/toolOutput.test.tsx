import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { ToolRun } from "./components/ActivityView";

afterEach(cleanup);

const call = (output: string) => ({
  kind: "tool" as const, id: 1, at: "2026-12-10T12:00:00Z", callId: "a", name: "cargo test", status: "failed", took: "1.0s", output,
});

describe("tool result", () => {
  it("is hidden until the line is opened", () => {
    render(<ToolRun calls={[call("error[E0063]: missing field")]} />);
    expect(screen.queryByText(/E0063/)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Show result" }));
    expect(screen.getByText(/E0063/).tagName).toBe("PRE");
    fireEvent.click(screen.getByRole("button", { name: "Hide result" }));
    expect(screen.queryByText(/E0063/)).toBeNull();
  });

  it("offers nothing to open when this human was not sent a result", () => {
    render(<ToolRun calls={[call("")]} />);
    expect(screen.queryByRole("button")).toBeNull();
  });
});
