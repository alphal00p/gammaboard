import { Typography } from "@mui/material";
import { formatF64Full } from "../../utils/formatters";

export const hasNumericPrecision = (value) => typeof value === "number" && Number.isFinite(value) && !Number.isInteger(value);

export function PrecisionText({ children }) {
  return <Typography component="pre" variant="body2" sx={{ fontFamily: "monospace", whiteSpace: "pre-wrap", overflowWrap: "anywhere" }}>{children}</Typography>;
}

// Field explanations and full values share the same presentation in cards,
// tables and configuration trees. Callers decide whether a disclosure is needed.
export default function FieldDetails({ help, value, precise = hasNumericPrecision(value) }) {
  return <>
    {help && <Typography variant="body2" sx={{ mb: precise ? 1 : 0, whiteSpace: "pre-line" }}>{help}</Typography>}
    {precise && <PrecisionText>{formatF64Full(value)}</PrecisionText>}
  </>;
}
