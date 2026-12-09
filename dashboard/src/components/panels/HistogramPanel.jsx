import DisclosureField from "../common/DisclosureField";
import PanelInfo from "../common/PanelInfo";
import { PanelHeader, ControlBar } from "../common/PanelChrome";
import { useMemo, useRef, useState } from "react";
import { Alert, Box, Button, Card, CardContent, FormControl, MenuItem, Select, Stack, ToggleButton, ToggleButtonGroup, Typography } from "@mui/material";
import { asArray } from "../../utils/collections";
import { formatScientific, numberOrNaN } from "../../utils/formatters";
import RebinControl from "./RebinControl";
import { useObservableRebin } from "./useObservableRebin";
import { rebinHistogramBins, alignComparisonBins, alignCumulativeBins } from "./histogramRebin";
import FigureExportActions from "./FigureExportActions";
import { observableLabel } from "./observableLabels";
import { EmptyPlotPanel } from "./BasicPanels";
import {
  HISTOGRAM_MODE_CDF,
  HISTOGRAM_MODE_PDF,
  HISTOGRAM_SORT_BY_ABS_VALUE,
  HISTOGRAM_SORT_BY_VALUE,
  HISTOGRAM_SORT_CANONICAL,
  buildCdfBins,
  buildDiscreteRelativeErrorData,
  buildHistogramData,
  buildHistogramRenderData,
  buildHistogramYDomain,
  buildRelativeErrorStepData,
  buildRelativeErrorYDomain,
  discreteHistogramBinKey,
  fitDomain,
  fitHistogramXDomain,
  histogramIsDiscrete,
  histogramSupportsComparison,
  normalizeHistogramMode,
  normalizeHistogramSelectionState,
  normalizeHistogramSortMode,
  readHistogramBundleView,
  readHistogramViewIdFromPanelValue,
  readHistogramScaleFromPanelValue,
  readHistogramYZoomFromPanelValue,
  readHistogramZoomFromPanelValue,
  signedLog10,
  sortHistogramBinsByMode,
  writeHistogramBundlePanelValue,
} from "./histogramUtils";
import {
  histogramControlDefault,
  histogramControlEnabled,
  metricLabel,
  metricNumber,
  normalizeHistogramViews,
  projectBinsForHistogramView,
  resolveHistogramView,
} from "./histogramViews";
import {
  FULL_ZOOM,
  isObject,
  readDataZoomRanges,
  readYZoomFromPanelValue,
  readZoomFromPanelValue,
  visibleXRangeFromZoomWithScale,
  writeZoomPanelValue,
  zoomRangeChanged,
} from "./panelView";
import {
  binsShareEdges,
  buildHistogramOption,
  buildOneMinusRatioPoints,
  buildOverlaySeriesFromBins,
  buildRatioHistogramOption,
  buildRelativeHistogramOption,
  projectBinsToReferenceBins,
} from "./histogramOptions";
import LazyChart from "./LazyChart";

const histogramSelectSx = { fontSize: "0.875rem", ".MuiSelect-select": { py: 0.75 } };
const histogramOverlayColors = ["#ce4555", "#3a86ff", "#ff006e", "#6a994e", "#ff7f11", "#8338ec"];

const rebinView = (bins, factor, density = false) => {
  try { return { bins: rebinHistogramBins(bins, factor, density), error: null }; }
  catch (error) { return { bins, error: error.message }; }
};
const seriesKey = (name, bundle = null, compared = null) => JSON.stringify([name, bundle, compared]);

const inferDefaultHistogramYScale = () => "linear";

const inferDefaultHistogramXScale = (state) => (state?.log_x_axis ? "log" : "linear");

