import { act, fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, test, vi } from "vitest";
import QueueTuningPanel from "./QueueTuningPanel";

const defaults = { target_batch_eval_ms: 2000, max_batch_size: 100000, max_generation_size: 262144 };
const props = { run: { queue_tuning_defaults: defaults }, runId: 1,
  task: { id: 2, is_sample: true, state: "active" }, authenticated: true };

describe("queue tuning", () => {
  test("preserves an advanced fixed batch override when changing the target", async () => {
    const onSave = vi.fn();
    render(<QueueTuningPanel {...props} task={{ ...props.task, queue_tuning: { fixed_batch_size: 4096 } }} onSave={onSave} />);
    fireEvent.change(screen.getByLabelText("Target Evaluation Time (ms)"), { target: { value: "500" } });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Apply" })); });
    expect(onSave).toHaveBeenCalledWith({ ...defaults, target_batch_eval_ms: 500, fixed_batch_size: 4096 });
  });
  test("omits obsolete controls from old stored defaults", async () => {
    const onSave = vi.fn();
    render(<QueueTuningPanel {...props} run={{ queue_tuning_defaults: { ...defaults, queue_buffer: 8, bulk_sample_generation: false } }} onSave={onSave} />);
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Apply" })); });
    expect(onSave).toHaveBeenCalledWith(defaults);
    expect(screen.queryByRole("switch")).not.toBeInTheDocument();
  });
  test("rejects a nonpositive evaluation target", async () => {
    const onSave = vi.fn();
    render(<QueueTuningPanel {...props} onSave={onSave} />);
    fireEvent.change(screen.getByLabelText("Target Evaluation Time (ms)"), { target: { value: "0" } });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Apply" })); });
    expect(onSave).not.toHaveBeenCalled();
    expect(screen.getByRole("alert")).toHaveTextContent("Invalid value");
  });
  test("controller-owned children cannot be tuned independently", () => {
    render(<QueueTuningPanel {...props} run={{ parent_run_id: 9 }} />);
    expect(screen.getByText(/managed by its parent/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Apply" })).not.toBeInTheDocument();
  });
});

test("an unsaved queue draft survives polling", () => {
  const { rerender } = render(<QueueTuningPanel {...props} />);
  fireEvent.change(screen.getByLabelText("Target Evaluation Time (ms)"), { target: { value: "750" } });
  rerender(<QueueTuningPanel {...props} run={{ queue_tuning_defaults: { ...defaults, target_batch_eval_ms: 3000 } }} />);
  expect(screen.getByLabelText("Target Evaluation Time (ms)")).toHaveValue("750");
});

test("clearing an override releases the draft so later server settings can refresh", async () => {
  const onClear = vi.fn();
  const { rerender } = render(<QueueTuningPanel {...props} onClear={onClear} />);
  fireEvent.change(screen.getByLabelText("Target Evaluation Time (ms)"), { target: { value: "750" } });
  await act(async () => fireEvent.click(screen.getByRole("button", { name: "Clear Task Override" })));
  expect(onClear).toHaveBeenCalledOnce();
  rerender(<QueueTuningPanel {...props} onClear={onClear} run={{ queue_tuning_defaults: { ...defaults, target_batch_eval_ms: 3000 } }} />);
  expect(screen.getByLabelText("Target Evaluation Time (ms)")).toHaveValue("3000");
});

test("advanced settings inherit defaults, remain editable for inference, and survive polling", async () => {
  const onSave = vi.fn();
  const run = { queue_tuning_defaults: { ...defaults, training_scheduling: "uniform", min_training_batch_eval_ms: 4 } };
  const { rerender } = render(<QueueTuningPanel {...props} run={run} task={{ ...props.task, publish_result: true }} onSave={onSave} />);
  expect(screen.queryByRole("combobox", { name: "Batch scheduling" })).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Advanced" }));
  expect(screen.getByText(/settings can be saved before a window starts/i)).toBeVisible();
  expect(screen.getByRole("combobox", { name: "Batch scheduling" })).toHaveTextContent("Run default (Uniform)");
  const floor = screen.getByRole("spinbutton", { name: "Minimum useful batch time (ms)" });
  expect(floor).toHaveAttribute("placeholder", "4");
  expect(floor).toBeEnabled();
  fireEvent.mouseDown(screen.getByRole("combobox", { name: "Batch scheduling" }));
  fireEvent.click(screen.getByRole("option", { name: "Guided" }));
  fireEvent.change(floor, { target: { value: "0" } });
  rerender(<QueueTuningPanel {...props} run={run} onSave={onSave} />);
  expect(floor).toHaveValue(0);
  await act(async () => fireEvent.click(screen.getByRole("button", { name: "Apply" })));
  expect(onSave).toHaveBeenCalledWith({ ...defaults, training_scheduling: "guided", min_training_batch_eval_ms: 0 });
});

test("advanced controls explain fixed-size precedence and preserve disabled overrides", async () => {
  const onSave = vi.fn();
  const queue_tuning = { fixed_batch_size: 128, training_scheduling: "regular", min_training_batch_eval_ms: 3 };
  render(<QueueTuningPanel {...props} task={{ ...props.task, queue_tuning }} onSave={onSave} />);
  fireEvent.click(screen.getByRole("button", { name: "Advanced" }));
  expect(screen.getByText("Fixed evaluator batch size overrides these options.")).toBeVisible();
  expect(screen.getByRole("combobox", { name: "Batch scheduling" })).toHaveTextContent("Uniform");
  expect(screen.getByRole("combobox", { name: "Batch scheduling" })).toHaveAttribute("aria-disabled", "true");
  expect(screen.getByRole("spinbutton", { name: "Minimum useful batch time (ms)" })).toBeDisabled();
  await act(async () => fireEvent.click(screen.getByRole("button", { name: "Apply" })));
  expect(onSave).toHaveBeenCalledWith({ ...defaults, ...queue_tuning, training_scheduling: "uniform" });
});

test("invalid useful time is rejected and individual advanced overrides can be cleared", async () => {
  const onSave = vi.fn();
  render(<QueueTuningPanel {...props} task={{ ...props.task, queue_tuning: { training_scheduling: "guided", min_training_batch_eval_ms: 8 } }} onSave={onSave} />);
  fireEvent.click(screen.getByRole("button", { name: "Advanced" }));
  const floor = screen.getByRole("spinbutton", { name: "Minimum useful batch time (ms)" });
  fireEvent.change(floor, { target: { value: "-1" } });
  await act(async () => fireEvent.click(screen.getByRole("button", { name: "Apply" })));
  expect(onSave).not.toHaveBeenCalled();
  expect(screen.getByRole("alert")).toHaveTextContent("nonnegative");
  fireEvent.change(floor, { target: { value: "" } });
  fireEvent.mouseDown(screen.getByRole("combobox", { name: "Batch scheduling" }));
  fireEvent.click(screen.getByRole("option", { name: "Run default (Auto)" }));
  await act(async () => fireEvent.click(screen.getByRole("button", { name: "Apply" })));
  expect(onSave).toHaveBeenCalledWith(defaults);
});
