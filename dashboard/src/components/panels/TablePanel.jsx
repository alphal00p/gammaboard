import { databaseTrafficRows, trafficCategories, workerKey, workerLabel } from "./databaseTraffic";
import SearchableSelect from "../common/SearchableSelect";
import {
  Alert,
  MenuItem,
  IconButton,
  TextField,
  Tooltip,
  Box,
  Button,
  Card,
  CardContent,
  Chip,
  Checkbox,
  FormControlLabel,
  Stack,
  Table as MuiTable,
  TableBody,
  TableCell,
  TableContainer,
  TableHead,
  TableRow,
  TableSortLabel,
  Switch,
  Typography,
} from "@mui/material";
import ChevronLeftIcon from "@mui/icons-material/ChevronLeft";
import ChevronRightIcon from "@mui/icons-material/ChevronRight";
import { useEffect, useMemo, useRef, useState } from "react";
import { apiUrl } from "../../services/api";
import { asArray } from "../../utils/collections";
import { estimatorLabel, formatCentralValueWithError, formatComparisonDecimal, formatScientific } from "../../utils/formatters";
import DisclosureField from "../common/DisclosureField";
import FieldDetails, { hasNumericPrecision } from "../common/FieldDetails";
import { fieldHelp } from "./fieldHelp";
import { formatF64Full } from "../../utils/formatters";
import { EstimateValueBlock, renderStructuredValue } from "./BasicPanels";
import SamplePointValue from "./SamplePointValue";
import StatusChip from "../common/StatusChip";
import { PanelHeader } from "../common/PanelChrome";
import PanelInfo from "../common/PanelInfo";
import FigureExportActions, { downloadBlob, downloadTextFile } from "./FigureExportActions";
import ExportMenu from "../common/ExportMenu";
import { observableLabel } from "./observableLabels";
import { readHistogramBundleSelectedValue, writeHistogramBundlePanelValue } from "./histogramUtils";

const requestHistogramBundleExport = async (payload, format, includeChildren) => {
  const source = payload?.export_source;
  const response = await fetch(apiUrl(source?.publication_id ? "/histogram-bundle/publication-export" : source ? "/histogram-bundle/campaign-export" : "/histogram-bundle/export"), {
    method: "POST",
    credentials: "include",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(source ? { ...source, format, include_children: includeChildren } : { payload, format }),
  });
  if (!response.ok) {
    let message = `HTTP ${response.status}`;
    try {
      const body = await response.json();
      if (typeof body?.error === "string" && body.error.trim()) message = body.error.trim();
    } catch {
      // Keep fallback message.
    }
    throw new Error(message);
  }
  return response.json();
};

const rowToneStyle = (rowTone) => {
  if (rowTone === "success") {
    return {
      bgcolor: "rgba(20, 184, 166, 0.08)",
      "&:hover": { bgcolor: "rgba(20, 184, 166, 0.14)" },
    };
  }
  if (rowTone === "min") {
    return {
      bgcolor: "rgba(37, 99, 235, 0.07)",
      "&:hover": { bgcolor: "rgba(37, 99, 235, 0.12)" },
    };
  }
  if (rowTone === "max") {
    return {
      bgcolor: "rgba(234, 88, 12, 0.07)",
      "&:hover": { bgcolor: "rgba(234, 88, 12, 0.12)" },
    };
  }
  if (rowTone === "min_max") {
    return {
      bgcolor: "rgba(107, 114, 128, 0.08)",
      "&:hover": { bgcolor: "rgba(107, 114, 128, 0.14)" },
    };
  }
  return {};
};

const rowToneChipColor = (rowTone) => {
  if (rowTone === "success") return "success";
  if (rowTone === "min") return "info";
  if (rowTone === "max") return "warning";
  return "default";
};

