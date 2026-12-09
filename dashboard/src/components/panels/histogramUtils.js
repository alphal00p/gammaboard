import { asArray } from "../../utils/collections";
import { formatCompactNumber, formatScientific, numberOrNaN } from "../../utils/formatters";
import { FULL_ZOOM, isObject, normalizeZoomRange } from "./panelView";

export const HISTOGRAM_SORT_CANONICAL = "canonical";
export const HISTOGRAM_SORT_BY_VALUE = "by_value";
export const HISTOGRAM_SORT_BY_ABS_VALUE = "by_abs_value";
export const HISTOGRAM_MODE_PDF = "pdf";
export const HISTOGRAM_MODE_CDF = "cdf";
export const HISTOGRAM_POSITIVE_COLOR = "#0a9396";
export const HISTOGRAM_NEGATIVE_COLOR = "#ca6702";
export const HISTOGRAM_ZERO_COLOR = "#6b7280";

const SIGNED_LOG_EPSILON = Number.EPSILON;

export const fitDomain = (values) => {
  const finiteValues = values.filter((value) => Number.isFinite(value));
  if (finiteValues.length === 0) return ["auto", "auto"];
  const min = finiteValues.reduce((a, b) => Math.min(a, b), Infinity);
  const max = finiteValues.reduce((a, b) => Math.max(a, b), -Infinity);
  if (min === max) {
    const padding = Math.abs(min) > 0 ? Math.abs(min) * 0.1 : 1;
    return [min - padding, max + padding];
  }
  const padding = (max - min) * 0.08;
  return [min - padding, max + padding];
};

export const fitXDomain = (values) => {
  const finiteValues = values.filter((value) => Number.isFinite(value));
  if (finiteValues.length === 0) return ["auto", "auto"];
  const min = finiteValues.reduce((a, b) => Math.min(a, b), Infinity);
  const max = finiteValues.reduce((a, b) => Math.max(a, b), -Infinity);
  if (min === max) {
    const padding = Math.abs(min) > 0 ? Math.abs(min) * 0.1 : 1;
    return [min - padding, max + padding];
  }
  return [min, max];
};

export const fitHistogramXDomain = (bins) => {
  const edges = bins.flatMap((bin) => [bin.start, bin.stop]).filter((value) => Number.isFinite(value));
  return fitXDomain(edges);
};

export const signedLog10 = (value) => {
  const numeric = Number(value);
  if (!Number.isFinite(numeric)) return Number.NaN;
  return Math.log10(Math.max(Math.abs(numeric), SIGNED_LOG_EPSILON));
};

export const formatSignedLogAxisValue = (value) => {
  const numeric = Number(value);
  if (!Number.isFinite(numeric)) return "n/a";
  return `10^${formatCompactNumber(numeric, 2)}`;
};

export const histogramSignColorFromRaw = (rawValue) => {
  const numeric = Number(rawValue);
  if (!Number.isFinite(numeric)) return HISTOGRAM_ZERO_COLOR;
  if (numeric < 0) return HISTOGRAM_NEGATIVE_COLOR;
  if (numeric > 0) return HISTOGRAM_POSITIVE_COLOR;
  return HISTOGRAM_ZERO_COLOR;
};

export const readHistogramBundleSelectedValue = (value) =>
  isObject(value) && typeof value.selected_histogram === "string" ? value.selected_histogram : null;

export const readHistogramBundleView = (value) => {
  if (!isObject(value)) return {};
  return isObject(value.histogram_view) ? value.histogram_view : {};
};

export const readHistogramZoomFromPanelValue = (value, fallback = FULL_ZOOM) => {
  const view = readHistogramBundleView(value);
  return normalizeZoomRange(view.zoom) || fallback;
};

export const readHistogramYZoomFromPanelValue = (value, fallback = FULL_ZOOM) => {
  const view = readHistogramBundleView(value);
  return normalizeZoomRange(view.y_zoom) || fallback;
};

export const readHistogramScaleFromPanelValue = (value, axis, fallback = "linear") => {
  const view = readHistogramBundleView(value);
  const scale = view?.[`${axis}_scale`];
  if (scale === "log") return "log";
  if (scale === "linear") return "linear";
  return fallback === "log" ? "log" : "linear";
};

