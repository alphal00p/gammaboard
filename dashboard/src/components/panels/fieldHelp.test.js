import { expect, test } from "vitest";
import { fieldHelp } from "./fieldHelp";

test("training help covers grouped views and cross-observable components", () => {
  const help = fieldHelp("training_projection");
  expect(help).toContain("one or more observables");
  expect(help).toContain("average of the views");
});

test("campaign pulls and coverage have their own scope", () => {
  expect(fieldHelp("", "real pull (σ)", "campaign_children")).toContain("child target");
  expect(fieldHelp("coverage", "Partial result", "campaign_combined_result")).toContain("not measured zeros");
  expect(fieldHelp("coverage", "Coverage", "performance_overview")).toContain("report age");
  expect(fieldHelp("coverage", "Coverage", "unrelated")).toBeNull();
});

test("campaign scheduling and stratum allocation have distinct definitions", () => {
  expect(fieldHelp("allocation_window_samples", "Allocation Window", "task_summary")).toContain("scheduling window");
  expect(fieldHelp("", "Allocation", "stratum_results")).toContain("this stratum");
  expect(fieldHelp("allocated_core_hours", "Allocated core-hours", "performance_overview")).toBeNull();
  expect(fieldHelp("", "Matches", "unrelated")).toBeNull();
});

test("campaign sample scopes and weighted variance share are explained at their fields", () => {
  expect(fieldHelp("min_samples_per_child", "Pilot Minimum / Sub-run", "task_summary")).toContain("final publishing stage");
  expect(fieldHelp("max_total_samples", "Sample Cap", "task_summary")).toContain("including training");
  expect(fieldHelp("", "var ctrb (%)", "campaign_children")).toContain("coefficient-squared");
  expect(fieldHelp("", "samples", "campaign_children")).toContain("published result");
  expect(fieldHelp("", "Share of reported variance (real)", "strata")).toContain("stratum");
  expect(fieldHelp("", "Exact requested p")).toContain("proposal");
});

test("per-worker evaluator columns say how they are weighted", () => {
  expect(fieldHelp("", "Compute wall time (%)", "evaluator_diagnostics")).toContain("e^(−Δt / 60 s)");
  expect(fieldHelp("", "Evaluate (µs/sample)", "evaluator_diagnostics")).toContain("evaluated samples");
  expect(fieldHelp("", "Evaluated samples / s", "evaluator_lifetime")).toContain("Lifetime");
  expect(fieldHelp("", "Evaluated samples / s", "evaluator_lifetime")).not.toContain("decay");
  expect(fieldHelp("", "Worker", "evaluator_diagnostics")).toBeNull();
  expect(fieldHelp("", "Sent rate", "database_payload_traffic")).toContain("recent-weighted");
  expect(fieldHelp("", "Sent total", "database_payload_traffic")).toBeNull();
});
