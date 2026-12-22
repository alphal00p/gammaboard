import { useState } from "react";
import { TextField } from "@mui/material";
import { formatScientific } from "../../utils/formatters";
import { DiagnosticSelect } from "./DiagnosticControls";
import { isObject } from "./panelView";
import { autoLinthresh, parseLinthresh } from "./symlog";

/**
 * The user's value scale, stored with the panel's other view settings.
 * `patch` adds settings to reset together with the scale.
 */
export const useValueScale = (panelId, value, onValueChange, patch = null) => {
  const [local, setLocal] = useState({});
  const view = { ...local, ...(isObject(value) ? value : {}) };
  const update = (next) => {
    // Hosts that store no panel values still get a working control.
    setLocal((current) => ({ ...current, ...next }));
    if (panelId) onValueChange?.(panelId, { ...view, ...next }, false);
  };
  return {
    scale: view.scale === "symlog" ? "symlog" : "linear",
    text: typeof view.linthresh === "string" ? view.linthresh : "",
    setScale: (scale) => update({ scale, ...patch }),
    setText: (linthresh) => update({ linthresh }),
  };
};

/** The typed threshold if it is valid, or one derived from the data. */
export const resolveLinthresh = (text, groups) => parseLinthresh(text) ?? autoLinthresh(groups);

export function ValueScaleControls({ label, settings, linthresh }) {
  const { scale, text, setScale, setText } = settings;
  const invalid = text.trim() !== "" && parseLinthresh(text) == null;
  return (
    <>
      <DiagnosticSelect
        label={label}
        value={scale}
        onChange={setScale}
        minWidth={150}
        options={[
          { value: "linear", label: "Linear" },
          { value: "symlog", label: "Signed log" },
        ]}
      />
      {scale === "symlog" && (
        <TextField
          label="Linear below"
          size="small"
          sx={{ width: 150 }}
          value={text}
          error={invalid}
          placeholder={`auto: ${formatScientific(linthresh, 2)}`}
          onChange={(event) => setText(event.target.value)}
          slotProps={{
            inputLabel: { shrink: true },
            htmlInput: {
              title: invalid
                ? "Enter a positive number, or leave empty for the automatic threshold"
                : "linthresh in sgn(x)·log10(1 + |x|/linthresh). Leave empty for the automatic threshold",
            },
          }}
        />
      )}
    </>
  );
}
