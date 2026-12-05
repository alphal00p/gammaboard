export const TRAINING_SCHEDULING_OPTIONS = [
  { value: "auto", label: "Auto", help: "Chooses uniform or guided scheduling using observed worker imbalance." },
  { value: "uniform", label: "Uniform", help: "Uses approximately equal-sized batches with automatic size tuning. The final remainder may be smaller." },
  { value: "guided", label: "Guided", help: "Starts with larger batches and progressively reduces their size towards the end of the training window." },
];

export const ADVANCED_QUEUE_DEFAULTS = { training_scheduling: "auto", min_training_batch_eval_ms: 2 };
export const normalizeTrainingScheduling = (value) => value === "regular" ? "uniform" : value;
export const isAdvancedQueueField = (key) => Object.hasOwn(ADVANCED_QUEUE_DEFAULTS, key);

// Blank advanced fields inherit the run default. Campaign callers retain only
// edited keys, so null can explicitly clear an existing child-task override.
export function parseAdvancedQueueValue(key, raw) {
  const text = String(raw ?? "").trim();
  if (!text) return null;
  if (key === "training_scheduling") {
    if (!TRAINING_SCHEDULING_OPTIONS.some(({ value }) => value === text)) throw new Error("Invalid batch scheduling selection.");
    return text;
  }
  const value = Number(text);
  if (!Number.isFinite(value) || value < 0) throw new Error("Minimum useful batch time must be finite and nonnegative.");
  return value;
}
