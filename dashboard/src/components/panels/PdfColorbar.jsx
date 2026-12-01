import { useState } from "react";
import { Alert, Box, Button, Checkbox, FormControlLabel, Popover, Slider, Stack, TextField, Typography } from "@mui/material";
import { colorGradient, colorbarTicks, colorScalePosition, colorScaleValue, formatColorLimit, formatColorbarValue } from "./pdfDisplay";

function ColorLimitsEditor({ model, linked, onLink, onLimits, onClose }) {
  const fromScale = (value) => model.log ? 10 ** value : value;
  const toScale = (value) => model.log ? Math.log10(value) : value;
  const centered = model.kind === "mismatch";
  const base = {
    min: Math.min(model.limits.auto?.zmin ?? model.limits.min, model.limits.min),
    max: Math.max(model.limits.auto?.zmax ?? model.limits.max, model.limits.max),
  };
  const [extent, setExtent] = useState(base);
  const [values, setValues] = useState(() => [fromScale(model.limits.min), fromScale(model.limits.max)]);
  const [drafts, setDrafts] = useState([null, null]);
  const [error, setError] = useState(false);
  const valid = (next) => next.every(Number.isFinite) && next[0] < next[1] && (!model.log || next[0] > 0);
  const read = (draft) => draft.map((text, index) => text == null ? values[index] : text.trim() ? Number(text) : NaN);
  const edit = (index, text) => {
    const nextDrafts = drafts.map((value, i) => i === index ? text : value);
    setDrafts(nextDrafts);
    setError(false);
    const next = read(nextDrafts);
    if (valid(next)) {
      setValues(next);
      // Typing may extend the slider beyond the data range. Keep that extent
      // fixed during dragging so the handle does not move its own endpoints.
      setExtent({ min: Math.min(base.min, toScale(next[0])), max: Math.max(base.max, toScale(next[1])) });
    }
  };
  const commitText = () => {
    const next = read(drafts);
    if (valid(next)) {
      setValues(next);
      setDrafts([null, null]);
      setError(false);
    } else setError(true);
  };
  const sliderValue = (position) => fromScale(colorScaleValue(position / 1000, extent, centered));
  return <Stack spacing={1.5} sx={{ p: 2, width: 300, maxWidth: "calc(100vw - 32px)", boxSizing: "border-box" }}>
    <Typography variant="subtitle2">Color limits{model.log ? " (density units)" : ""}</Typography>
    <Box sx={{ px: 1 }}>
      <Slider
        size="small"
        min={0} max={1000} step={1} disableSwap
        value={values.map((value) => 1000 * colorScalePosition(toScale(value), extent, centered))}
        getAriaLabel={(index) => `${index === 0 ? "Min" : "Max"} color limit`}
        getAriaValueText={(position) => formatColorLimit(sliderValue(position))}
        valueLabelDisplay="auto"
        valueLabelFormat={(position) => formatColorLimit(sliderValue(position))}
        marks={centered && extent.min < 0 && extent.max > 0 ? [{ value: 500, label: "0" }] : undefined}
        onChange={(_event, positions) => {
          const next = positions.map(sliderValue);
          if (!valid(next)) return;
          setValues(next);
          setDrafts([null, null]);
          setError(false);
        }}
      />
    </Box>
    <Stack direction="row" spacing={1.5}>
      {["Min", "Max"].map((label, index) => <TextField
        key={label} label={label} size="small"
        value={drafts[index] ?? formatColorLimit(values[index])}
        onChange={(event) => edit(index, event.target.value)}
        onBlur={commitText}
        onKeyDown={(event) => { if (event.key === "Enter") event.target.blur(); }}
        error={error}
        slotProps={{ htmlInput: { inputMode: "decimal" } }}
        sx={{ flex: 1, minWidth: 0 }}
      />)}
    </Stack>
    {centered ? <Typography variant="caption" color="text.secondary">
      0 = matched. Red and blue each use their own range; equal intensity need not mean equal deviation.
    </Typography> : <FormControlLabel label="Link Target / Sampler" control={<Checkbox checked={linked} onChange={(event) => onLink(event.target.checked)} />} />}
    {error && <Alert severity="error">Enter finite Min &lt; Max{model.log ? ", both positive" : ""}.</Alert>}
    <Stack direction="row" spacing={1}>
      <Button onClick={() => { onLimits(null); onClose(); }}>Auto</Button>
      <Button onClick={() => {
        const next = read(drafts);
        if (!valid(next)) { setError(true); return; }
        onLimits({ min: next[0], max: next[1] });
        onClose();
      }}>Apply</Button>
    </Stack>
  </Stack>;
}

export default function PdfColorbar({ model, onLimits, linked, onLink }) {
  const [anchor, setAnchor] = useState(null);
  if (model.kind === "sign") return <Typography variant="caption">− orange · 0 white · + blue · unavailable grey</Typography>;
  return <>
    <Box component="button" aria-label={`${model.kind} color limits`} onClick={(event) => setAnchor(event.currentTarget)}
      sx={{ display: "block", width: "100%", border: 0, bgcolor: "transparent", color: "text.primary", cursor: "pointer", px: 2, py: 0.5 }}>
      <Box sx={{ height: 12, background: colorGradient(model), borderRadius: 0.5 }} />
      <Box sx={{ position: "relative", height: 24, typography: "caption" }}>
        {colorbarTicks(model).map(({ value, position }) => <Box key={position} component="span"
          sx={{ position: "absolute", left: `${position * 100}%`, top: 5, whiteSpace: "nowrap", transform: position === 0 ? undefined : `translateX(-${position === 1 ? 100 : 50}%)` }}>
          <Box component="span" sx={{ position: "absolute", left: `${position === 0 ? 0 : position === 1 ? 100 : 50}%`, top: -5, height: 4, borderLeft: "1px solid", borderColor: "text.secondary" }} />
          {formatColorbarValue(model, value)}
        </Box>)}
      </Box>
    </Box>
    <Popover open={Boolean(anchor)} anchorEl={anchor} onClose={() => setAnchor(null)} anchorOrigin={{ vertical: "bottom", horizontal: "left" }}>
      {anchor && <ColorLimitsEditor model={model} linked={linked} onLink={onLink} onLimits={onLimits} onClose={() => setAnchor(null)} />}
    </Popover>
  </>;
}