export const readHistogramViewIdFromPanelValue = (value, histogramName = null) => {
  const view = readHistogramBundleView(value);
  const byHistogram = isObject(view.selected_view_by_histogram) ? view.selected_view_by_histogram : {};
  if (typeof histogramName === "string" && typeof byHistogram[histogramName] === "string") {
    return byHistogram[histogramName];
  }
  return null;
};

export const normalizeHistogramMode = (value) => (value === HISTOGRAM_MODE_CDF ? HISTOGRAM_MODE_CDF : HISTOGRAM_MODE_PDF);

export const writeHistogramBundlePanelValue = (
  current,
  {
    selectedHistogram = undefined,
    zoom = undefined,
    yZoom = undefined,
    xScale = undefined,
    yScale = undefined,
    showRelativeError = undefined,
    showRatio = undefined,
    selectedViewByHistogram = undefined,
    observableView = undefined,
    histogramMode = undefined,
    sortModeByHistogram = undefined,
    rebinFactors = undefined,
    densityInputs = undefined,
    resetRebin = false,
  } = {},
) => {
  const next = isObject(current) ? { ...current } : {};
  const nextView = isObject(next.histogram_view) ? { ...next.histogram_view } : {};
  if (observableView !== undefined) nextView.observable = observableView;
  if (isObject(rebinFactors)) nextView.rebin_factors = { ...nextView.rebin_factors, ...rebinFactors };
  if (isObject(densityInputs)) nextView.density_inputs = { ...nextView.density_inputs, ...densityInputs };
  if (resetRebin) delete nextView.rebin_factors;
  if (selectedHistogram !== undefined) next.selected_histogram = selectedHistogram;
  if (zoom !== undefined) nextView.zoom = normalizeZoomRange(zoom) || FULL_ZOOM;
  if (yZoom !== undefined) nextView.y_zoom = normalizeZoomRange(yZoom) || FULL_ZOOM;
  if (xScale !== undefined) nextView.x_scale = xScale === "log" ? "log" : "linear";
  if (yScale !== undefined) nextView.y_scale = yScale === "log" ? "log" : "linear";
  if (showRelativeError !== undefined) nextView.show_relative_error = Boolean(showRelativeError);
  if (showRatio !== undefined) nextView.show_ratio = Boolean(showRatio);
  if (isObject(selectedViewByHistogram)) {
    nextView.selected_view_by_histogram = {
      ...(isObject(nextView.selected_view_by_histogram) ? nextView.selected_view_by_histogram : {}),
      ...Object.fromEntries(
        Object.entries(selectedViewByHistogram).filter(
          ([name, selected]) => typeof name === "string" && typeof selected === "string",
        ),
      ),
    };
  }
  if (histogramMode !== undefined) nextView.display_mode = normalizeHistogramMode(histogramMode);
  if (isObject(sortModeByHistogram)) {
    const normalizedSortModes = Object.fromEntries(
      Object.entries(sortModeByHistogram)
        .filter(([name]) => typeof name === "string")
        .map(([name, value]) => [name, normalizeHistogramSortMode(value)]),
    );
    nextView.sort_mode_by_histogram = {
      ...(isObject(nextView.sort_mode_by_histogram) ? nextView.sort_mode_by_histogram : {}),
      ...normalizedSortModes,
    };
  }
  if (Object.keys(nextView).length > 0) next.histogram_view = nextView;
  return next;
};

const computeGammaLoopBinAverage = (bin, sampleCount) => {
  if (bin && Object.hasOwn(bin, "value")) return bin.value == null ? NaN : numberOrNaN(bin.value);
  if (bin?.estimate) return bin.estimate.mean == null ? NaN : numberOrNaN(bin.estimate.mean);
  const n = Number(sampleCount);
  const sumWeights = Number(bin?.sum_weights);
  if (!Number.isFinite(n) || n <= 0 || !Number.isFinite(sumWeights)) return NaN;
  return sumWeights / n;
};

const computeGammaLoopBinError = (bin, sampleCount) => {
  if (bin && Object.hasOwn(bin, "error")) return bin.error == null ? null : numberOrNaN(bin.error);
  if (bin?.estimate) return bin.estimate.error == null ? null : numberOrNaN(bin.estimate.error);
  const n = Number(sampleCount);
  const sumWeights = Number(bin?.sum_weights);
  const sumWeightsSquared = Number(bin?.sum_weights_squared);
  if (!Number.isFinite(n) || n <= 1 || bin?.sum_weights == null || bin?.sum_weights_squared == null || !Number.isFinite(sumWeights) || !Number.isFinite(sumWeightsSquared)) {
    return null;
  }
  if (bin.centered) {
    const { count, mean_left: mean, co_moment: spread } = bin.centered;
    if (!Number.isInteger(count) || count < 0 || count > n || !Number.isFinite(mean) || !(spread >= 0)) return null;
    return Math.sqrt((spread + mean * mean * (count / n) * (n - count)) / n / (n - 1));
  }
  return null;
};

