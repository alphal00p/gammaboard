import { Alert, Stack, Typography } from "@mui/material";
import { useCallback, useMemo, useState } from "react";
import { usePerformanceHistory } from "../hooks/usePerformanceHistory";
import PanelCollection from "./panels/PanelCollection";
import { readZoomFromPanelValue } from "./panels/panelView";
import LoadingStatus from "./common/LoadingStatus";
import PanelInfo from "./common/PanelInfo";

const IDS = ["busy_history", "accepted_rate_history"];
const seconds = (value) => `${Number(value).toLocaleString(undefined, { maximumFractionDigits: 3 })} s`;

export const selectedBounds = (selection, bounds) => {
  if (!selection || !bounds) return bounds;
  const end = selection.seconds != null || selection.follow ? bounds[1] : selection.end;
  const start = selection.seconds != null ? end - selection.seconds * 1000
    : selection.follow ? end - (selection.end - selection.start) : selection.start;
  return [Math.max(bounds[0], start), Math.min(bounds[1], end)];
};

// Keep coarse context outside the selected interval for the navigation slider;
// replace the visible interval with newly aggregated, finer-resolution data.
export const mergeHistoryDetail = (full, detail) => full.states.map((state) => {
  const focused = detail?.states.find((entry) => entry.panel_id === state.panel_id);
  if (!focused) return { ...state, x_range: full.bounds };
  const [start, end] = detail.selection;
  return { ...state, x_range: full.bounds, series: state.series.map((series) => {
    const points = focused.series.find((entry) => entry.id === series.id)?.points ?? [];
    const before = series.points.filter((point) => point.x < start);
    const after = series.points.filter((point) => point.x > end);
    return { ...series, points: [
      ...before,
      ...points.map((point, index) => index === 0 ? { ...point, break_before: true } : point),
      ...after.map((point, index) => index === 0 ? { ...point, break_before: true } : point),
    ] };
  }) };
});

const PerformanceGraphs = ({ runId, taskId = null, selection = null, onSelectionChange, pollMs = 2000 }) => {
  const [yViews, setYViews] = useState({});
  const resource = usePerformanceHistory({ runId, taskId, selection, pollMs });
  const { data, error, isFetching: loading } = resource;

  const changeView = useCallback((id, value) => {
    if (value?.yZoom) setYViews((previous) => ({ ...previous, [id]: value.yZoom }));
    const bounds = data?.full?.bounds;
    if (!bounds) return;
    const zoom = readZoomFromPanelValue(value);
    const width = bounds[1] - bounds[0];
    const start = Math.round(bounds[0] + width * zoom.start / 100);
    const end = Math.round(bounds[0] + width * zoom.end / 100);
    if (end <= start) return;
    const current = selectedBounds(selection, bounds);
    // A vertical zoom must not change the shared time-window mode.
    if (Math.abs(start - current[0]) < 1 && Math.abs(end - current[1]) < 1) return;
    if (zoom.start <= 0 && zoom.end >= 100) { onSelectionChange(null); return; }
    const follow = zoom.end >= 99.999;
    if (selection?.start !== start || selection?.end !== end || selection?.follow !== follow) onSelectionChange({ start, end, follow });
  }, [selection, onSelectionChange, data]);

  const full = data?.full;
  const measured = data?.detail ?? full;
  const states = useMemo(() => full ? mergeHistoryDetail(full, data.detail) : [], [full, data]);
  const range = selectedBounds(selection, full?.bounds);
  const zoom = range && full.bounds ? {
    start: 100 * (range[0] - full.bounds[0]) / (full.bounds[1] - full.bounds[0]),
    end: 100 * (range[1] - full.bounds[0]) / (full.bounds[1] - full.bounds[0]),
  } : { start: 0, end: 100 };
  const values = Object.fromEntries(IDS.map((id) => [id, { zoom, tailPinned: false, yZoom: yViews[id] ?? { start: 0, end: 100 } }]));

  return <Stack spacing={2}>
    <Stack direction="row" spacing={2} alignItems="center" flexWrap="wrap">
      <Typography variant="body2" color="text.secondary">
        {selection ? (selection.follow || selection.seconds != null ? "Following latest recorded data" : "Selected interval") : "All recorded history"}
      </Typography>
      <PanelInfo title="Performance graphs" notes={[
        "Drag the time slider handles to zoom; drag its selection to pan. Overview, Diagnostics and Graphs share the range. Select the right edge to follow new data. Selections within the last five minutes use 2 s bins. Older history uses at most 600 bins per role, doubling in width as the task runs.",
        "Each step is one stored bin: counters of every reporting interval overlapping it, shared by covered time, then divided (for example compute seconds / busy-meter seconds). No smoothing is applied; gaps are unavailable.",
      ]} />
    </Stack>
    <LoadingStatus loading={loading} label="Loading performance history…" />
    {error && <Alert severity="warning">{error.message} Displaying the last loaded history.</Alert>}
    {full?.bounds ? <>
      <PanelCollection panelSpecs={full.panels} panelStates={states} panelValues={values} onPanelValueChange={changeView} />
      <Typography variant="body2" color="text.secondary">
        {measured.bin_seconds != null && <>Bin width: {seconds(measured.bin_seconds)}. </>}
        Observed report spacing: {measured.cadence.map((cadence, index) =>
          `${index === 0 ? "evaluators" : "sampler"} ${cadence.intervals ? `${seconds(cadence.total_seconds / cadence.intervals)} average` : "unavailable"}`,
        ).join("; ")}.
      </Typography>
    </> : !loading && <Alert severity="info">No recorded performance history yet.</Alert>}
  </Stack>;
};

export default PerformanceGraphs;
