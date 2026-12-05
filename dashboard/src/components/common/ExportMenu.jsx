import { useState } from "react";
import { Alert, Button, MenuItem, Popover, Stack, TextField, Typography } from "@mui/material";

const formatLabel = (format) => format === "hwu" ? "HwU" : format.toUpperCase();

// Keep format choices, export-only settings and progress in one stable view.
export default function ExportMenu({ formats, title = "Export", defaultFormat, onExport,
  children, onOpen, disabled = false, canDownload = true, progress = null, onCancel }) {
  const [anchor, setAnchor] = useState(null);
  const [selected, setSelected] = useState(defaultFormat ?? formats[0]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);
  const format = formats.includes(selected) ? selected : formats[0];
  const hasView = formats.length > 1 || Boolean(children);
  const download = async () => {
    if (busy || disabled || !format || !canDownload) return;
    setBusy(true); setError(null);
    try {
      if (await onExport(format) !== false) setAnchor(null);
    } catch (error) {
      if (error.name !== "AbortError") setError(error.message || String(error));
    } finally { setBusy(false); }
  };
  return <>
    <Button size="small" variant="outlined" disabled={disabled || busy || !formats.length || (!hasView && !canDownload)}
      aria-label={title} aria-haspopup={hasView ? "dialog" : undefined} aria-expanded={hasView ? Boolean(anchor) : undefined}
      onClick={(event) => {
        if (!hasView) { download(); return; }
        onOpen?.(); setError(null); setAnchor(event.currentTarget);
      }}>
      {hasView ? "Export ▾" : `Export ${formatLabel(format ?? "")}`}
    </Button>
    <Popover open={Boolean(anchor)} anchorEl={anchor} onClose={() => { if (!busy) setAnchor(null); }}
      anchorOrigin={{ vertical: "bottom", horizontal: "right" }} transformOrigin={{ vertical: "top", horizontal: "right" }}
      slotProps={{ paper: { role: "dialog", "aria-label": title } }}>
      <Stack spacing={1.5} sx={{ p: 2, width: 330, maxWidth: "90vw" }}>
        <Typography variant="subtitle2">{title}</Typography>
        {formats.length > 1 ? <TextField select size="small" label="Format" value={format ?? ""} disabled={busy}
          onChange={(event) => { setSelected(event.target.value); setError(null); }}>
          {formats.map((item) => <MenuItem key={item} value={item}>{formatLabel(item)}</MenuItem>)}
        </TextField> : <Typography variant="body2">{formatLabel(format ?? "")}</Typography>}
        {typeof children === "function" ? children(format, busy) : children}
        {busy && <Typography variant="body2" role="status">{progress || "Preparing export…"}</Typography>}
        {error && <Alert severity="error">{error}</Alert>}
        <Stack direction="row" spacing={1}>
          <Button variant="contained" disabled={busy || disabled || !format || !canDownload} onClick={download}>Download</Button>
          {busy && onCancel && <Button onClick={onCancel}>Cancel export</Button>}
        </Stack>
      </Stack>
    </Popover>
    {!hasView && error && <Alert severity="error">{error}</Alert>}
  </>;
}