export const normalizeGammaLoopHistogramBins = (histogram) => {
  const bins = asArray(histogram?.bins);
  const sampleCount = Number(histogram?.sample_count);
  const isDiscrete = bins.some((bin) => bin && (bin.bin_id != null || bin.label != null));
  return bins.map((bin, index) => {
    const binId = Number(bin?.bin_id);
    const start = isDiscrete ? (Number.isFinite(binId) ? binId : index) : Number(bin?.x_min);
    const stop = isDiscrete ? (Number.isFinite(binId) ? binId + 1 : index + 1) : Number(bin?.x_max);
    return {
      start,
      stop,
      value: computeGammaLoopBinAverage(bin, sampleCount),
      error: computeGammaLoopBinError(bin, sampleCount),
      pooled: bin?.pooled ?? null,
      label: bin?.label ?? null,
      bin_id: bin?.bin_id ?? null,
      entry_count: bin?.entry_count ?? null,
      sum_weights: bin?.sum_weights ?? null,
      sum_weights_squared: bin?.sum_weights_squared ?? null,
      mitigated_fill_count: bin?.mitigated_fill_count ?? null,
    };
  });
};

export const buildHistogramData = (bins) =>
  asArray(bins)
    .map((bin, index) => {
      const discrete = bin?.bin_id != null || bin?.label != null;
      const binId = bin?.bin_id ?? index;
      const start = numberOrNaN(bin?.start ?? bin?.x_min ?? (discrete ? binId : NaN));
      const stop = numberOrNaN(bin?.stop ?? bin?.x_max ?? (discrete ? Number(binId) + 1 : NaN));
      const value = bin?.value == null ? NaN : numberOrNaN(bin.value);
      const error = bin?.error == null ? NaN : numberOrNaN(bin.error);
      const x = Number.isFinite(start) && Number.isFinite(stop) ? (start + stop) / 2 : Number.NaN;
      return {
        ...bin,
        start,
        stop,
        x,
        value,
        error: Number.isFinite(error) ? error : null,
        rangeLabel:
          Number.isFinite(start) && Number.isFinite(stop)
            ? `${formatScientific(start, 4)} → ${formatScientific(stop, 4)}`
            : "n/a",
      };
    })
    .filter((bin) => Number.isFinite(bin.x));

export const buildCdfBins = (bins) => {
  let cumulativeValue = 0;
  return asArray(bins).map((bin) => {
    if (!bin) return null;
    // Unknown components make the cumulative estimate unknown too. Individual
    // bin errors cannot determine a sum's error without cross-bin covariance.
    cumulativeValue += bin.value == null ? NaN : numberOrNaN(bin.value);
    return { ...bin, value: cumulativeValue, error: null, pooled: null, comparison: null };
  });
};

export const buildHistogramStepData = (bins) => {
  const orderedBins = asArray(bins)
    .slice()
    .sort((left, right) => left.start - right.start);
  const points = [];
  for (const [index, bin] of orderedBins.entries()) {
    const rangeLabel = `${formatScientific(bin.start, 4)} → ${formatScientific(bin.stop, 4)}`;
    points.push({ x: bin.start, y: bin.value, error: bin.error, rangeLabel });
    points.push({ x: bin.stop, y: bin.value, error: bin.error, rangeLabel });
    const nextBin = orderedBins[index + 1];
    if (nextBin && nextBin.start !== bin.stop) {
      points.push({
        x: bin.stop,
        y: nextBin.value,
        error: nextBin.error,
        rangeLabel: `${formatScientific(nextBin.start, 4)} → ${formatScientific(nextBin.stop, 4)}`,
      });
    }
  }
  return points.filter((point) => Number.isFinite(point.x));
};

export const buildHistogramRenderData = (bins, scale) => {
  const stepData = buildHistogramStepData(bins);
  if (scale !== "log") return stepData;
  return stepData.map((point) => ({
    ...point,
    raw_y: Number(point.y),
    y: signedLog10(point.y),
    error: Number.isFinite(point.error) ? point.error : null,
  }));
};

