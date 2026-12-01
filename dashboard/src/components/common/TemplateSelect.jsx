import { useMemo, useRef, useState } from "react";
import { Box, TextField, Typography } from "@mui/material";
import SearchableSelect from "./SearchableSelect";

const CUSTOM = { kind: "custom", path: "", label: "Custom", parent: "", depth: 0 };
const ancestors = (path) => path.split("/").slice(0, -1).map((_, index, parts) => parts.slice(0, index + 1).join("/"));

function templateEntries(paths) {
  const root = new Map();
  for (const path of paths) {
    const parts = path.split("/");
    let children = root;
    for (const [depth, label] of parts.entries()) {
      if (!children.has(label)) children.set(label, {
        kind: depth === parts.length - 1 ? "file" : "folder",
        path: parts.slice(0, depth + 1).join("/"), parent: parts.slice(0, depth).join("/"),
        label, depth, children: new Map(),
      });
      children = children.get(label).children;
    }
  }
  const flatten = (children) => [...children.values()]
    .sort((left, right) => Number(right.kind === "folder") - Number(left.kind === "folder") || left.label.localeCompare(right.label))
    .flatMap((entry) => [entry, ...flatten(entry.children)]);
  return flatten(root);
}

export default function TemplateSelect({ templates, value, onChange, disabled = false }) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [expanded, setExpanded] = useState(() => new Set());
  const highlighted = useRef(null);
  const entries = useMemo(() => templateEntries(templates), [templates]);
  const selected = value ? entries.find((entry) => entry.kind === "file" && entry.path === value)
    ?? { kind: "file", path: value, label: value } : CUSTOM;
  const tokens = query.toLowerCase().trim().split(/\s+/).filter(Boolean);
  const searching = tokens.length > 0;
  const visible = searching
    ? entries.filter((entry) => entry.kind === "file" && tokens.every((token) => entry.path.toLowerCase().includes(token)))
    : [CUSTOM, ...entries.filter((entry) => ancestors(entry.path).every((parent) => expanded.has(parent)))];
  const toggle = (path, next) => setExpanded((current) => {
    const copy = new Set(current);
    if (next ?? !copy.has(path)) copy.add(path);
    else copy.delete(path);
    return copy;
  });

  return <SearchableSelect
    fullWidth disableClearable disableCloseOnSelect autoHighlight
    disabled={disabled} open={open} value={selected}
    options={[CUSTOM, ...entries]}
    filterOptions={() => visible}
    getOptionLabel={(entry) => entry.kind === "custom" ? "Custom" : entry.path}
    isOptionEqualToValue={(left, right) => left.kind === right.kind && left.path === right.path}
    inputValue={open ? query : selected.path || "Custom"}
    onInputChange={(_event, next, reason) => { if (reason === "input") setQuery(next); }}
    onOpen={() => {
      setExpanded((current) => new Set([...current, ...ancestors(value || "")]));
      setOpen(true);
    }}
    onClose={() => setOpen(false)}
    onHighlightChange={(_event, entry) => { highlighted.current = entry; }}
    onKeyDown={(event) => {
      if (searching || highlighted.current?.kind !== "folder" || !["ArrowRight", "ArrowLeft"].includes(event.key)) return;
      event.defaultMuiPrevented = true;
      event.preventDefault();
      toggle(highlighted.current.path, event.key === "ArrowRight");
    }}
    onChange={(_event, entry) => {
      if (entry.kind === "folder") { toggle(entry.path); return; }
      onChange(entry.path);
      setOpen(false);
    }}
    noOptionsText="No matching templates"
    renderInput={(params) => <TextField {...params} label="Template" placeholder="Search templates" />}
    renderOption={(props, entry) => {
      const { key, ...rest } = props;
      const folder = entry.kind === "folder";
      return <Box component="li" {...rest} key={key}
        aria-label={folder ? `${expanded.has(entry.path) ? "Collapse" : "Expand"} folder ${entry.path}` : entry.path || "Custom"}
        aria-expanded={folder ? expanded.has(entry.path) : undefined}
        sx={{ pl: `${12 + (searching ? 0 : entry.depth) * 16}px !important` }}>
        <Box component="span" aria-hidden="true" sx={{ width: 20, flexShrink: 0 }}>
          {folder ? expanded.has(entry.path) ? "▾" : "▸" : ""}
        </Box>
        <Box sx={{ minWidth: 0 }}>
          <Typography variant="body2" sx={{ overflowWrap: "anywhere", fontWeight: folder ? 600 : undefined }}>{entry.label}</Typography>
          {searching && entry.parent && <Typography variant="caption" color="text.secondary" sx={{ display: "block", overflowWrap: "anywhere" }}>{entry.parent}</Typography>}
        </Box>
      </Box>;
    }}
  />;
}
