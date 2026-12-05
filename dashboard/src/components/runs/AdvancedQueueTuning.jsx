import { Alert, Box, MenuItem, Stack, TextField, Typography } from "@mui/material";
import DisclosureField from "../common/DisclosureField";
import { ADVANCED_QUEUE_DEFAULTS, normalizeTrainingScheduling, TRAINING_SCHEDULING_OPTIONS } from "../../utils/queueTuning";

export default function AdvancedQueueTuning({ values, defaults = {}, onChange, disabled = false, fixed = "none", bulk = false, previews = {} }) {
  const defaultMode = normalizeTrainingScheduling(defaults?.training_scheduling ?? ADVANCED_QUEUE_DEFAULTS.training_scheduling);
  const defaultLabel = TRAINING_SCHEDULING_OPTIONS.find(({ value }) => value === defaultMode)?.label ?? defaultMode;
  const defaultFloor = defaults?.min_training_batch_eval_ms ?? ADVANCED_QUEUE_DEFAULTS.min_training_batch_eval_ms;
  const mode = normalizeTrainingScheduling(values.training_scheduling ?? (bulk ? "unchanged" : ""));
  const effectiveMode = mode || (bulk ? null : defaultMode);
  const explanation = TRAINING_SCHEDULING_OPTIONS.find(({ value }) => value === effectiveMode)?.help;
  const controlsDisabled = disabled || fixed === "all";

  return <DisclosureField section label="Advanced">
    <Stack spacing={1.5}>
      <Typography variant="body2" color="text.secondary">
        Applies only while the sampler requests a training window. Settings can be saved before a window starts; inference is unchanged.
      </Typography>
      {fixed !== "none" && <Alert severity="info">
        {fixed === "all" ? "Fixed evaluator batch size overrides these options." : "Tasks with a fixed evaluator batch size ignore these options."}
      </Alert>}
      <DisclosureField section label="Batch scheduling" actions={<Box sx={{ width: { xs: 150, sm: 220 } }}>
        <TextField select fullWidth size="small" value={mode} disabled={controlsDisabled}
          slotProps={{ select: { displayEmpty: true, SelectDisplayProps: { "aria-label": "Batch scheduling" } } }}
          onChange={(event) => onChange("training_scheduling", event.target.value === "unchanged" ? undefined : event.target.value)}>
          {bulk && <MenuItem value="unchanged">Unchanged</MenuItem>}
          <MenuItem value="">{bulk ? "Child run default" : `Run default (${defaultLabel})`}</MenuItem>
          {TRAINING_SCHEDULING_OPTIONS.map(({ value, label }) => <MenuItem key={value} value={value}>{label}</MenuItem>)}
        </TextField>
      </Box>}>
        <Stack spacing={0.5}>
          {TRAINING_SCHEDULING_OPTIONS.map(({ value, label, help }) => <Typography key={value} variant="body2"><strong>{label}:</strong> {help}</Typography>)}
          <Typography variant="body2">Uniform scheduling still adapts batch sizes. It is separate from a fixed evaluator batch size.</Typography>
        </Stack>
      </DisclosureField>
      <Typography variant="caption" color="text.secondary">
        {explanation ?? (bulk ? `Current: ${previews.training_scheduling} · ${mode === "unchanged" ? "unchanged" : "use each child run default"}` : "Uses the run default.")}
      </Typography>
      <DisclosureField section label="Minimum useful batch time (ms)" actions={<Box sx={{ width: { xs: 100, sm: 130 } }}>
        <TextField fullWidth size="small" type="number" value={values.min_training_batch_eval_ms ?? ""}
          disabled={controlsDisabled} placeholder={String(bulk ? previews.min_training_batch_eval_ms : defaultFloor)}
          slotProps={{ htmlInput: { "aria-label": "Minimum useful batch time (ms)", min: 0, step: "any" } }}
          onChange={(event) => onChange("min_training_batch_eval_ms", event.target.value)} />
      </Box>}>
        <Typography variant="body2">
          Minimum batch samples ≈ minimum useful time ÷ observed evaluation time per sample.
          This discourages batches whose evaluation work is too small to justify scheduling overhead.
          It is an estimated sizing floor, not a delay or a guaranteed execution time, and applies to both uniform and guided scheduling.
          The effective floor cannot exceed the target evaluation time. Batch caps and window boundaries take precedence; the initial probe can be smaller.
          Zero disables the floor.
        </Typography>
      </DisclosureField>
      <Typography variant="caption" color="text.secondary">
        {bulk ? ("min_training_batch_eval_ms" in values ? "Will be applied; a blank field restores each child run default." : `Current: ${previews.min_training_batch_eval_ms} ms · unchanged`)
          : `Blank uses the run default (${defaultFloor} ms). Zero disables the floor.`}
      </Typography>
    </Stack>
  </DisclosureField>;
}
