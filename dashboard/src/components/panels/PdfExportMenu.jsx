import { useState } from "react";
import {
  Checkbox,
  FormControlLabel,
  MenuItem,
  TextField,
} from "@mui/material";
import { prefixLabel } from "./strataUtils";
import ExportMenu from "../common/ExportMenu";

export const availablePdfPlots = (state, settings) => [
  ...(state.geometry.kind === "line" ? ["density"] : ["target", "sampler"]),
  settings.auxiliary,
  "densityHistogram",
  "mismatchHistogram",
];
export const PDF_PLOT_LABELS = {
  target: "Target",
  sampler: "Sampler",
  density: "Target / Sampler",
  mismatch: "Sampling mismatch",
  sign: "Projection sign",
  densityHistogram: "Target / Sampler distribution",
  mismatchHistogram: "Mismatch distribution",
};

export default function PdfExportMenu({ state, settings, scope, zoom, plot }) {
  const [plots, setPlots] = useState([]), [strata, setStrata] = useState([]);
  const [extent, setExtent] = useState("current");
  const open = () => {
    setPlots(plot ? [plot] : availablePdfPlots(state, settings));
    setStrata([scope]);
  };
  const choices = [
    ["overall", "Overall"],
    ...(state.data.strata?.prefixes || []).map((p, k) => [
      String(k),
      `Stratum ${prefixLabel(p)}`,
    ]),
  ];
  return (
    <ExportMenu title={plot ? `Export ${PDF_PLOT_LABELS[plot]}` : "Export plots"}
      formats={["pdf", "svg", "png", "json", "csv"]} defaultFormat="pdf" onOpen={open}
      canDownload={plots.length > 0 && strata.length > 0} onExport={async (format) => {
        const { exportPdfDiagnostics } = await import("./pdfDiagnosticExport");
        await exportPdfDiagnostics({ state, settings, scopes: strata, plots, format, zoom: extent === "full" ? null : zoom });
      }}>
      {(_, busy) => <>
          {!plot && (
            <TextField
              select
              label="Plots"
              disabled={busy}
              value={plots}
              slotProps={{
                select: {
                  multiple: true,
                  renderValue: (values) => `${values.length} plots`,
                },
              }}
              onChange={(e) => setPlots(e.target.value)}
            >
              {availablePdfPlots(state, settings).map((key) => (
                <MenuItem key={key} value={key}>
                  <Checkbox checked={plots.includes(key)} />
                  {PDF_PLOT_LABELS[key]}
                </MenuItem>
              ))}
            </TextField>
          )}
          {choices.length > 1 && (
            <TextField
              select
              label="Strata"
              disabled={busy}
              value={strata}
              slotProps={{
                select: {
                  multiple: true,
                  renderValue: (values) => `${values.length} selections`,
                },
              }}
              onChange={(e) => setStrata(e.target.value)}
            >
              {choices.map(([key, label]) => (
                <MenuItem key={key} value={key}>
                  <Checkbox checked={strata.includes(key)} />
                  {label}
                </MenuItem>
              ))}
            </TextField>
          )}
          <FormControlLabel
            label="Full slice (otherwise current view)"
            control={
              <Checkbox
                disabled={busy}
                checked={extent === "full"}
                onChange={(e) =>
                  setExtent(e.target.checked ? "full" : "current")
                }
              />
            }
          />
      </>}
    </ExportMenu>
  );
}