const compareTableValues = (left, right, direction) => {
  // Missing results remain last in either direction; compare unformatted values.
  if (left == null) return right == null ? 0 : 1;
  if (right == null) return -1;
  const a = left === "∞" ? Infinity : left;
  const b = right === "∞" ? Infinity : right;
  const order = typeof a === "number" && typeof b === "number"
    ? (a > b ? 1 : a < b ? -1 : 0)
    : String(a).localeCompare(String(b), undefined, { numeric: true });
  return direction === "desc" ? -order : order;
};

const BundleUploadControls = ({ state, uploadedBundles, bundleUploadError, bundleUploading, onUploadBundle, onRemoveBundle, inputRef, children }) => (
  <Box sx={{ mb: 1.5 }}>
    <input
      ref={inputRef}
      type="file"
      accept="application/json,.json,.hwu,.HwU,.HWU"
      aria-label="Upload histogram bundle"
      disabled={bundleUploading}
      style={{ display: "none" }}
      onChange={(event) => onUploadBundle?.(state?.panel_id, event)}
    />
    <Stack direction="row" spacing={1} useFlexGap alignItems="center" sx={{ mb: bundleUploadError ? 1 : 0, flexWrap: "wrap" }}>
      <Button size="small" variant="outlined" disabled={bundleUploading} onClick={() => inputRef.current?.click()}>
        {bundleUploading ? "Importing bundle…" : "Upload Bundle"}
      </Button>
      {asArray(uploadedBundles).map((bundle) => (
        <Button
          key={bundle.id}
          size="small"
          variant="text"
          color="error"
          onClick={() => onRemoveBundle?.(state?.panel_id, bundle.id)}
        >
          Remove {bundle.label}
        </Button>
      ))}
      {children && <Stack direction="row" spacing={1} alignItems="center" useFlexGap flexWrap="wrap"
        sx={{ ml: "auto", maxWidth: "100%", justifyContent: "flex-end" }}>{children}</Stack>}
    </Stack>
    {bundleUploadError ? <Alert severity="error">{bundleUploadError}</Alert> : null}
    {asArray(uploadedBundles).flatMap((bundle) => asArray(bundle.warnings).map((warning, index) =>
      <Alert severity="info" key={`${bundle.id}-${index}`}>{bundle.label}: {warning}</Alert>))}
  </Box>
);

