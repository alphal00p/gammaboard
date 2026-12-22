const scalarHeatmapColors = ["#1d4ed8", "#16a34a", "#dc2626"];
const hexToRgb = (hex) => [1, 3, 5].map((start) => Number.parseInt(hex.slice(start, start + 2), 16));
const scalarHeatmapRgb = scalarHeatmapColors.map(hexToRgb);

// The server only sends min/max images: blue at the minimum, red at the maximum.
export const heatmapLegendGradient =
  `linear-gradient(to top, ${scalarHeatmapColors[0]} 0%, ${scalarHeatmapColors[1]} 50%, ${scalarHeatmapColors[2]} 100%)`;

export const buildScalarHeatmapScale = (values, invalidIndices = null) => {
  let min = Infinity;
  let max = -Infinity;
  // Avoid spreading large images into Math.min/Math.max, and exclude masked
  // placeholder values as well as nonfinite pixels from automatic limits.
  values.forEach((value, index) => {
    if (!Number.isFinite(value) || invalidIndices?.has(index)) return;
    min = Math.min(min, value);
    max = Math.max(max, value);
  });
  if (!Number.isFinite(min)) return { zmin: 0, zmax: 1 };
  if (min === max) {
    const padding = Math.abs(min) > 0 ? Math.abs(min) * 0.1 : 1;
    return { zmin: min - padding, zmax: max + padding };
  }
  return { zmin: min, zmax: max };
};

const mixRgb = (left, right, t) => {
  const clamped = Math.max(0, Math.min(1, t));
  return left.map((channel, index) => Math.round(channel + (right[index] - channel) * clamped));
};

export const heatmapColorForValue = (value, zmin, zmax) => {
  if (!Number.isFinite(value)) return [255, 0, 255];
  const [negative, neutral, positive] = scalarHeatmapRgb;
  const ratio = zmax > zmin ? Math.max(0, Math.min(1, (value - zmin) / (zmax - zmin))) : 0.5;
  if (ratio <= 0.5) return mixRgb(negative, neutral, ratio * 2);
  return mixRgb(neutral, positive, (ratio - 0.5) * 2);
};

const invalidRgb = [255, 0, 255];
// Signed values keep a visible colour step across zero, however small they are.
const zeroHex = "#f4f4f2";
const negativeHex = ["#9dc8f7", "#2370cd", "#0e2f63"];
const positiveHex = ["#f7b3ad", "#d1342f", "#5f0f12"];
const zeroRgb = hexToRgb(zeroHex);
const negativeRgb = negativeHex.map(hexToRgb);
const positiveRgb = positiveHex.map(hexToRgb);

const branchColor = ([near, middle, far], t) =>
  t <= 0.5 ? mixRgb(near, middle, t * 2) : mixRgb(middle, far, (t - 0.5) * 2);

/** Blue below zero, red above, darker with size up to `limit`; only zero itself is neutral. */
export const signedColorForValue = (scaled, limit, rawValue = null) => {
  if (!Number.isFinite(scaled)) return invalidRgb;
  if (scaled === 0) {
    if (rawValue !== null && rawValue !== undefined && Number.isFinite(rawValue) && rawValue !== 0) {
      return rawValue < 0 ? negativeRgb[0] : positiveRgb[0];
    }
    return zeroRgb;
  }
  return branchColor(scaled < 0 ? negativeRgb : positiveRgb, limit > 0 ? Math.abs(scaled) / limit : 1);
};

/** The legend of `signedColorForValue` from `low` to `high`, which include zero. */
export const signedLegendGradient = (low, high, limit) => {
  if (low === high || limit === 0) return zeroHex;
  const percent = (scaled) => `${(100 * (scaled - low)) / (high - low)}%`;
  const stops = [];
  const add = (scaled) => stops.push(`rgb(${signedColorForValue(scaled, limit).join(",")}) ${percent(scaled)}`);
  if (low < 0) {
    if (low < -limit / 2) add(low);
    add(Math.max(low, -limit / 2));
    stops.push(`${negativeHex[0]} ${percent(0)}`);
  }
  if (high > 0) {
    stops.push(`${positiveHex[0]} ${percent(0)}`);
    add(Math.min(high, limit / 2));
    if (high > limit / 2) add(high);
  }
  return `linear-gradient(to top, ${stops.join(", ")})`;
};

/** Scaled limits of the data, extended to zero, and the size of the darkest colour. */
export const buildSignedHeatmapScale = (scaledValues, invalidIndices = null) => {
  let low = 0;
  let high = 0;
  scaledValues.forEach((value, index) => {
    if (!Number.isFinite(value) || invalidIndices?.has(index)) return;
    low = Math.min(low, value);
    high = Math.max(high, value);
  });
  return { low, high, limit: Math.max(-low, high) };
};
