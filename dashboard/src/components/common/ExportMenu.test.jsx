import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { expect, test, vi } from "vitest";
import ExportMenu from "./ExportMenu";
import { openExport, chooseFormat } from "../../testUtils/exportMenu";

test("multiple formats share one export view with retryable errors and stable page controls", async () => {
  let fail;
  const onExport = vi.fn(() => new Promise((_, reject) => { fail = reject; }));
  render(<ExportMenu title="Export result" formats={["json", "csv"]} onExport={onExport} />);
  expect(screen.getAllByRole("button")).toHaveLength(1);
  const menu = openExport("Export result");
  chooseFormat(menu, "CSV");
  fireEvent.click(menu.getByRole("button", { name: "Download" }));
  expect(onExport).toHaveBeenCalledWith("csv");
  expect(menu.getByRole("button", { name: "Download" })).toBeDisabled();
  expect(menu.getByRole("status")).toHaveTextContent("Preparing export");
  await act(async () => fail(new Error("Export unavailable")));
  expect(menu.getByRole("alert")).toHaveTextContent("Export unavailable");
  onExport.mockResolvedValue(undefined);
  fireEvent.click(menu.getByRole("button", { name: "Download" }));
  await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
  expect(onExport).toHaveBeenCalledTimes(2);
});

test("a sole format without extra options downloads directly", async () => {
  const onExport = vi.fn();
  render(<ExportMenu title="Export definition" formats={["json"]} onExport={onExport} />);
  fireEvent.click(screen.getByRole("button", { name: "Export definition" }));
  await waitFor(() => expect(onExport).toHaveBeenCalledWith("json"));
  expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
});
