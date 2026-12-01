import { useState } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, test, vi } from "vitest";
import TemplateSelect from "./TemplateSelect";
import { dropdownIsActive } from "../../hooks/dropdownActivity";

afterEach(cleanup);
const templates = ["sample.toml", "physics/lo/sample.toml", "physics/nlo/sample.toml", "workers/local.toml"];
function Harness({ initial = "", onChange = () => {} }) {
  const [value, setValue] = useState(initial);
  return <TemplateSelect templates={templates} value={value} onChange={(next) => { onChange(next); setValue(next); }} />;
}

test("folders expand without selecting a template, and leaf selection retains its full path", () => {
  const changed = vi.fn();
  render(<Harness onChange={changed} />);
  const input = screen.getByRole("combobox", { name: "Template" });
  fireEvent.mouseDown(input);
  expect(dropdownIsActive()).toBe(true);
  expect(screen.queryByRole("option", { name: "physics/nlo/sample.toml" })).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("option", { name: "Expand folder physics" }));
  fireEvent.click(screen.getByRole("option", { name: "Expand folder physics/nlo" }));
  expect(changed).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("option", { name: "physics/nlo/sample.toml" }));
  expect(changed).toHaveBeenCalledWith("physics/nlo/sample.toml");
  expect(input).toHaveValue("physics/nlo/sample.toml");
  expect(dropdownIsActive()).toBe(false);
});

test("search matches folder paths and distinguishes duplicate filenames", () => {
  const changed = vi.fn();
  render(<Harness onChange={changed} />);
  const input = screen.getByRole("combobox", { name: "Template" });
  fireEvent.change(input, { target: { value: "physics sample" } });
  expect(screen.getAllByRole("option")).toHaveLength(2);
  expect(screen.getByRole("option", { name: "physics/lo/sample.toml" })).toHaveTextContent("physics/lo");
  expect(screen.getByRole("option", { name: "physics/nlo/sample.toml" })).toHaveTextContent("physics/nlo");
  expect(changed).not.toHaveBeenCalled();
  fireEvent.change(input, { target: { value: "physics/nlo" } });
  fireEvent.keyDown(input, { key: "ArrowDown" });
  fireEvent.keyDown(input, { key: "Enter" });
  expect(changed).toHaveBeenCalledWith("physics/nlo/sample.toml");
});

test("opening a remembered selection expands its ancestors and Custom remains available", () => {
  const changed = vi.fn();
  render(<Harness initial="physics/lo/sample.toml" onChange={changed} />);
  const input = screen.getByRole("combobox", { name: "Template" });
  expect(input).toHaveValue("physics/lo/sample.toml");
  fireEvent.mouseDown(input);
  expect(screen.getByRole("option", { name: "physics/lo/sample.toml" })).toBeInTheDocument();
  fireEvent.click(screen.getByRole("option", { name: "Collapse folder physics" }));
  expect(screen.queryByRole("option", { name: "physics/lo/sample.toml" })).not.toBeInTheDocument();
  expect(changed).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("option", { name: "Custom" }));
  expect(changed).toHaveBeenCalledWith("");
  expect(input).toHaveValue("Custom");
});

test("folder expansion supports keyboard navigation and Escape releases polling", () => {
  render(<Harness />);
  const input = screen.getByRole("combobox", { name: "Template" });
  fireEvent.mouseDown(input);
  fireEvent.mouseMove(screen.getByRole("option", { name: "Expand folder physics" }));
  fireEvent.keyDown(input, { key: "ArrowRight" });
  expect(screen.getByRole("option", { name: "Expand folder physics/lo" })).toBeInTheDocument();
  fireEvent.keyDown(input, { key: "ArrowLeft" });
  expect(screen.queryByRole("option", { name: "Expand folder physics/lo" })).not.toBeInTheDocument();
  fireEvent.keyDown(input, { key: "Escape" });
  expect(dropdownIsActive()).toBe(false);
});