export const buildRelativeErrorStepData = (bins) =>
  buildHistogramStepData(bins)
    .map((point) => {
      const value = Number(point?.y);
      const error = point?.error == null ? NaN : numberOrNaN(point.error);
      if (!Number.isFinite(value) || !Number.isFinite(error) || value === 0) {
        return { ...point, relative_error: null, positive_relative_error: null, negative_relative_error: null };
      }
      const relativeError = Math.abs(error / value);
      return {
        ...point,
        relative_error: relativeError,
        positive_relative_error: relativeError,
        negative_relative_error: -relativeError,
      };
    })
    .filter((point) => Number.isFinite(point.x));

export const buildDiscreteRelativeErrorData = (bins) =>
  asArray(bins).map((bin, index) => {
    const value = Number(bin?.value);
    const error = bin?.error == null ? NaN : numberOrNaN(bin.error);
    if (!Number.isFinite(value) || !Number.isFinite(error) || value === 0) {
      return { index, relative_error: null, positive_relative_error: null, negative_relative_error: null };
    }
    const relativeError = Math.abs(error / value);
    return {
      index,
      relative_error: relativeError,
      positive_relative_error: relativeError,
      negative_relative_error: -relativeError,
    };
  });

export const discreteHistogramBinKey = (bin, index) => {
  if (bin?.label != null) return `label:${String(bin.label)}`;
  if (bin?.bin_id != null) return `id:${String(bin.bin_id)}`;
  const start = Number(bin?.start);
  if (Number.isFinite(start)) return `start:${start}`;
  return `index:${index}`;
};

export const histogramIsDiscrete = (histogram) =>
  asArray(histogram?.bins).some((bin) => bin && (bin.label != null || bin.bin_id != null));

export const histogramSupportsComparison = (histogram, discrete) =>
  histogramIsDiscrete(histogram) === discrete || (discrete && histogram?.source_format === "hwu" &&
    asArray(histogram.bins).every((bin) => Number.isSafeInteger(bin.start) && bin.stop === bin.start + 1));

export const parseUploadedHistogramBundle = (payload) => {
  if (!isObject(payload)) throw new Error("bundle payload must be a JSON object");
  const histograms = payload?.histograms;
  if (!isObject(histograms)) throw new Error("bundle payload must contain a 'histograms' object");
  const entries = Object.entries(histograms).filter(
    ([name, histogram]) => typeof name === "string" && name.trim().length > 0 && isObject(histogram),
  );
  if (entries.length === 0) throw new Error("bundle payload contains no valid histograms");
  const normalizedHistograms = Object.create(null);
  entries.forEach(([name, histogram]) => {
    normalizedHistograms[name] = normalizeUploadedHistogram(name, histogram);
  });
  return {
    primaryHistogramName: typeof payload?.primary_histogram_name === "string" ? payload.primary_histogram_name : null,
    histograms: normalizedHistograms,
  };
};

