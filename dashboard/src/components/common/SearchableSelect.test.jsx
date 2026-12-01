import { useState } from "react";
import { TextField } from "@mui/material";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, test, vi } from "vitest";
import SearchableSelect from "./SearchableSelect";
import { usePolledResource } from "../../hooks/usePolledResource";
import { dropdownIsActive } from "../../hooks/dropdownActivity";
import { WorkspaceActivity } from "./workspaceContext";

afterEach(() => { cleanup(); vi.useRealTimers(); });
const tick = async (ms = 0) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });

function Harness({ fetchResource, show = true, active = true }) {
  const { data } = usePolledResource({ initialData: [], fetchResource, pollMs: 1000 });
  const [selected, select] = useState(null);
  return <>
    <output aria-label="Data">{data.join(",")}</output>
    <output aria-label="Chosen">{selected}</output>
    <WorkspaceActivity.Provider value={active}>
      {show && <SearchableSelect options={data} value={selected} onChange={(_, value) => select(value)}
        renderInput={(params) => <TextField {...params} label="Pick" />} />}
    </WorkspaceActivity.Provider>
  </>;
}

test("polling pauses while hovering results and resumes after selection", async () => {
  vi.useFakeTimers();
  const fetchResource = vi.fn().mockResolvedValue(["first", "second"]);
  render(<Harness fetchResource={fetchResource} />);
  await tick();
  const input = screen.getByRole("combobox", { name: "Pick" });
  fireEvent.mouseDown(input);
  const second = screen.getByRole("option", { name: "second" });
  fireEvent.mouseMove(second);
  const highlight = input.getAttribute("aria-activedescendant");
  expect(dropdownIsActive()).toBe(true);
  await tick(5000);
  expect(fetchResource).toHaveBeenCalledTimes(1);
  expect(input.getAttribute("aria-activedescendant")).toBe(highlight);
  expect(second).toHaveClass("Mui-focused");
  fireEvent.click(second);
  await tick();
  expect(screen.getByLabelText("Chosen")).toHaveTextContent("second");
  expect(fetchResource).toHaveBeenCalledTimes(2);
  expect(dropdownIsActive()).toBe(false);
});

test("opening aborts an in-flight snapshot and ignores its late result", async () => {
  vi.useFakeTimers();
  let finish, signal;
  const fetchResource = vi.fn().mockResolvedValueOnce(["saved"])
    .mockImplementationOnce((s) => { signal = s; return new Promise((resolve) => { finish = resolve; }); })
    .mockResolvedValue(["fresh"]);
  render(<Harness fetchResource={fetchResource} />);
  await tick(1000);
  const input = screen.getByRole("combobox", { name: "Pick" });
  fireEvent.mouseDown(input);
  expect(signal.aborted).toBe(true);
  await act(async () => finish(["stale"]));
  expect(screen.getByLabelText("Data")).toHaveTextContent("saved");
  expect(screen.getByRole("option", { name: "saved" })).toBeVisible();
  fireEvent.keyDown(input, { key: "Escape" });
  await tick();
  expect(screen.getByLabelText("Data")).toHaveTextContent("fresh");
});

test.each(["hidden", "unmounted"])("%s dropdowns release the polling pause", async (mode) => {
  vi.useFakeTimers();
  const fetchResource = vi.fn().mockResolvedValue(["saved"]);
  const { rerender } = render(<Harness fetchResource={fetchResource} />);
  await tick();
  fireEvent.mouseDown(screen.getByRole("combobox", { name: "Pick" }));
  expect(dropdownIsActive()).toBe(true);
  rerender(<Harness fetchResource={fetchResource} show={mode !== "unmounted"} active={mode !== "hidden"} />);
  await tick();
  expect(dropdownIsActive()).toBe(false);
  expect(fetchResource).toHaveBeenCalledTimes(2);
  expect(screen.queryByRole("listbox")).not.toBeInTheDocument();
});

test("closing one dropdown does not release another open dropdown", () => {
  const View = ({ left, right }) => <>
    <SearchableSelect open={left} options={[]} renderInput={(params) => <TextField {...params} label="Left" />} />
    <SearchableSelect open={right} options={[]} renderInput={(params) => <TextField {...params} label="Right" />} />
  </>;
  const { rerender } = render(<View left right />);
  expect(dropdownIsActive()).toBe(true);
  rerender(<View left={false} right />);
  expect(dropdownIsActive()).toBe(true);
  rerender(<View left={false} right={false} />);
  expect(dropdownIsActive()).toBe(false);
});