const TablePanel = ({
  title,
  state,
  onSelectRun = null,
  uploadedBundles = [],
  onUploadBundle = null,
  onRemoveBundle = null,
  bundleUploadError = null,
  bundleUploading = false,
}) => {
  const uploadInputRef = useRef(null);
  const [sort, setSort] = useState(null);
  const [trafficSelection, setTrafficSelection] = useState(null);
  const [trafficCategory, setTrafficCategory] = useState("all");
  const [absolute, setAbsolute] = useState(false);
  const [exporting, setExporting] = useState(null);
  const [includeComparisons, setIncludeComparisons] = useState(false);
  const [includeChildren, setIncludeChildren] = useState(false);
  const [pdfProgress, setPdfProgress] = useState(null);
  const [observableQuery, setObservableQuery] = useState("");
  const [observableSearchActive, setObservableSearchActive] = useState(false);
  const pdfRequest = useRef(null);
  useEffect(() => () => pdfRequest.current?.abort(), []);
  const payload = state?.payload;
  const maxWeightPoints = state?.panel_id === "max_weight_points";
  const weightBasis = maxWeightPoints && payload?.weight_basis?.startsWith("Pooled full-weight contribution") ? null : payload?.weight_basis;
  const absoluteComponents = payload?.absolute_components;
  const activeData = absolute && absoluteComponents ? absoluteComponents : state;
  const columns = asArray(activeData?.columns);
  const databaseTraffic = payload?.traffic;
  const trafficWorkers = databaseTraffic?.workers || [];
  const trafficKeys = trafficWorkers.map(workerKey);
  const rows = databaseTraffic ? databaseTrafficRows(databaseTraffic, trafficSelection, trafficCategory) : asArray(activeData?.rows);
  const sortKey = (column) => absoluteComponents ? String(column).replace(/^abs /, "") : String(column);
  const sortColumn = sort ? columns.findIndex((column) => sortKey(column) === sort.column) : -1;
  const displayRows = rows.map((row, rowIndex) => ({ row, rowIndex }));
  if (payload?.sortable && sortColumn >= 0) {
    displayRows.sort((a, b) => compareTableValues(a.row[sortColumn], b.row[sortColumn], sort.direction));
  }
  const isHistogramBundle = payload?.histograms && typeof payload.histograms === "object" && !Array.isArray(payload.histograms);
  const optionKey = JSON.stringify(Object.entries(isHistogramBundle ? payload.histogram_catalog ?? payload.histograms : {}).map(([name,h]) => [name,h.title || name]));
  const observableOptions = useMemo(() => JSON.parse(optionKey).map(([name,title]) => ({ name,title,label:observableLabel(name,title) })),[optionKey]);
  const actions = payload?.actions && typeof payload.actions === "object" ? payload.actions : {};
  const supportsBundleExport = actions.export === true || actions.export_json === true;
  const supportsBundleUpload = actions.upload_bundle === true;
  const omittedHistogramCount = asArray(payload?.omitted_incompatible_histograms).length;
  const rowAction = payload?.row_action && typeof payload.row_action === "object" ? payload.row_action : null;
  const rowTones = asArray(payload?.row_tones).map((tone) => (typeof tone === "string" ? tone : null));
  const rowToneLabels = payload?.row_tone_labels && typeof payload.row_tone_labels === "object" ? payload.row_tone_labels : {};
  const rowActionColumnIndex =
    rowAction?.kind === "select_run"
      ? columns.findIndex((column) => String(column || "").toLowerCase() === String(rowAction.column || "").toLowerCase())
      : -1;
  const hasRows = columns.length > 0 && rows.length > 0;
  if (!hasRows && !isHistogramBundle && !databaseTraffic) return null;
  const bundleNotes = [weightBasis, payload?.estimator_note, payload?.description, payload?.help?.text];

  const columnKeys = columns.map((column) =>
    String(column || "")
      .trim()
      .toLowerCase(),
  );
  const visibleColumnIndices = (() => {
    const provided = asArray(state?.visible_column_indices)
      .map((value) => Number(value))
      .filter((index) => Number.isInteger(index) && index >= 0 && index < columns.length);
    if (provided.length === 0) return columns.map((_, index) => index);
    if (isHistogramBundle) {
      for (const key of ["name", "title"]) {
        const index = columnKeys.indexOf(key);
        if (index >= 0 && !provided.includes(index)) provided.push(index);
      }
      provided.sort((a, b) => a - b);
    }
    const deduplicated = provided.filter((index, position) => provided.indexOf(index) === position);
    return deduplicated.length > 0 ? deduplicated : columns.map((_, index) => index);
  })().filter((index) => !maxWeightPoints || !["top-level jacobian", "jacobian"].includes(columnKeys[index]));
  const rowKeys = asArray(state?.row_keys).map((value) => String(value ?? ""));
  const centralValueIndex = columnKeys.findIndex((column) => column === "central value");
  const errorIndex = columnKeys.findIndex((column) => column === "dy" || column === "error");
  const selectableRows = rowKeys.length === rows.length;
  const rowsSelectRuns = typeof onSelectRun === "function" && rowActionColumnIndex >= 0;

  const requestedObservable = readHistogramBundleSelectedValue(state?.selected_value) ?? payload?.primary_histogram_name;
  const selectedObservable = observableOptions.find((option) => option.name === requestedObservable) ?? observableOptions[0] ?? null;
  const observableIndex = observableOptions.indexOf(selectedObservable);
  const selectObservable = (name) => state?.onValueChange?.(state.panel_id,
    writeHistogramBundlePanelValue(state.selected_value, { selectedHistogram: name }), Boolean(payload.histogram_catalog));

  const handleDownload = async (format) => {
    if (!isHistogramBundle || exporting) return;
    setExporting(format);
    try {
      const exported = await requestHistogramBundleExport(payload, format, includeChildren);
      const filename =
        typeof exported?.filename === "string" && exported.filename.trim().length > 0
          ? exported.filename
          : `${state?.panel_id ?? "histogram_bundle"}.${format === "hwu" ? "HwU" : "json"}`;
      const contents =
        typeof exported?.contents === "string"
          ? exported.contents
          : format === "json"
            ? `${JSON.stringify(payload, null, 2)}\n`
            : "";
      const mimeType =
        typeof exported?.mime_type === "string" && exported.mime_type.trim().length > 0
          ? exported.mime_type
          : format === "json"
            ? "application/json;charset=utf-8"
            : "text/plain;charset=utf-8";
      downloadTextFile(filename, contents, mimeType);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      throw new Error(`Failed to export histogram bundle (${format.toUpperCase()}): ${message}`);
    } finally {
      setExporting(null);
    }
  };

  const handleDownloadPdf = async () => {
    if (exporting) return;
    const request = new AbortController();
    pdfRequest.current = request;
    setExporting("pdf");
    setPdfProgress(null);
    try {
      const { renderHistogramBundlePdf } = await import("./histogramPdf");
      if (request.signal.aborted) return false;
      const fullPayload = payload.histogram_catalog
        ? JSON.parse((await requestHistogramBundleExport(payload, "json", false)).contents) : payload;
      if (request.signal.aborted) return false;
      const blob = await renderHistogramBundlePdf({ payload: fullPayload, panelId: state.panel_id, value: state.selected_value,
        uploadedBundles, includeComparisons, signal: request.signal,
        onProgress: (page, total) => setPdfProgress(`Rendering observable ${page} of ${total}…`),
      });
      if (request.signal.aborted) return false;
      downloadBlob(`${state.panel_id || "observables"}.pdf`, blob);
    } catch (error) {
      if (request.signal.aborted) return false;
      throw new Error(`Failed to export observable plots: ${error.message}`);
    } finally {
      setExporting(null); setPdfProgress(null);
      pdfRequest.current = null;
    }
  };

  const renderTableCell = (row, columnIndex) => {
    const value = row?.[columnIndex];
    if (value?.kind === "sample_point") return <SamplePointValue point={value} />;
    if (value?.kind === "estimate") return <EstimateValueBlock value={value} />;
    const help = payload?.column_help?.[columns[columnIndex]] || fieldHelp(columnKeys[columnIndex], columns[columnIndex], state?.panel_id);
    const columnFormat = payload?.column_formats?.[columns[columnIndex]];
    let displayed = columnKeys[columnIndex] === "estimator" ? estimatorLabel(value) : renderStructuredValue(value);
    if (["state", "status"].includes(columnKeys[columnIndex]) && typeof value === "string") displayed = <StatusChip status={value} />;
    else if (columnFormat === "scientific" && typeof value === "number") displayed = formatScientific(value, payload?.column_precision?.[columns[columnIndex]] ?? 6);
    else if (columnFormat === "comparison_decimal" && typeof value === "number") displayed = formatComparisonDecimal(value);
    else if (columnIndex === centralValueIndex && errorIndex >= 0) displayed = formatCentralValueWithError(value, row?.[errorIndex], "n/a");
    const precise = typeof value === "number" && Number.isFinite(value) && (hasNumericPrecision(value)
      || (["scientific", "comparison_decimal"].includes(columnFormat) && Number(displayed) !== value));
    const numericStyle = typeof value === "number" ? { "& .field-value": { whiteSpace: "nowrap" } } : undefined;
    if (maxWeightPoints && columnKeys[columnIndex] === "max weighted value") {
      const point = row[columnKeys.indexOf("point")];
      const jacobian = point?.parameterization_jacobian;
      return <DisclosureField inline label="Max Weighted Value details" value={displayed} sx={numericStyle}>
        <Typography component="pre" variant="caption">{`Jacobian = ${formatF64Full(jacobian)}\nSampling weight = ${formatF64Full(point?.sampling_weight)}`}</Typography>
      </DisclosureField>;
    }
    return <DisclosureField inline label={`${columns[columnIndex]} details`} value={displayed} sx={numericStyle}>
      {help || precise ? <FieldDetails help={help} value={value} precise={precise} /> : null}
    </DisclosureField>;
  };

  const table = !hasRows ? <Alert severity="info">No observables available.</Alert> : <TableContainer role="region" aria-label={`${title} table`} tabIndex={0} sx={{ maxHeight: 440, overflowX: "auto" }}>
          <MuiTable size="small" stickyHeader sx={payload?.sortable ? { "& .MuiTableCell-root": { px: 1, whiteSpace: "nowrap" } } : undefined}>
            <TableHead>
              <TableRow>
                {payload?.row_numbers ? <TableCell sx={{ fontWeight: 600 }}>#</TableCell> : null}
                {visibleColumnIndices.map((columnIndex) => (
                  <TableCell
                    key={`${columns[columnIndex]}-${columnIndex}`}
                    sortDirection={payload?.sortable && sortColumn === columnIndex ? sort.direction : false}
                    sx={{ fontWeight: 600, whiteSpace: "nowrap" }}
                  >
                    {payload?.sortable ? (
                      <TableSortLabel
                        active={sortColumn === columnIndex}
                        direction={sortColumn === columnIndex ? sort.direction : "desc"}
                        onClick={() => setSort((previous) => ({
                          column: sortKey(columns[columnIndex]),
                          direction: previous?.column === sortKey(columns[columnIndex]) && previous.direction === "desc" ? "asc" : "desc",
                        }))}
                      >
                        {columns[columnIndex]}
                      </TableSortLabel>
                    ) : columns[columnIndex]}
                  </TableCell>
                ))}
              </TableRow>
            </TableHead>
            <TableBody>
              {displayRows.map(({ row, rowIndex }, position) => {
                const rowTone = rowTones[rowIndex] || null;
                return (
                  <TableRow
                  key={`row-${rowIndex}`}
                  hover={selectableRows}
                  selected={
                    selectableRows &&
                    String(rowKeys[rowIndex] ?? "") ===
                      String(
                        isHistogramBundle
                          ? selectedObservable?.name
                          : state?.selected_value,
                      )
                  }
                  sx={{
                    cursor: selectableRows || rowsSelectRuns ? "pointer" : "default",
                    ...rowToneStyle(rowTone),
                  }}
                  onClick={
                    selectableRows
                      ? () =>
                          state?.onValueChange?.(
                            state?.panel_id,
                            isHistogramBundle
                              ? writeHistogramBundlePanelValue(state?.selected_value, {
                                  selectedHistogram: rowKeys[rowIndex],
                                })
                              : rowKeys[rowIndex],
                          )
                      : rowsSelectRuns
                        ? () => {
                            const runId = Number(row?.[rowActionColumnIndex]);
                            if (Number.isFinite(runId)) onSelectRun(runId);
                          }
                      : undefined
                  }
                  >
                  {payload?.row_numbers ? <TableCell>{position + 1}</TableCell> : null}
                  {visibleColumnIndices.map((columnIndex) => (
                    <TableCell
                      key={`${rowIndex}-${columnIndex}`}
                      sx={{
                        minWidth: typeof row?.[columnIndex] === "string" ? `${Math.min(row[columnIndex].length, 16) + 8}ch` : undefined,
                        fontFamily: "ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, Liberation Mono, monospace",
                        whiteSpace: "pre-wrap",
                        wordBreak: "break-word",
                        verticalAlign: "top",
                      }}
                    >
                      {columnIndex === visibleColumnIndices[0] && rowTone ? (
                        <Stack direction="row" spacing={1} alignItems="center" sx={{ flexWrap: "wrap" }}>
                          <Box component="span">{renderTableCell(row, columnIndex)}</Box>
                          <Chip
                            size="small"
                            color={rowToneChipColor(rowTone)}
                            label={rowToneLabels[rowTone] || rowTone}
                            sx={{ height: 20, fontSize: 11 }}
                          />
                        </Stack>
                      ) : (
                        renderTableCell(row, columnIndex)
                      )}
                    </TableCell>
                  ))}
                  </TableRow>
                );
              })}
            </TableBody>
          </MuiTable>
        </TableContainer>;

  const bundleExports = supportsBundleExport && hasRows ? (
    <ExportMenu title="Export observables" defaultFormat="pdf"
      formats={[...(actions.export_json !== false ? ["json"] : []), ...(actions.export_hwu !== false ? ["hwu"] : []), "pdf"]}
      progress={pdfProgress} onCancel={exporting === "pdf" ? () => pdfRequest.current?.abort() : undefined}
      onExport={(format) => format === "pdf" ? handleDownloadPdf() : handleDownload(format)}>
      {(format, busy) => <>
        <Typography variant="body2" color="text.secondary">Exports all observables. {format === "pdf" ? "Plots use the current display settings." : "Data retains the original binning."}</Typography>
        {payload?.export_source && payload.export_source.kind !== "task" && format !== "pdf" && <>
          <FormControlLabel label="Include child observables" sx={{ m: 0 }}
            control={<Checkbox size="small" checked={includeChildren} disabled={busy}
              onChange={(event) => setIncludeChildren(event.target.checked)} />} />
          <Typography variant="caption" color="text.secondary">Adds the original unscaled child observables. Their data is fetched when you export.</Typography>
        </>}
        {uploadedBundles.length > 0 && format === "pdf" && <FormControlLabel label="Include comparisons in PDF" sx={{ m: 0 }}
          control={<Checkbox size="small" checked={includeComparisons} disabled={busy}
            onChange={(event) => setIncludeComparisons(event.target.checked)} />} />}
      </>}
    </ExportMenu>
  ) : null;

  return (
    <Card variant="outlined">
      <CardContent>
        {payload?.coverage?.partial && <Typography variant="subtitle2" sx={{mb:1}}>Partial result — {payload.coverage.contributing?.length ?? 0}/{payload.coverage.total_children} children</Typography>}
        {isHistogramBundle && payload?.histograms?.[selectedObservable?.name]?.coverage?.partial && <Typography variant="body2" sx={{mb:1}}>Selected observable: partial result — {payload.histograms[selectedObservable.name].coverage.contributing_count}/{payload.histograms[selectedObservable.name].coverage.total_children} children</Typography>}

        <PanelHeader title={title}>
          {!isHistogramBundle && <FigureExportActions baseName={state?.panel_id || title} payload={{ kind: "table", state: { ...state, columns, rows } }} imageFormat={null} />}
          {absoluteComponents ? (
            <DisclosureField section label="Absolute components" ariaLabel="Absolute components explanation" actions={<Switch size="small" checked={absolute}
              slotProps={{ input: { role: "switch", "aria-label": "Absolute components" } }} onChange={(event) => setAbsolute(event.target.checked)} />}>
              <Typography variant="caption">Means of |real| and |imag|, with their own errors. Variance contribution still refers to the signed campaign result.</Typography>
            </DisclosureField>
          ) : null}
          <PanelInfo title={title} notes={bundleNotes} />
        </PanelHeader>
        {databaseTraffic && <Stack direction="row" spacing={1} sx={{ mb: 1 }}>
          {trafficWorkers.length > 0 && <SearchableSelect multiple disableCloseOnSelect limitTags={2} size="small" sx={{ flex: 1, minWidth: 240 }}
            options={trafficKeys} value={trafficSelection === null ? trafficKeys : trafficSelection.filter(k => trafficKeys.includes(k))}
            getOptionLabel={key => workerLabel(trafficWorkers.find(w => workerKey(w) === key) || { worker: key })}
            onChange={(_, value) => setTrafficSelection(value)}
            renderInput={params => <TextField {...params} label="Workers for traffic estimate" placeholder="Choose remote workers explicitly" />} />}
          {trafficWorkers.length > 0 && <Button onClick={() => setTrafficSelection(null)}>All workers</Button>}
          <TextField select size="small" label="Payload category" value={trafficCategory} onChange={e => setTrafficCategory(e.target.value)} sx={{ minWidth: 220 }}>
            <MenuItem value="all">All payloads</MenuItem>
            {trafficCategories.map((label, i) => <MenuItem key={label} value={String(i)}>{label}</MenuItem>)}
          </TextField>
        </Stack>}
        {supportsBundleUpload ? (
          <BundleUploadControls
            state={state}
            uploadedBundles={uploadedBundles}
            bundleUploadError={bundleUploadError}
            bundleUploading={bundleUploading}
            onUploadBundle={onUploadBundle}
            onRemoveBundle={onRemoveBundle}
            inputRef={uploadInputRef}
          >{bundleExports}</BundleUploadControls>
        ) : bundleExports && <Stack direction="row" spacing={1} alignItems="center" useFlexGap flexWrap="wrap" sx={{ mb: 1.5, justifyContent: "flex-end" }}>{bundleExports}</Stack>}
        {omittedHistogramCount > 0 ? (
          <Alert severity="warning" sx={{ mb: 2 }}>
            {`${omittedHistogramCount} incompatible ${omittedHistogramCount === 1 ? "observable was" : "observables were"} omitted from the combined result.`}
          </Alert>
        ) : null}
        {isHistogramBundle && observableOptions.length === 0 && omittedHistogramCount === 0 &&
          <Alert severity="info" sx={{ mb: 2 }}>{payload.empty_message || "No observable data is available yet."}</Alert>}
        {isHistogramBundle && observableOptions.length > 0 ? <>
          {selectedObservable && <Stack direction="row" spacing={1} alignItems="center" sx={{ my: 1.5, minWidth: 0 }}>
            <SearchableSelect size="small" disableClearable blurOnSelect clearOnBlur={false} selectOnFocus={false}
              options={observableOptions} value={selectedObservable}
              inputValue={observableSearchActive ? observableQuery : selectedObservable.label}
              onFocus={() => setObservableSearchActive(true)}
              onBlur={() => setObservableSearchActive(false)}
              onInputChange={(_, input, reason) => {
                // A poll replaces option objects, making Autocomplete emit a
                // reset. Only actual typing changes the remembered query.
                if (reason === "input" || reason === "clear") {
                  setObservableQuery(input);
                  setObservableSearchActive(true);
                }
              }}
              getOptionLabel={(option) => option.label} getOptionKey={(option) => option.name}
              isOptionEqualToValue={(a, b) => a.name === b.name}
              filterOptions={(options) => options.filter((option) => `${option.label} ${option.name}`.toLowerCase().includes(observableQuery.trim().toLowerCase()))}
              onChange={(_, option) => selectObservable(option.name)}
              renderInput={(params) => <TextField {...params} label="Observable" />}
              renderOption={(props, option) => {
                const { key, ...rest } = props;
                return <li key={key} {...rest}><Box><Typography variant="body2">{option.title}</Typography>
                  {option.name !== option.title && <Typography variant="caption" color="text.secondary">{option.name}</Typography>}
                </Box></li>;
              }} sx={{ flex: 1, minWidth: 0 }} />
            <Typography variant="caption" color="text.secondary" sx={{ whiteSpace: "nowrap" }}>{observableIndex + 1} / {observableOptions.length}</Typography>
            <Tooltip title="Previous observable"><span><IconButton size="small" aria-label="Previous observable" disabled={observableIndex <= 0}
              onClick={() => selectObservable(observableOptions[observableIndex - 1].name)}><ChevronLeftIcon /></IconButton></span></Tooltip>
            <Tooltip title="Next observable"><span><IconButton size="small" aria-label="Next observable" disabled={observableIndex >= observableOptions.length - 1}
              onClick={() => selectObservable(observableOptions[observableIndex + 1].name)}><ChevronRightIcon /></IconButton></span></Tooltip>
          </Stack>}
          <DisclosureField section label={`All observables (${observableOptions.length})`}>{table}</DisclosureField>
        </> : table}
      </CardContent>
    </Card>
  );
};

export default TablePanel;