const normalizeUploadedHistogram = (name, histogram) => {
  const bins = asArray(histogram?.bins);
  if (bins.length === 0) throw new Error(`histogram '${name}' must contain at least one bin`);

  const isNormalizedBins = bins.every(
    (bin) =>
      isObject(bin) &&
      bin.start != null && Number.isFinite(Number(bin.start)) &&
      bin.stop != null && Number.isFinite(Number(bin.stop)) &&
      bin.value != null && Number.isFinite(Number(bin.value)),
  );

  const normalizedBins = isNormalizedBins
    ? bins.map((bin, index) => {
        const start = Number(bin.start);
        const stop = Number(bin.stop);
        const value = Number(bin.value);
        const error = bin.error == null ? NaN : numberOrNaN(bin.error);
        if (bin.error != null && !Number.isFinite(error)) {
          throw new Error(`histogram '${name}' contains invalid uncertainty at index ${index}`);
        }
        if (!Number.isFinite(start) || !Number.isFinite(stop) || !Number.isFinite(value)) {
          throw new Error(`histogram '${name}' contains invalid normalized bin at index ${index}`);
        }
        return {
          start,
          stop,
          value,
          error: Number.isFinite(error) ? Math.abs(error) : null,
          label: bin?.label ?? null,
          bin_id: bin?.bin_id ?? null,
          entry_count: bin?.entry_count ?? null,
          sum_weights: bin?.sum_weights ?? null,
          sum_weights_squared: bin?.sum_weights_squared ?? null,
          mitigated_fill_count: bin?.mitigated_fill_count ?? null,
        };
      })
    : (() => {
        const sampleCount = Number(histogram?.sample_count);
        const hasGammaLoopBinShape = bins.every(
          (bin) =>
            isObject(bin) &&
            Number.isFinite(Number(bin?.x_min)) &&
            Number.isFinite(Number(bin?.x_max)) &&
            Number.isFinite(Number(bin?.sum_weights)) &&
            Number.isFinite(Number(bin?.sum_weights_squared)),
        );
        if (!hasGammaLoopBinShape || !Number.isFinite(sampleCount) || sampleCount < 0) {
          throw new Error(`histogram '${name}' uses unsupported bin syntax`);
        }
        return normalizeGammaLoopHistogramBins(histogram);
      })();

  if (
    normalizedBins.some(
      (bin) =>
        !Number.isFinite(Number(bin?.start)) ||
        !Number.isFinite(Number(bin?.stop)) ||
        !Number.isFinite(Number(bin?.value)) ||
        Number(bin?.start) >= Number(bin?.stop) ||
        (bin?.error != null && !Number.isFinite(numberOrNaN(bin.error))),
    )
  ) {
    throw new Error(`histogram '${name}' contains non-finite bin values`);
  }

  return {
    source_format: histogram.source_format,
    type_description: histogram.type_description,
    log_x_axis: histogram.log_x_axis,
    log_y_axis: histogram.log_y_axis,
    title: typeof histogram?.title === "string" && histogram.title.trim() ? histogram.title : name,
    bins: normalizedBins.map((bin) => ({
      start: Number(bin.start),
      stop: Number(bin.stop),
      value: Number(bin.value),
      error: bin.error == null ? null : Math.abs(numberOrNaN(bin.error)),
      pooled: bin?.pooled ?? null,
      label: bin?.label ?? null,
      bin_id: bin?.bin_id ?? null,
      entry_count: bin?.entry_count ?? null,
      sum_weights: bin?.sum_weights ?? null,
      sum_weights_squared: bin?.sum_weights_squared ?? null,
      mitigated_fill_count: bin?.mitigated_fill_count ?? null,
    })),
  };
};

export const histogramSelectionKey = (histogramName) =>
  typeof histogramName === "string" && histogramName.trim().length > 0 ? histogramName : "__default__";

export const normalizeHistogramSortMode = (value) => {
  if (value === HISTOGRAM_SORT_BY_VALUE) return HISTOGRAM_SORT_BY_VALUE;
  if (value === HISTOGRAM_SORT_BY_ABS_VALUE) return HISTOGRAM_SORT_BY_ABS_VALUE;
  return HISTOGRAM_SORT_CANONICAL;
};

export const sortHistogramBinsByMode = (bins, sortMode) => {
  const normalizedMode = normalizeHistogramSortMode(sortMode);
  if (normalizedMode === HISTOGRAM_SORT_CANONICAL) {
    return asArray(bins)
      .map((bin, index) => ({ bin, index, key: String(bin?.label ?? bin?.bin_id ?? index) }))
      .sort((left, right) => {
        const compared = left.key.localeCompare(right.key, undefined, { numeric: true });
        return compared || left.index - right.index;
      })
      .map((entry) => entry.bin);
  }
  return asArray(bins)
    .map((bin, index) => ({ bin, index, value: Number(bin?.value) }))
    .sort((left, right) => {
      const leftValue = Number.isFinite(left.value)
        ? normalizedMode === HISTOGRAM_SORT_BY_ABS_VALUE
          ? Math.abs(left.value)
          : left.value
        : Number.NEGATIVE_INFINITY;
      const rightValue = Number.isFinite(right.value)
        ? normalizedMode === HISTOGRAM_SORT_BY_ABS_VALUE
          ? Math.abs(right.value)
          : right.value
        : Number.NEGATIVE_INFINITY;
      if (leftValue !== rightValue) return rightValue - leftValue;
      return left.index - right.index;
    })
    .map((entry) => entry.bin);
};

