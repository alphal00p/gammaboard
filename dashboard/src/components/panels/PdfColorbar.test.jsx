import { fireEvent, render, screen } from "@testing-library/react";
import { expect, test, vi } from "vitest";
import PdfColorbar from "./PdfColorbar";

const density = { kind: "target", log: true, palette: "Viridis", limits: { min: 0, max: 2, auto: { zmin: 0, zmax: 2 } } };
const open = (model = density) => {
  const onLimits = vi.fn();
  render(<PdfColorbar model={model} linked onLink={vi.fn()} onLimits={onLimits} />);
  fireEvent.click(screen.getByRole("button", { name: `${model.kind} color limits` }));
  return onLimits;
};

test("logarithmic range slider and density-unit fields update each other", () => {
  const onLimits = open();
  expect(screen.getByRole("button", { name: "target color limits", hidden: true })).toHaveTextContent("1e0");
  expect(screen.getByRole("button", { name: "target color limits", hidden: true })).toHaveTextContent("1e2");
  const min = screen.getByRole("textbox", { name: "Min" });
  const max = screen.getByRole("textbox", { name: "Max" });
  fireEvent.change(screen.getByRole("slider", { name: "Min color limit" }), { target: { value: 500 } });
  expect(min).toHaveValue("10"); // Halfway from 1 to 100 is 10 on a logarithmic scale.
  fireEvent.change(max, { target: { value: "1000" } });
  expect(screen.getByRole("slider", { name: "Max color limit" })).toHaveAttribute("aria-valuetext", "1000");
  expect(Number(screen.getByRole("slider", { name: "Min color limit" }).getAttribute("aria-valuenow"))).toBeCloseTo(1000 / 3);
  fireEvent.change(screen.getByRole("slider", { name: "Max color limit" }), { target: { value: 667 } });
  expect(max).toHaveValue("100");
  fireEvent.click(screen.getByRole("button", { name: "Apply" }));
  expect(onLimits.mock.calls[0][0].min).toBeCloseTo(10);
  expect(onLimits.mock.calls[0][0].max).toBeCloseTo(10 ** 2.001);
});

test("linear range selection uses arithmetic spacing", () => {
  open({ ...density, log: false, limits: { min: 1, max: 101 } });
  fireEvent.change(screen.getByRole("slider", { name: "Min color limit" }), { target: { value: 500 } });
  expect(screen.getByRole("textbox", { name: "Min" })).toHaveValue("51");
});

test("asymmetric mismatch ranges share the two-sided zero-centered mapping", () => {
  const onLimits = open({ kind: "mismatch", metric: "log_ratio", limits: { min: -1, max: 10 } });
  fireEvent.change(screen.getByRole("slider", { name: "Min color limit" }), { target: { value: 250 } });
  fireEvent.change(screen.getByRole("slider", { name: "Max color limit" }), { target: { value: 750 } });
  expect(screen.getByRole("textbox", { name: "Min" })).toHaveValue("-0.5");
  expect(screen.getByRole("textbox", { name: "Max" })).toHaveValue("5");
  fireEvent.click(screen.getByRole("button", { name: "Apply" }));
  expect(onLimits).toHaveBeenCalledWith({ min: -0.5, max: 5 });
});

test("compact field display retains untouched full-precision bounds", () => {
  const onLimits = open({ ...density, log: false, limits: { min: 0.00123456789, max: 987654321 } });
  expect(screen.getByRole("textbox", { name: "Min" })).toHaveValue("0.00123");
  expect(screen.getByRole("textbox", { name: "Max" })).toHaveValue("9.88e8");
  fireEvent.click(screen.getByRole("button", { name: "Apply" }));
  expect(onLimits).toHaveBeenCalledWith({ min: 0.00123456789, max: 987654321 });
});

test("invalid log limits are rejected and Auto clears manual limits", () => {
  const onLimits = open();
  fireEvent.change(screen.getByRole("textbox", { name: "Min" }), { target: { value: "0" } });
  fireEvent.click(screen.getByRole("button", { name: "Apply" }));
  expect(screen.getByRole("alert")).toHaveTextContent("both positive");
  expect(onLimits).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Auto" }));
  expect(onLimits).toHaveBeenCalledWith(null);
});