const HistogramPanel = ({
  title,
  state,
  value = undefined,
  onValueChange = null,
  uploadedBundles = [],
  onUpdateBundleSelection = null,
  onRemoveComparedHistogram = null,
  onAddComparedHistogram = null,
  extraControls = null,
  caption = null,
  controlledView = false,
  renderPlots = null,
}) => {
  const figureRef = useRef(null);
  const echartsRef = useRef(null);
  const panelId = state?.panel_id || null;
  const sourcePanelId = state?.source_panel_id || panelId;
  const displayTitle = observableLabel(state?.name, state?.title || (state?.source_panel_id ? null : title)) || title;
  const isBundleControlled = controlledView || Boolean(sourcePanelId && sourcePanelId !== panelId);
  const currentHistogramName = typeof state?.name === "string" ? state.name : null;
  const defaultYScale = inferDefaultHistogramYScale();
  const defaultXScale = inferDefaultHistogramXScale(state);
  const declaredViews = useMemo(() => normalizeHistogramViews(state?.views), [state?.views]);
  const [localSelectedViewId, setLocalSelectedViewId] = useState(null);
  const selectedViewId = isBundleControlled
    ? readHistogramViewIdFromPanelValue(value, currentHistogramName)
    : localSelectedViewId;
  const selectedView = useMemo(
    () => resolveHistogramView(declaredViews, selectedViewId),
    [declaredViews, selectedViewId],
  );
  const hasDeclaredViews = declaredViews.length > 0;
  const controls = isObject(state?.controls) ? state.controls : null;
  const metricDescriptors = isObject(state?.metric_descriptors) ? state.metric_descriptors : null;
  const [localYScale, setLocalYScale] = useState("linear");
  const [localXScale, setLocalXScale] = useState("linear");
  const [localSortMode, setLocalSortMode] = useState(HISTOGRAM_SORT_CANONICAL);
  const [localShowRelativeErrors, setLocalShowRelativeErrors] = useState(() =>
    Boolean(histogramControlDefault(controls, "default_relative_error", true)),
  );
  const [localHistogramMode, setLocalHistogramMode] = useState(HISTOGRAM_MODE_PDF);
  const [localShowRatio, setLocalShowRatio] = useState(true);
  const yScale = isBundleControlled ? readHistogramScaleFromPanelValue(value, "y", defaultYScale) : localYScale;
  const xScale = isBundleControlled ? readHistogramScaleFromPanelValue(value, "x", defaultXScale) : localXScale;
  const zoomRange = isBundleControlled
    ? readHistogramZoomFromPanelValue(value, FULL_ZOOM)
    : readZoomFromPanelValue(value, FULL_ZOOM);
  const yZoomRange = isBundleControlled
    ? readHistogramYZoomFromPanelValue(value, FULL_ZOOM)
    : readYZoomFromPanelValue(value, FULL_ZOOM);
  const [localView, setLocalView] = useState({});
  const rebinValue = isBundleControlled ? value : localView;
  const view = readHistogramBundleView(rebinValue);
  const changeRebinView = (change) => {
    const next = writeHistogramBundlePanelValue(rebinValue, change);
    if (isBundleControlled && onValueChange) onValueChange(sourcePanelId, next, false);
    else setLocalView(next);
  };
  const baseRebinKey = seriesKey(currentHistogramName);
  const showRelativeErrors = isBundleControlled ? view.show_relative_error !== false : localShowRelativeErrors;
  const histogramMode = isBundleControlled ? normalizeHistogramMode(view.display_mode) : localHistogramMode;
  const showRatio = isBundleControlled ? view.show_ratio !== false : localShowRatio;
  const showScaleControls = histogramControlEnabled(controls, "scale", true);
  const showXScaleControl = histogramControlEnabled(controls, "x_scale", true);
  const showPdfCdfControl = histogramControlEnabled(controls, "pdf_cdf", true);
  const showRatioControl = histogramControlEnabled(controls, "ratio", true);
  const showRelativeErrorControl = histogramControlEnabled(controls, "relative_error", true);
  const showSortControl = histogramControlEnabled(controls, "sort", true);
  const showExportAction = histogramControlEnabled(controls, "export", true);
  const showResetViewAction = histogramControlEnabled(controls, "reset_view", true);
  const requestedSortMode = isBundleControlled
    ? normalizeHistogramSortMode(
        isObject(view?.sort_mode_by_histogram) && currentHistogramName
          ? view.sort_mode_by_histogram[currentHistogramName]
          : HISTOGRAM_SORT_CANONICAL,
      )
    : normalizeHistogramSortMode(localSortMode);
  const baseCanonicalBins = useMemo(() => {
    const rawBins = buildHistogramData(state?.bins);
    if (!hasDeclaredViews) return rawBins;
    return projectBinsForHistogramView(rawBins, selectedView);
  }, [hasDeclaredViews, selectedView, state?.bins]);
  const sortedBaseBins = useMemo(() => {
    const isDiscreteHistogram = baseCanonicalBins.some((bin) => bin && (bin.label != null || bin.bin_id != null));
    return isDiscreteHistogram
      ? sortHistogramBinsByMode(baseCanonicalBins, requestedSortMode)
      : baseCanonicalBins.slice().sort((left, right) => Number(left?.start) - Number(right?.start));
  }, [baseCanonicalBins, requestedSortMode]);
  // Detect discrete histograms: presence of bin labels/bin_id or explicit discrete ordering
  const isDiscrete = useMemo(() => {
    if (!Array.isArray(state?.bins)) return false;
    if (state?.discrete_ordering) return true;
    return state.bins.some((b) => b && (b.label != null || b.bin_id != null));
  }, [state]);

  const comparedBundleSelections = useMemo(
    () =>
      asArray(uploadedBundles).map((bundle) => ({
        bundle,
        selectionState: normalizeHistogramSelectionState(bundle, currentHistogramName, { histogramTitle: state?.title, isDiscrete }),
      })),
    [currentHistogramName, state?.title, isDiscrete, uploadedBundles],
  );
  const canRebin = (!state?.selection || ["estimate", "compare_estimates"].includes(state.selection.display)) && !hasDeclaredViews && !state?.discrete_ordering && !histogramIsDiscrete(state);
  const mergeLimit = Math.max(1, Math.min(sortedBaseBins.length,
    ...asArray(state?.overlay_histograms).filter((overlay) => overlay.bins?.length).map((overlay) => overlay.bins.length),
    ...comparedBundleSelections.flatMap(({ bundle, selectionState }) => selectionState.selectedHistograms
      .filter((name) => histogramSupportsComparison(bundle.histograms?.[name], isDiscrete))
      .map((name) => bundle.histograms[name].bins.length))));
  const requestedRebinFactor = view.rebin_factors?.[baseRebinKey] ?? 1;
  const rebinFactor = canRebin ? Math.min(requestedRebinFactor, mergeLimit) : 1;
  const recordedRebin = useObservableRebin(canRebin ? state?.raw_histogram : null, rebinFactor);
  const rebinned = useMemo(() => recordedRebin.error ? { bins: sortedBaseBins, error: recordedRebin.error } : recordedRebin.exact
    ? { bins: buildHistogramData(recordedRebin.bins), error: null }
    : canRebin ? rebinView(sortedBaseBins, rebinFactor) : { bins: sortedBaseBins },
    [canRebin, sortedBaseBins, rebinFactor, recordedRebin.exact, recordedRebin.bins, recordedRebin.error]);
  const bins = useMemo(
    () => (histogramMode === HISTOGRAM_MODE_CDF ? buildCdfBins(rebinned.bins) : rebinned.bins),
    [histogramMode, rebinned.bins],
  );
  const stepData = useMemo(() => buildHistogramRenderData(bins, yScale), [bins, yScale]);
  const relativeErrorData = useMemo(() => buildRelativeErrorStepData(bins), [bins]);

  const categories = useMemo(() => {
    if (!isDiscrete) return null;
    return bins.map((bin, idx) => {
      if (bin?.label != null) return String(bin.label);
      if (bin?.bin_id != null) return String(bin.bin_id);
      // fallback to range if available
      const start = Number(bin?.start);
      const stop = Number(bin?.stop);
      if (Number.isFinite(start) && Number.isFinite(stop))
        return `${formatScientific(start, 4)}→${formatScientific(stop, 4)}`;
      return `#${idx}`;
    });
  }, [isDiscrete, bins]);
  const discreteRelativeErrorData = useMemo(() => buildDiscreteRelativeErrorData(bins), [bins]);
  const pdfComparisonData = useMemo(() => {
    if (!isDiscrete || histogramMode === HISTOGRAM_MODE_CDF || selectedView.kind !== "bar_with_marker") return null;
    const markerLabel = metricLabel(metricDescriptors, selectedView.marker_metric, "marker");
    const deltaLabel = metricLabel(metricDescriptors, selectedView.delta_metric, "delta");
    const markerData = bins.map((bin) => {
      const raw = metricNumber(bin, selectedView.marker_metric);
      if (!Number.isFinite(raw)) return null;
      return {
        value: yScale === "log" ? signedLog10(raw) : raw,
        rawValue: raw,
      };
    });
    const deltaData = bins
      .map((bin, index) => {
        const rawValue = Number(bin?.value);
        const rawMarker = metricNumber(bin, selectedView.marker_metric);
        if (!Number.isFinite(rawValue) || !Number.isFinite(rawMarker)) return null;
        const value = yScale === "log" ? signedLog10(rawValue) : rawValue;
        const marker = yScale === "log" ? signedLog10(rawMarker) : rawMarker;
        if (!Number.isFinite(value) || !Number.isFinite(marker)) return null;
        return [index, Math.min(value, marker), Math.max(value, marker)];
      })
      .filter(Boolean);
    if (!markerData.some((entry) => entry != null)) return null;
    return { markerData, deltaData, markerLabel, deltaLabel };
  }, [bins, histogramMode, isDiscrete, metricDescriptors, selectedView, yScale]);
  const hasPositiveContinuousEdges = useMemo(
    () =>
      asArray(bins).some((bin) => {
        const start = Number(bin?.start);
        const stop = Number(bin?.stop);
        return Number.isFinite(start) && Number.isFinite(stop) && (start > 0 || stop > 0);
      }),
    [bins],
  );
  const effectiveXScale =
    isDiscrete || xScale !== "log" || hasPositiveContinuousEdges ? (isDiscrete ? "linear" : xScale) : "linear";
  const discreteBaseKeys = useMemo(() => bins.map((bin, index) => discreteHistogramBinKey(bin, index)), [bins]);
  const discreteBaseSortedCanonicalIndices = useMemo(() => {
    if (!isDiscrete) return [];
    const canonicalIndexByBin = new Map(asArray(baseCanonicalBins).map((bin, index) => [bin, index]));
    return asArray(sortedBaseBins).map((bin) => {
      const index = canonicalIndexByBin.get(bin);
      return Number.isFinite(index) ? index : -1;
    });
  }, [baseCanonicalBins, sortedBaseBins, isDiscrete]);
  const comparedOverlaySeries = useMemo(
    () =>
      comparedBundleSelections
        .flatMap(({ bundle, selectionState }, bundleIndex) => {
          const selectedNames = asArray(selectionState.selectedHistograms)
            .filter((name) => typeof name === "string")
            .filter((name, index, values) => values.indexOf(name) === index);
          return selectedNames.map((selectedName, selectedIndex) => {
            const histogram = bundle.histograms?.[selectedName];
            if (!histogram) return null;
            if (!histogramSupportsComparison(histogram, isDiscrete)) return null;
            const discreteMatchMode =
              selectionState.discreteAlignmentByHistogram?.[selectedName] === "by_index" ? "by_index" : "by_key";
            const color = histogramOverlayColors[(bundleIndex * 3 + selectedIndex) % histogramOverlayColors.length];
            const seriesLabel = `${bundle.label}: ${observableLabel(selectedName, histogram.title)}`;
            if (isDiscrete) {
              const overlayCanonicalBins = buildHistogramData(histogram.bins).map((bin) =>
                histogram.source_format === "hwu" ? { ...bin, bin_id: bin.start } : bin);
              const overlayBinByKey = new Map(
                overlayCanonicalBins.map((bin, index) => [discreteHistogramBinKey(bin, index), bin]),
              );
              const matchedOverlayBins =
                discreteMatchMode === "by_index"
                  ? discreteBaseSortedCanonicalIndices.map((sourceIndex) => {
                      const bin = sourceIndex >= 0 ? overlayCanonicalBins[sourceIndex] : null;
                      return bin || null;
                    })
                  : (() => {
                      return discreteBaseKeys.map((key) => {
                        const bin = overlayBinByKey.get(key);
                        return bin || null;
                      });
                    })();
              const displayOverlayBins =
                histogramMode === HISTOGRAM_MODE_CDF
                  ? buildCdfBins(matchedOverlayBins)
                  : matchedOverlayBins;
              const values = displayOverlayBins.map((bin) => {
                if (!bin) return null;
                const numeric = Number(bin?.value);
                if (!Number.isFinite(numeric)) return null;
                return yScale === "log" ? signedLog10(numeric) : numeric;
              });
              const relative = displayOverlayBins.map((bin) => {
                if (!bin) return null;
                const value = Number(bin?.value);
                const error = numberOrNaN(bin?.error);
                if (!Number.isFinite(value) || !Number.isFinite(error) || value === 0) return null;
                return Math.abs(error / value);
              });
              const absoluteError = values.map((value, index) => {
                if (!Number.isFinite(value)) return null;
                const sourceBin = displayOverlayBins[index];
                const err = numberOrNaN(sourceBin?.error);
                if (!Number.isFinite(err) || err <= 0) return null;
                const sourceValue = Number(sourceBin?.value);
                if (!Number.isFinite(sourceValue)) return null;
                const yLowRaw = sourceValue - Math.abs(err);
                const yHighRaw = sourceValue + Math.abs(err);
                const yLow = yScale === "log" ? signedLog10(yLowRaw) : yLowRaw;
                const yHigh = yScale === "log" ? signedLog10(yHighRaw) : yHighRaw;
                return [index, yLow, yHigh];
              });
              return {
                id: `${bundle.id}-${selectedName}`,
                name: seriesLabel,
                color,
                discreteValues: values,
                discreteRelative: relative,
                discreteAbsError: absoluteError.filter(Boolean),
                ratioData: buildOneMinusRatioPoints(bins, displayOverlayBins, true, effectiveXScale),
              };
            }
            const key = seriesKey(currentHistogramName, bundle.label, selectedName);
            const factor = rebinFactor;
            const rebinnedOverlay = rebinView(buildHistogramData(histogram.bins), factor, view.density_inputs?.[key] === true);
            const overlayCanonicalBins = rebinnedOverlay.bins;
            const displayOverlayBins = histogramMode === HISTOGRAM_MODE_CDF ? buildCdfBins(overlayCanonicalBins) : overlayCanonicalBins;
            const projected = buildOverlaySeriesFromBins(displayOverlayBins, yScale, effectiveXScale);
            const matched = histogramMode === HISTOGRAM_MODE_CDF
              ? alignCumulativeBins(bins, displayOverlayBins)
              : alignComparisonBins(rebinned.bins, overlayCanonicalBins);
            return {
              id: `${bundle.id}-${selectedName}`, name: seriesLabel, color,
              rebinError: rebinnedOverlay.error,
              merged: factor > 1 || (!binsShareEdges(rebinned.bins, overlayCanonicalBins) && matched.some(Boolean)),
              unmatched: matched.some((bin) => bin == null),
              valueStep: projected.valueStep,
              relativeStep: projected.relativeStep,
              absError: projected.absError,
              ratioData: rebinned.error || rebinnedOverlay.error ? [] : buildOneMinusRatioPoints(bins, matched, false, effectiveXScale),
            };
          });
        })
        .filter(Boolean),
    [
      bins,
      rebinned.bins,
      rebinned.error,
      currentHistogramName,
      rebinFactor,
      view.density_inputs,
      comparedBundleSelections,
      discreteBaseKeys,
      discreteBaseSortedCanonicalIndices,
      effectiveXScale,
      histogramMode,
      isDiscrete,
      yScale,
    ],
  );
  const embeddedOverlaySeries = useMemo(
    () =>
      asArray(state?.overlay_histograms)
        .map((overlay, overlayIndex) => {
          const overlayBins = asArray(overlay?.bins);
          if (overlayBins.length === 0) return null;
          const overlayName =
            typeof overlay?.name === "string" && overlay.name.trim().length > 0
              ? overlay.name
              : `overlay_${overlayIndex + 1}`;
          const overlayColor =
            typeof overlay?.color === "string" && overlay.color.trim().length > 0
              ? overlay.color
              : histogramOverlayColors[overlayIndex % histogramOverlayColors.length];

          if (isDiscrete) {
            const overlayCanonicalBins = buildHistogramData(overlayBins);
            const overlayBinByKey = new Map(
              overlayCanonicalBins.map((bin, index) => [discreteHistogramBinKey(bin, index), bin]),
            );
            const matchedOverlayBins = discreteBaseKeys.map((key) => overlayBinByKey.get(key) || null);
            const displayOverlayBins =
              histogramMode === HISTOGRAM_MODE_CDF
                ? buildCdfBins(matchedOverlayBins)
                : matchedOverlayBins;
            const values = displayOverlayBins.map((bin) => {
              if (!bin) return null;
              const numeric = Number(bin?.value);
              if (!Number.isFinite(numeric)) return null;
              return yScale === "log" ? signedLog10(numeric) : numeric;
            });
            const relative = displayOverlayBins.map((bin) => {
              if (!bin) return null;
              const value = Number(bin?.value);
              const error = numberOrNaN(bin?.error);
              if (!Number.isFinite(value) || !Number.isFinite(error) || value === 0) return null;
              return Math.abs(error / value);
            });
            const absoluteError = values.map((value, index) => {
              if (!Number.isFinite(value)) return null;
              const sourceBin = displayOverlayBins[index];
              const err = numberOrNaN(sourceBin?.error);
              if (!Number.isFinite(err) || err <= 0) return null;
              const sourceValue = Number(sourceBin?.value);
              if (!Number.isFinite(sourceValue)) return null;
              const yLowRaw = sourceValue - Math.abs(err);
              const yHighRaw = sourceValue + Math.abs(err);
              const yLow = yScale === "log" ? signedLog10(yLowRaw) : yLowRaw;
              const yHigh = yScale === "log" ? signedLog10(yHighRaw) : yHighRaw;
              return [index, yLow, yHigh];
            });
            return {
              id: `embedded-overlay-${overlayIndex}`,
              name: overlayName,
              color: overlayColor,
              discreteValues: values,
              discreteRelative: relative,
              discreteAbsError: absoluteError.filter(Boolean),
              ratioData: buildOneMinusRatioPoints(bins, displayOverlayBins, true, effectiveXScale),
            };
          }
          const originalOverlayBins = buildHistogramData(overlayBins).sort((left, right) => Number(left?.start) - Number(right?.start));
          const mergedOverlay = canRebin ? rebinView(originalOverlayBins, rebinFactor) : { bins: originalOverlayBins };
          const overlayCanonicalBins = mergedOverlay.bins;
          const displayOverlayBins =
            histogramMode === HISTOGRAM_MODE_CDF ? buildCdfBins(overlayCanonicalBins) : overlayCanonicalBins;
          const useSharedEdges = state?.overlay_alignment === "shared_edges" && binsShareEdges(bins, displayOverlayBins);
          const projected = useSharedEdges
            ? buildOverlaySeriesFromBins(displayOverlayBins, yScale, effectiveXScale)
            : buildOverlaySeriesFromBins(
                projectBinsToReferenceBins(bins, displayOverlayBins).filter(Boolean),
                yScale,
                effectiveXScale,
              );
          return {
            id: `embedded-overlay-${overlayIndex}`,
            name: overlayName,
            color: overlayColor,
            rebinError: mergedOverlay.error,
            suppressErrorBars: overlay?.suppress_error_bars === true,
            valueStep: projected.valueStep,
            relativeStep: projected.relativeStep,
            absError: projected.absError,
            ratioData: buildOneMinusRatioPoints(
              bins,
              useSharedEdges ? displayOverlayBins : projectBinsToReferenceBins(bins, displayOverlayBins),
              false,
              effectiveXScale,
            ),
          };
        })
        .filter(Boolean),
    [bins, canRebin, rebinFactor, discreteBaseKeys, effectiveXScale, histogramMode, isDiscrete, state?.overlay_alignment, state?.overlay_histograms, yScale],
  );
  const overlaySeries = useMemo(
    () => [...comparedOverlaySeries, ...embeddedOverlaySeries],
    [comparedOverlaySeries, embeddedOverlaySeries],
  );

  const xDomain = useMemo(() => {
    if (isDiscrete) return null;
    if (effectiveXScale !== "log") return fitHistogramXDomain(bins);
    const positiveEdges = bins
      .flatMap((bin) => [Number(bin?.start), Number(bin?.stop)])
      .filter((value) => Number.isFinite(value) && value > 0);
    if (positiveEdges.length === 0) return [Number.EPSILON, 1];
    const min = positiveEdges.reduce((a, b) => Math.min(a, b), Infinity);
    const max = positiveEdges.reduce((a, b) => Math.max(a, b), -Infinity);
    return [Math.max(min, Number.EPSILON), Math.max(max, min * (1 + Number.EPSILON))];
  }, [bins, effectiveXScale, isDiscrete]);
  const visibleXRange = useMemo(
    () => (isDiscrete ? null : visibleXRangeFromZoomWithScale(xDomain, zoomRange, effectiveXScale)),
    [xDomain, effectiveXScale, zoomRange, isDiscrete],
  );
  const yDomain = useMemo(() => {
    const baseDomain = buildHistogramYDomain(bins, yScale, visibleXRange);
    const extraValues = Number.isFinite(state?.reference_value)
      ? [yScale === "log" ? signedLog10(state.reference_value) : state.reference_value] : [];
    if (state?.zero_baseline && yScale === "linear") extraValues.push(0);
    for (const overlay of asArray(overlaySeries)) {
      if (isDiscrete) {
        for (const y of asArray(overlay?.discreteValues)) {
          const numeric = Number(y);
          if (Number.isFinite(numeric)) extraValues.push(numeric);
        }
        for (const entry of asArray(overlay?.discreteAbsError)) {
          const low = Number(entry?.[1]);
          const high = Number(entry?.[2]);
          if (Number.isFinite(low)) extraValues.push(low);
          if (Number.isFinite(high)) extraValues.push(high);
        }
        continue;
      }
      for (const point of asArray(overlay?.valueStep)) {
        const x = Number(point?.[0]);
        const y = Number(point?.[1]);
        if (!Number.isFinite(x) || !Number.isFinite(y)) continue;
        if (visibleXRange && (x < visibleXRange.min || x > visibleXRange.max)) continue;
        extraValues.push(y);
      }
      for (const entry of asArray(overlay?.absError)) {
        const x = Number(entry?.[0]);
        const low = Number(entry?.[1]);
        const high = Number(entry?.[2]);
        if (!Number.isFinite(x)) continue;
        if (visibleXRange && (x < visibleXRange.min || x > visibleXRange.max)) continue;
        if (Number.isFinite(low)) extraValues.push(low);
        if (Number.isFinite(high)) extraValues.push(high);
      }
    }
    if (isDiscrete && pdfComparisonData) {
      for (const entry of asArray(pdfComparisonData.markerData)) {
        const numeric = Number(entry?.value);
        if (Number.isFinite(numeric)) extraValues.push(numeric);
      }
      for (const entry of asArray(pdfComparisonData.deltaData)) {
        const low = Number(entry?.[1]);
        const high = Number(entry?.[2]);
        if (Number.isFinite(low)) extraValues.push(low);
        if (Number.isFinite(high)) extraValues.push(high);
      }
    }
    if (extraValues.length === 0) return baseDomain;
    const baseMin = Number(baseDomain?.[0]);
    const baseMax = Number(baseDomain?.[1]);
    const candidates = [
      ...extraValues,
      ...(Number.isFinite(baseMin) ? [baseMin] : []),
      ...(Number.isFinite(baseMax) ? [baseMax] : []),
    ].filter((value) => Number.isFinite(value));
    const domain = fitDomain(candidates);
    return state?.zero_baseline && yScale === "linear" ? [0, domain[1]] : domain;
  }, [bins, isDiscrete, overlaySeries, pdfComparisonData, visibleXRange, yScale, state?.reference_value, state?.zero_baseline]);
  const relativeErrorYDomain = useMemo(
    () => buildRelativeErrorYDomain(isDiscrete ? discreteRelativeErrorData : relativeErrorData, visibleXRange),
    [discreteRelativeErrorData, isDiscrete, relativeErrorData, visibleXRange],
  );
  const binErrorData = useMemo(
    () =>
      bins
        .map((bin, index) => {
          const x = isDiscrete ? null : Number(bin?.x);
          const y = Number(bin?.value);
          const err = numberOrNaN(bin?.error);
          if (isDiscrete) {
            if (!Number.isFinite(y) || !Number.isFinite(err) || err <= 0) return null;
            const yLowRaw = y - Math.abs(err);
            const yHighRaw = y + Math.abs(err);
            const yLow = yScale === "log" ? signedLog10(yLowRaw) : yLowRaw;
            const yHigh = yScale === "log" ? signedLog10(yHighRaw) : yHighRaw;
            return [index, yLow, yHigh];
          }
          if (!Number.isFinite(x) || !Number.isFinite(y) || !Number.isFinite(err) || err <= 0) {
            return null;
          }
          const yLowRaw = y - Math.abs(err);
          const yHighRaw = y + Math.abs(err);
          const yLow = yScale === "log" ? signedLog10(yLowRaw) : yLowRaw;
          const yHigh = yScale === "log" ? signedLog10(yHighRaw) : yHighRaw;
          if (effectiveXScale === "log" && x <= 0) return null;
          return [x, yLow, yHigh];
        })
        .filter(Boolean),
    [bins, effectiveXScale, yScale, isDiscrete],
  );
  const histogramOption = useMemo(
    () =>
      buildHistogramOption({
        binErrorData,
        primaryLabel: state?.series_label,
        yLabel: state?.y_label,
        referenceValue: state?.reference_value,
        bins,
        categories,
        effectiveXScale,
        isDiscrete,
        metricDescriptors,
        overlaySeries,
        panelId,
        pdfComparisonData,
        selectedView,
        stepData,
        xDomain,
        yDomain,
        yScale,
        yZoomRange,
        zoomRange,
      }),
    [
      state?.series_label,
      state?.y_label,
      state?.reference_value,
      binErrorData,
      bins,
      categories,
      effectiveXScale,
      isDiscrete,
      metricDescriptors,
      overlaySeries,
      panelId,
      pdfComparisonData,
      selectedView,
      stepData,
      xDomain,
      yDomain,
      yScale,
      yZoomRange,
      zoomRange,
    ],
  );

  const relativeOption = useMemo(
    () =>
      buildRelativeHistogramOption({
        bins,
        categories,
        discreteRelativeErrorData,
        effectiveXScale,
        isDiscrete,
        overlaySeries,
        panelId,
        relativeErrorData,
        relativeErrorYDomain,
        xDomain,
        yZoomRange,
        zoomRange,
      }),
    [
      bins,
      categories,
      discreteRelativeErrorData,
      effectiveXScale,
      isDiscrete,
      overlaySeries,
      panelId,
      relativeErrorData,
      relativeErrorYDomain,
      xDomain,
      yZoomRange,
      zoomRange,
    ],
  );

  const ratioOption = useMemo(
    () =>
      buildRatioHistogramOption({
        bins,
        categories,
        effectiveXScale,
        fitDomain,
        isDiscrete,
        overlaySeries,
        panelId,
        xDomain,
        yZoomRange,
        zoomRange,
      }),
    [bins, categories, effectiveXScale, isDiscrete, overlaySeries, panelId, xDomain, yZoomRange, zoomRange],
  );

  const onDataZoom = useMemo(
    () => ({
      datazoom: (event) => {
        const next = readDataZoomRanges(event);
        if (!next || typeof onValueChange !== "function" || !sourcePanelId) return;
        const nextX = next.x || zoomRange;
        const nextY = next.y || yZoomRange;
        const xChanged = Boolean(next.x) && zoomRangeChanged(zoomRange, nextX);
        const yChanged = Boolean(next.y) && zoomRangeChanged(yZoomRange, nextY);
        if (!xChanged && !yChanged) return;
        onValueChange(
          sourcePanelId,
          isBundleControlled
            ? writeHistogramBundlePanelValue(value, { zoom: nextX, yZoom: nextY })
            : writeZoomPanelValue(value, nextX, null, nextY),
          false,
        );
      },
    }),
    [isBundleControlled, onValueChange, sourcePanelId, value, yZoomRange, zoomRange],
  );

  // PDF pages use the same plot options, without mounting interactive charts.
  if (renderPlots && recordedRebin.loading) return null;
  if (renderPlots) return renderPlots({
    histogramOption, relativeOption: showRelativeErrors ? relativeOption : null,
    ratioOption: showRatio ? ratioOption : null, bins,
    errors: [rebinned.error, ...overlaySeries.map((series) => series.rebinError)].filter(Boolean),
    approximateErrors: (rebinFactor > 1 && !recordedRebin.exact) || comparedOverlaySeries.some((series) => series.merged),
    cumulativeErrorsUnavailable: histogramMode === HISTOGRAM_MODE_CDF,
    unmatchedComparison: comparedOverlaySeries.some((series) => series.unmatched),
  });
  if (bins.length === 0) return <EmptyPlotPanel title={displayTitle} />;
  return (
    <Card variant="outlined">
      <CardContent>
        <PanelHeader title={displayTitle}>
          {showExportAction || showResetViewAction ? (
            <FigureExportActions
              baseName={state?.name || state?.panel_id || title || "histogram"}
              displayTitle={displayTitle}
              showExport={showExportAction && !recordedRebin.error}
              payload={{ panel_id: state?.panel_id ?? null, kind: "histogram", state: { ...state, bins }, comparison_series: comparedOverlaySeries, histogram_mode: histogramMode, rebin_factor: rebinFactor, comparison_density_inputs: view.density_inputs, uncertainty_note: recordedRebin.exact ? "Source merged-bin errors use recorded statistics. Comparison merges may use the uncorrelated-bin approximation." : "Merged-bin errors assume uncorrelated bins. Cumulative uncertainties are not displayed.", xScale: effectiveXScale, yScale }}
              elementRef={figureRef}
              onResetView={
                showResetViewAction ? () => {
                  changeRebinView({ resetRebin: true, zoom: FULL_ZOOM, yZoom: FULL_ZOOM });
                  if (!isBundleControlled && onValueChange) onValueChange(sourcePanelId, writeZoomPanelValue(value, FULL_ZOOM, null, FULL_ZOOM), false);
                } : null
              }
            />
          ) : null}
          <PanelInfo title={displayTitle} notes={[
            "Merge bins applies the same grouping to the result and every selected comparison, limited by the shortest selected histogram. It changes the display only; a smaller final group is retained.",
            recordedRebin.exact ? "Source bins use recorded moments, including covariance where required. Uncertainties appear only when available; comparison merges may still use the uncorrelated-bin approximation." : "Merged-bin errors use an uncorrelated-bin approximation when the necessary moments are unavailable.",
            recordedRebin.reason || "Covariance recording follows the observable definition; this view does not enable it.",
            "Cumulative uncertainties are not displayed.",
            "The comparison plot shows 1 − result / reference, with agreement at zero. Matching intervals or exact sums of finer bins are required.",
          ]} />
        </PanelHeader>
        <ControlBar sx={{ mb: 2 }}>
          {extraControls}
          {canRebin && <RebinControl value={rebinFactor} max={mergeLimit}
            onChange={(factor) => changeRebinView({ rebinFactors: { [baseRebinKey]: factor } })} />}
          {canRebin && <Typography variant="caption" color="text.secondary" sx={{ minWidth: 160 }}>
            {recordedRebin.loading ? "Checking recorded statistics…" : recordedRebin.error ? "Rebin unavailable" : rebinFactor > 1 ? recordedRebin.exact ? recordedRebin.statistical_status?.marginal_uncertainties === "available" ? "Recorded uncertainty" : "Uncertainty unavailable" : "Approximate merged errors" : "\u00a0"}
          </Typography>}
          {declaredViews.length > 1 ? (
            <FormControl size="small" sx={{ minWidth: 152 }}>
              <Select
                value={selectedView.id}
                onChange={(event) => {
                  const next = String(event.target.value || "");
                  if (isBundleControlled && sourcePanelId && typeof onValueChange === "function" && currentHistogramName) {
                    onValueChange(
                      sourcePanelId,
                      writeHistogramBundlePanelValue(value, {
                        selectedViewByHistogram: { [currentHistogramName]: next },
                      }),
                      false,
                    );
                    return;
                  }
                  setLocalSelectedViewId(next);
                }}
                sx={histogramSelectSx}
              >
                {declaredViews.map((view) => (
                  <MenuItem key={view.id} value={view.id}>
                    {view.label}
                  </MenuItem>
                ))}
              </Select>
            </FormControl>
          ) : null}
          {showPdfCdfControl && <ToggleButtonGroup size="small" exclusive aria-label="Histogram display" value={histogramMode}
            onChange={(_, next) => {
              if (!next) return;
              if (isBundleControlled && onValueChange) onValueChange(sourcePanelId, writeHistogramBundlePanelValue(value, { histogramMode: next }), false);
              else setLocalHistogramMode(next);
            }}>
            <ToggleButton value={HISTOGRAM_MODE_PDF}>Histogram</ToggleButton>
            <ToggleButton value={HISTOGRAM_MODE_CDF}>Cumulative</ToggleButton>
          </ToggleButtonGroup>}
          {showRatioControl && ratioOption ? (
          <Button
            size="small"
            aria-pressed={showRatio}
            variant={showRatio ? "contained" : "outlined"}
            onClick={() => {
              const next = !showRatio;
              if (isBundleControlled && sourcePanelId && typeof onValueChange === "function") {
                onValueChange(sourcePanelId, writeHistogramBundlePanelValue(value, { showRatio: next }), false);
                return;
              }
              setLocalShowRatio(next);
            }}
          >
            Comparison
          </Button>
          ) : null}
          {showRelativeErrorControl ? (
          <Button
            size="small"
            aria-pressed={showRelativeErrors}
            variant={showRelativeErrors ? "contained" : "outlined"}
            onClick={() => {
              const next = !showRelativeErrors;
              if (isBundleControlled && sourcePanelId && typeof onValueChange === "function") {
                onValueChange(sourcePanelId, writeHistogramBundlePanelValue(value, { showRelativeError: next }), false);
                return;
              }
              setLocalShowRelativeErrors(next);
            }}
          >
            Relative error
          </Button>
          ) : null}
        </ControlBar>
        {(showXScaleControl || showScaleControls || (isDiscrete && showSortControl)) && <DisclosureField section label="Axes and ordering" sx={{ mb: 1 }}>
          <ControlBar>
          {showXScaleControl ? (
          <FormControl size="small" sx={{ minWidth: 128 }}>
            <Select
              inputProps={{ "aria-label": "X scale" }}
              value={effectiveXScale}
              disabled={isDiscrete}
              onChange={(event) => {
                const next = event.target.value;
                if (isDiscrete) {
                  return;
                }
                if (isBundleControlled && sourcePanelId && typeof onValueChange === "function") {
                  onValueChange(sourcePanelId, writeHistogramBundlePanelValue(value, { xScale: next }), false);
                  return;
                }
                setLocalXScale(next);
              }}
              sx={histogramSelectSx}
            >
              <MenuItem value="linear">X linear</MenuItem>
              <MenuItem value="log">X log</MenuItem>
            </Select>
          </FormControl>
          ) : null}
          {showScaleControls ? (
          <FormControl size="small" sx={{ minWidth: 128 }}>
            <Select
              inputProps={{ "aria-label": "Y scale" }}
              value={yScale}
              onChange={(event) => {
                const next = event.target.value;
                if (isBundleControlled && sourcePanelId && typeof onValueChange === "function") {
                  onValueChange(sourcePanelId, writeHistogramBundlePanelValue(value, { yScale: next }), false);
                  return;
                }
                setLocalYScale(next);
              }}
              sx={histogramSelectSx}
            >
              <MenuItem value="linear">Y linear</MenuItem>
              <MenuItem value="log">Y log</MenuItem>
            </Select>
          </FormControl>
          ) : null}
          {isDiscrete && showSortControl ? (
            <FormControl size="small" sx={{ minWidth: 156 }}>
              <Select
                value={requestedSortMode}
                onChange={(event) => {
                  const next = normalizeHistogramSortMode(event.target.value);
                  if (
                    isBundleControlled &&
                    sourcePanelId &&
                    typeof onValueChange === "function" &&
                    currentHistogramName
                  ) {
                    onValueChange(
                      sourcePanelId,
                      writeHistogramBundlePanelValue(value, {
                        sortModeByHistogram: { [currentHistogramName]: next },
                      }),
                      false,
                    );
                    return;
                  }
                  setLocalSortMode(next);
                }}
                sx={histogramSelectSx}
              >
                <MenuItem value={HISTOGRAM_SORT_CANONICAL}>Lexicographic</MenuItem>
                <MenuItem value={HISTOGRAM_SORT_BY_VALUE}>By value</MenuItem>
                <MenuItem value={HISTOGRAM_SORT_BY_ABS_VALUE}>By |value|</MenuItem>
              </Select>
            </FormControl>
          ) : null}
          </ControlBar>
        </DisclosureField>}
        {caption && <Box sx={{ mb: 1 }}>{caption}</Box>}
        {rebinned.error && <Alert severity="error">{rebinned.error} Original bins are shown.</Alert>}
        {overlaySeries.filter((series) => series.rebinError).map((series) =>
          <Alert severity="error" key={series.id}>{series.name}: {series.rebinError} Original bins are shown.</Alert>)}
        {comparedOverlaySeries.some((series) => series.unmatched) && <Alert severity="info" sx={{ mb: 1 }}>
          Comparisons use their own bin edges. Ratios are shown only for matching intervals or exact sums of finer bins.
        </Alert>}
        {comparedBundleSelections.length > 0 ? (
          <DisclosureField section label="Comparisons" value={`${comparedOverlaySeries.length} selected from ${comparedBundleSelections.length} bundle${comparedBundleSelections.length === 1 ? "" : "s"}`} sx={{ mb: 1.5 }}>
          <Box sx={{ display: "grid", gap: 1 }}>
            {comparedBundleSelections.map(({ bundle, selectionState }) => {
              const histogramNames = Object.keys(bundle.histograms || {}).filter(
                (name) => histogramSupportsComparison(bundle.histograms?.[name], isDiscrete),
              );
              const usedNames = new Set(
                asArray(selectionState.selectedHistograms).filter((value) => typeof value === "string"),
              );
              const hasAddableComparison = histogramNames.some((name) => !usedNames.has(name));
              return (
                <Box
                  key={bundle.id}
                  sx={{
                    display: "grid",
                    gap: 1,
                    border: "1px solid",
                    borderColor: "divider",
                    borderRadius: 1,
                    px: 1,
                    py: 0.75,
                  }}
                >
                  <Stack direction="row" spacing={1} alignItems="center" sx={{ flexWrap: "wrap", rowGap: 0.75 }}>
                    <Typography variant="caption" color="text.secondary" sx={{ minWidth: 0, mr: 0.5 }}>
                      {bundle.label}
                    </Typography>
                    {isDiscrete ? (
                      <Typography variant="caption" color="text.secondary">
                        Discrete matching is configured per histogram row. HwU has no category labels; unit-width integer bins default to index matching.
                      </Typography>
                    ) : null}
                    <Button
                      size="small"
                      variant="outlined"
                      disabled={!hasAddableComparison}
                      onClick={() =>
                        onAddComparedHistogram?.(sourcePanelId, bundle.id, currentHistogramName, isDiscrete, state?.title)
                      }
                    >
                      Add histogram
                    </Button>
                  </Stack>
                  <Box sx={{ display: "grid", gap: 0.75 }}>
                    {selectionState.selectedHistograms.map((comparedName, comparedIndex) => (
                      <Box
                        key={`${bundle.id}-${comparedIndex}`}
                        sx={{
                          display: "grid",
                          gridTemplateColumns: {
                            xs: "1fr auto",
                            sm: isDiscrete ? "minmax(0, 200px) 150px 150px auto" : "minmax(0, 1fr) 180px auto",
                          },
                          gap: 0.75,
                          alignItems: "center",
                        }}
                      >
                        <FormControl size="small">
                          <Select
                            inputProps={{ "aria-label": `Comparison histogram: ${bundle.label} / ${comparedIndex + 1}` }}
                            value={comparedName}
                            onChange={(event) => {
                              const nextSelectedHistograms = selectionState.selectedHistograms.slice();
                              nextSelectedHistograms[comparedIndex] = String(event.target.value || "");
                              const nextDiscreteAlignmentByHistogram = {
                                ...(selectionState.discreteAlignmentByHistogram || {}),
                              };
                              const nextSortModeByHistogram = {
                                ...(selectionState.sortModeByHistogram || {}),
                              };
                              const oldName = selectionState.selectedHistograms[comparedIndex];
                              const nextName = nextSelectedHistograms[comparedIndex];
                              if (oldName && oldName !== nextName && !nextSelectedHistograms.includes(oldName)) {
                                delete nextDiscreteAlignmentByHistogram[oldName];
                                delete nextSortModeByHistogram[oldName];
                              }
                              if (nextName && !nextDiscreteAlignmentByHistogram[nextName]) {
                                nextDiscreteAlignmentByHistogram[nextName] = bundle.histograms[nextName]?.source_format === "hwu" ? "by_index" : "by_key";
                              }
                              if (nextName && !nextSortModeByHistogram[nextName]) {
                                nextSortModeByHistogram[nextName] = HISTOGRAM_SORT_CANONICAL;
                              }
                              onUpdateBundleSelection?.(
                                sourcePanelId,
                                bundle.id,
                                currentHistogramName,
                                nextSelectedHistograms,
                                nextDiscreteAlignmentByHistogram,
                                nextSortModeByHistogram,
                              );
                            }}
                            sx={{ minWidth: 140, fontSize: "0.8125rem", ".MuiSelect-select": { py: 0.625 } }}
                          >
                            {histogramNames.map((name) => (
                              <MenuItem key={`${bundle.id}-${comparedIndex}-${name}`} value={name}>
                                {observableLabel(name, bundle.histograms[name]?.title)}
                              </MenuItem>
                            ))}
                          </Select>
                        </FormControl>
                        {!isDiscrete && <>
                          <FormControl size="small">
                            <Select inputProps={{ "aria-label": `Input values: ${bundle.label} / ${comparedName}` }}
                              value={view.density_inputs?.[seriesKey(currentHistogramName, bundle.label, comparedName)] ? "density" : "integral"}
                              onChange={(event) => changeRebinView({ densityInputs: { [seriesKey(currentHistogramName, bundle.label, comparedName)]: event.target.value === "density" } })}>
                              <MenuItem value="integral">Bin integrals</MenuItem>
                              <MenuItem value="density">Density per unit x</MenuItem>
                            </Select>
                          </FormControl>
                        </>}
                        {isDiscrete ? (
                          <FormControl size="small">
                            <Select
                              value={normalizeHistogramSortMode(selectionState.sortModeByHistogram?.[comparedName])}
                              onChange={(event) => {
                                const nextSortModeByHistogram = {
                                  ...(selectionState.sortModeByHistogram || {}),
                                  [comparedName]: normalizeHistogramSortMode(event.target.value),
                                };
                                onUpdateBundleSelection?.(
                                  sourcePanelId,
                                  bundle.id,
                                  currentHistogramName,
                                  selectionState.selectedHistograms,
                                  selectionState.discreteAlignmentByHistogram,
                                  nextSortModeByHistogram,
                                );
                              }}
                              sx={{ minWidth: 140, fontSize: "0.8125rem", ".MuiSelect-select": { py: 0.625 } }}
                            >
                              <MenuItem value={HISTOGRAM_SORT_CANONICAL}>Canonical</MenuItem>
                              <MenuItem value={HISTOGRAM_SORT_BY_VALUE}>By value</MenuItem>
                              <MenuItem value={HISTOGRAM_SORT_BY_ABS_VALUE}>By |value|</MenuItem>
                            </Select>
                          </FormControl>
                        ) : null}
                        {isDiscrete ? (
                          <FormControl size="small">
                            <Select
                              value={
                                selectionState.discreteAlignmentByHistogram?.[comparedName] === "by_index"
                                  ? "by_index"
                                  : "by_key"
                              }
                              onChange={(event) => {
                                const nextDiscreteAlignmentByHistogram = {
                                  ...(selectionState.discreteAlignmentByHistogram || {}),
                                  [comparedName]: event.target.value === "by_index" ? "by_index" : "by_key",
                                };
                                onUpdateBundleSelection?.(
                                  sourcePanelId,
                                  bundle.id,
                                  currentHistogramName,
                                  selectionState.selectedHistograms,
                                  nextDiscreteAlignmentByHistogram,
                                  selectionState.sortModeByHistogram,
                                );
                              }}
                              sx={{ minWidth: 140, fontSize: "0.8125rem", ".MuiSelect-select": { py: 0.625 } }}
                            >
                              <MenuItem value="by_key">Match: key</MenuItem>
                              <MenuItem value="by_index">Match: index</MenuItem>
                            </Select>
                          </FormControl>
                        ) : null}
                        <Button
                          size="small"
                          variant="text"
                          color="error"
                          onClick={() =>
                            onRemoveComparedHistogram?.(sourcePanelId, bundle.id, currentHistogramName, comparedIndex, state?.title, isDiscrete)
                          }
                        >
                          Remove
                        </Button>
                      </Box>
                    ))}
                  </Box>
                </Box>
              );
            })}
          </Box>
          </DisclosureField>
        ) : null}
        <Box ref={figureRef} sx={{ width: "100%", display: "grid", gridTemplateColumns: "minmax(0, 1fr)", gap: 2 }}>
          <Box sx={{ width: "100%", height: 280 }}>
            <LazyChart
              ref={echartsRef}
              option={histogramOption}
              notMerge={!isDiscrete || Boolean(state?.selection)}
              onEvents={onDataZoom}
              lazyUpdate
              opts={{ renderer: "canvas" }}
              style={{ width: "100%", height: "100%" }}
            />
          </Box>
          {showRelativeErrors && relativeOption ? (
            <Box>
              <Typography variant="caption" color="text.secondary">
                Relative error
              </Typography>
              <Box sx={{ width: "100%", height: 168 }}>
                <LazyChart
                  option={relativeOption}
                  notMerge
                  onEvents={onDataZoom}
                  lazyUpdate
                  opts={{ renderer: "canvas" }}
                  style={{ width: "100%", height: "100%" }}
                />
              </Box>
            </Box>
          ) : null}
          {showRatio && ratioOption ? (
            <Box>
              <Typography variant="caption" color="text.secondary">
                Comparison: 1 − result / reference · agreement at 0
              </Typography>
              <Box sx={{ width: "100%", height: 188 }}>
                <LazyChart
                  option={ratioOption}
                  notMerge
                  onEvents={onDataZoom}
                  lazyUpdate
                  opts={{ renderer: "canvas" }}
                  style={{ width: "100%", height: "100%" }}
                />
              </Box>
            </Box>
          ) : null}
        </Box>
      </CardContent>
    </Card>
  );
};


export default HistogramPanel;