export const normalizeHistogramSelectionState = (bundle, histogramName, { histogramTitle, isDiscrete } = {}) => {
  const key = histogramSelectionKey(histogramName);
  const stored = isObject(bundle?.selectionsByHistogram) ? bundle.selectionsByHistogram[key] : null;
  if (isObject(stored)) {
    const selectedHistograms = asArray(stored.selectedHistograms)
      .filter((value) => typeof value === "string")
      .filter((value, index, values) => values.indexOf(value) === index);
    const discreteAlignmentByHistogram = isObject(stored.discreteAlignmentByHistogram)
      ? Object.fromEntries(
          Object.entries(stored.discreteAlignmentByHistogram)
            .filter(([name, value]) => typeof name === "string" && typeof value === "string")
            .map(([name, value]) => [name, value === "by_index" ? "by_index" : "by_key"]),
        )
      : Object.fromEntries(selectedHistograms.map((name) => [name, "by_key"]));
    const sortModeByHistogram = isObject(stored.sortModeByHistogram)
      ? Object.fromEntries(
          Object.entries(stored.sortModeByHistogram)
            .filter(([name]) => typeof name === "string")
            .map(([name, value]) => [name, normalizeHistogramSortMode(value)]),
        )
      : Object.fromEntries(selectedHistograms.map((name) => [name, HISTOGRAM_SORT_CANONICAL]));
    return { key, selectedHistograms, discreteAlignmentByHistogram, sortModeByHistogram };
  }
  const compatibleNames = Object.keys(bundle?.histograms || {}).filter((name) =>
    isDiscrete == null || histogramSupportsComparison(bundle.histograms[name], isDiscrete));
  const titleMatches = compatibleNames.filter((name) => histogramTitle && (bundle.histograms[name]?.title || name) === histogramTitle);
  // Use identity/title matches only; an unrelated first histogram is not a
  // meaningful default reference. An explicitly empty selection stays empty.
  const candidate = compatibleNames.includes(histogramName) ? histogramName
    : titleMatches.length === 1 ? titleMatches[0] : null;
  const fallbackSelection = candidate == null ? [] : [candidate];
  return {
    key,
    selectedHistograms: fallbackSelection,
    discreteAlignmentByHistogram: Object.fromEntries(fallbackSelection.map((name) => [name, bundle.histograms[name]?.source_format === "hwu" ? "by_index" : "by_key"])),
    sortModeByHistogram: Object.fromEntries(fallbackSelection.map((name) => [name, HISTOGRAM_SORT_CANONICAL])),
  };
};

export const buildHistogramYDomain = (bins, scale, visibleXRange = null) => {
  const valuesInRange = asArray(bins)
    .filter((bin) => {
      if (!visibleXRange) return true;
      const x = Number(bin?.x);
      return Number.isFinite(x) && x >= visibleXRange.min && x <= visibleXRange.max;
    })
    .flatMap((bin) => [
      Number(bin?.y ?? bin?.value) - Number(bin?.error || 0),
      Number(bin?.y ?? bin?.value) + Number(bin?.error || 0),
      Number(bin?.y ?? bin?.value),
    ])
    .filter((value) => Number.isFinite(value));
  const values =
    valuesInRange.length > 0
      ? valuesInRange
      : asArray(bins)
          .flatMap((bin) => [
            Number(bin?.y ?? bin?.value) - Number(bin?.error || 0),
            Number(bin?.y ?? bin?.value) + Number(bin?.error || 0),
            Number(bin?.y ?? bin?.value),
          ])
          .filter((value) => Number.isFinite(value));
  if (values.length === 0) return ["auto", "auto"];
  if (scale === "log") return fitDomain(values.map((entry) => signedLog10(entry)).filter(Number.isFinite));
  return fitDomain(values);
};

export const buildRelativeErrorYDomain = (points, visibleXRange = null) => {
  const selectedPoints = asArray(points).filter((point) => {
    if (!visibleXRange) return true;
    const x = Number(point?.x ?? point?.index);
    return Number.isFinite(x) && x >= visibleXRange.min && x <= visibleXRange.max;
  });
  const sourcePoints = selectedPoints.length > 0 ? selectedPoints : asArray(points);
  const maxRelativeError = Math.max(
    0,
    ...sourcePoints.map((point) => numberOrNaN(point?.relative_error)).filter((value) => Number.isFinite(value)),
  );
  if (maxRelativeError <= 0) return [-1, 1];
  const padded = maxRelativeError * 1.08;
  return [-padded, padded];
};
