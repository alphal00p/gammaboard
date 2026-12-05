import { useState } from "react";
import { TextField } from "@mui/material";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, test, vi } from "vitest";
import SearchableSelect from "./SearchableSelect";
import { usePolledResource } from "../../hooks/usePolledResource";
import { WorkspaceActivity } from "./workspaceContext";

afterEach(() => { cleanup(); vi.useRealTimers(); });
const tick = async (ms = 0) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
const options = () => Array.from({ length: 40 }, (_, id) => ({ id, label: `item ${id}` }));
function Harness({ fetchResource, show = true, active = true }) {
  const { data } = usePolledResource({ initialData: [], fetchResource, pollMs: 1000 });
  const [selected, select] = useState(0);
  return <>
    <output aria-label="Data">{data[0]?.revision}</output>
    <output aria-label="Chosen">{selected}</output>
    <WorkspaceActivity.Provider value={active}>
      {show && <SearchableSelect options={data} value={data.find((row) => row.id === selected) ?? null}
        isOptionEqualToValue={(a, b) => a.id === b.id} getOptionKey={(row) => row.id}
        onChange={(_, value) => select(value.id)}
        renderInput={(params) => <TextField {...params} label="Pick" />} />}
    </WorkspaceActivity.Provider>
  </>;
}
test.each(["mouse", "keyboard"])("polling preserves %s highlight, scroll and selection", async (mode) => {
  vi.useFakeTimers();
  let revision = 0;
  const fetchResource = vi.fn(async () => options().map((row) => ({ ...row, revision: ++revision })));
  render(<Harness fetchResource={fetchResource} />);
  await tick();
  const input = screen.getByRole("combobox", { name: "Pick" });
  fireEvent.focus(input);
  fireEvent.mouseDown(input);
  if (mode === "mouse") fireEvent.mouseMove(screen.getByRole("option", { name: "item 25" }));
  else for (let i = 0; i < 25; i++) fireEvent.keyDown(input, { key: "ArrowDown" });
  const highlight = input.getAttribute("aria-activedescendant");
  const list = screen.getByRole("listbox");
  list.scrollTop = 400;
  await tick(5000);
  expect(fetchResource).toHaveBeenCalledTimes(6);
  expect(screen.getByLabelText("Data")).toHaveTextContent("201");
  expect(input.getAttribute("aria-activedescendant")).toBe(highlight);
  expect(list.scrollTop).toBe(400);
  expect(screen.getByRole("option", { name: "item 25" })).toHaveClass("Mui-focused");
  fireEvent.keyDown(input, { key: "Enter" });
  expect(screen.getByLabelText("Chosen")).toHaveTextContent("25");
});
test("opening does not abort a request and polling does not overwrite typed input", async () => {
  vi.useFakeTimers();
  let finish, signal;
  const fetchResource = vi.fn().mockResolvedValueOnce(options())
    .mockImplementationOnce((s) => { signal = s; return new Promise((resolve) => { finish = resolve; }); });
  render(<Harness fetchResource={fetchResource} />);
  await tick(1000);
  const input = screen.getByRole("combobox", { name: "Pick" });
  fireEvent.focus(input);
  fireEvent.mouseDown(input);
  fireEvent.change(input, { target: { value: "item 2" } });
  fireEvent.mouseMove(screen.getByRole("option", { name: "item 25" }));
  expect(signal.aborted).toBe(false);
  await act(async () => finish(options()));
  expect(input).toHaveValue("item 2");
  expect(screen.getByRole("option", { name: "item 25" })).toHaveClass("Mui-focused");
  fireEvent.keyDown(input, { key: "Enter" });
  expect(screen.getByLabelText("Chosen")).toHaveTextContent("25");
});
test.each(["hidden", "unmounted"])("%s dropdowns close without changing polling", async (mode) => {
  vi.useFakeTimers();
  const fetchResource = vi.fn().mockResolvedValue(options());
  const { rerender } = render(<Harness fetchResource={fetchResource} />);
  await tick();
  fireEvent.mouseDown(screen.getByRole("combobox", { name: "Pick" }));
  rerender(<Harness fetchResource={fetchResource} show={mode !== "unmounted"} active={mode !== "hidden"} />);
  await tick(1000);
  expect(fetchResource).toHaveBeenCalledTimes(2);
  expect(screen.queryByRole("listbox")).not.toBeInTheDocument();
});
test("actual selection and label changes still update the input", () => {
  const View = ({ value }) => <SearchableSelect options={[value]} value={value}
    isOptionEqualToValue={(a, b) => a.id === b.id}
    renderInput={(params) => <TextField {...params} label="Pick" />} />;
  const { rerender } = render(<View value={{ id: 1, label: "old" }} />);
  rerender(<View value={{ id: 1, label: "renamed" }} />);
  expect(screen.getByRole("combobox")).toHaveValue("renamed");
  rerender(<View value={{ id: 2, label: "another" }} />);
  expect(screen.getByRole("combobox")).toHaveValue("another");
});
