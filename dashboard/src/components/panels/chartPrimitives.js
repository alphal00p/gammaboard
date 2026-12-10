import { formatScientific } from "../../utils/formatters";

export const baseCartesianGrid = {
  left: 56,
  right: 20,
  top: 12,
  bottom: 48,
};

export const formatAxisValue = (value) => {
  const numeric = Number(value);
  return Number.isFinite(numeric) ? formatScientific(numeric, 3) : "";
};

export const inferXAxisLabel = (panelId) =>
  String(panelId || "").includes("_history") ? "Nr samples" : null;

export const baseAxisLabel = {
  fontSize: 12,
  formatter: formatAxisValue,
};

export const BAND_FILL = "rgba(124,138,150,0.22)";

/** A `#rrggbb` colour at `alpha`; other notations fall back to the neutral band. */
export const translucent = (color, alpha) => {
  const match = /^#([0-9a-f]{2})([0-9a-f]{2})([0-9a-f]{2})$/i.exec(String(color || ""));
  if (!match) return BAND_FILL;
  const [r, g, b] = match.slice(1).map((hex) => parseInt(hex, 16));
  return `rgba(${r},${g},${b},${alpha})`;
};

/**
 * Quadrilaterals between consecutive points' [y_min, y_max]. Points without
 * finite bounds, and `break_before` discontinuities, leave gaps in the band.
 */
export const buildBandSegments = (points) => {
  const segments = [];
  for (let index = 1; index < points.length; index += 1) {
    const left = points[index - 1];
    const right = points[index];
    if (right?.break_before) continue;
    if (left?.y_min == null || left?.y_max == null || right?.y_min == null || right?.y_max == null) continue;
    const segment = [left.x, left.y_min, left.y_max, right.x, right.y_min, right.y_max].map(Number);
    const [, yMin1, yMax1, , yMin2, yMax2] = segment;
    if (!segment.every(Number.isFinite) || yMax1 < yMin1 || yMax2 < yMin2) continue;
    segments.push(segment);
  }
  return segments;
};

export const buildBandSeries = ({ name, data, fill = BAND_FILL }) => ({
  name,
  type: "custom",
  // A long-lived history can exceed ECharts' 3,000-item threshold.
  // Draw the band with the line, rather than 400 segments/frame.
  progressive: 0,
  data,
  clip: true,
  silent: true,
  z: 1,
  tooltip: { show: false },
  renderItem: (params, api) => {
    const corners = [[0, 1], [0, 2], [3, 5], [3, 4]].map(([x, y]) =>
      api.coord([Number(api.value(x)), Number(api.value(y))]));
    if (corners.some((point) => !Number.isFinite(point?.[0]) || !Number.isFinite(point?.[1]))) return null;
    return {
      type: "polygon",
      shape: { points: corners },
      style: api.style({ fill, stroke: "none" }),
    };
  },
});

export const buildErrorBarSeries = ({ name = "error", data, color = "#7c8a96", capPx = 4 }) => ({
  type: "custom",
  name,
  data,
  clip: true,
  silent: true,
  z: 5,
  tooltip: { show: false },
  renderItem: (params, api) => {
    const xValue = Number(api.value(0));
    const yLowValue = Number(api.value(1));
    const yHighValue = Number(api.value(2));
    if (!Number.isFinite(xValue) || !Number.isFinite(yLowValue) || !Number.isFinite(yHighValue)) return null;
    const [xPx, yLowPx] = api.coord([xValue, yLowValue]);
    const [, yHighPx] = api.coord([xValue, yHighValue]);
    if (!Number.isFinite(xPx) || !Number.isFinite(yLowPx) || !Number.isFinite(yHighPx)) return null;
    const coordSys = params?.coordSys;
    if (!coordSys) return null;
    const left = Number(coordSys.x);
    const right = left + Number(coordSys.width);
    const top = Number(coordSys.y);
    const bottom = top + Number(coordSys.height);
    if (![left, right, top, bottom].every(Number.isFinite)) return null;
    if (xPx < left || xPx > right) return null;
    if ((yLowPx < top && yHighPx < top) || (yLowPx > bottom && yHighPx > bottom)) return null;
    const y1 = Math.max(top, Math.min(bottom, yLowPx));
    const y2 = Math.max(top, Math.min(bottom, yHighPx));
    const capLeft = Math.max(left, xPx - capPx);
    const capRight = Math.min(right, xPx + capPx);
    const line = (x1, y1, x2, y2) => ({
      type: "line",
      shape: { x1, y1, x2, y2 },
      style: { stroke: color, lineWidth: 1.2 },
    });
    return {
      type: "group",
      children: [line(xPx, y1, xPx, y2), line(capLeft, y1, capRight, y1), line(capLeft, y2, capRight, y2)],
    };
  },
});
