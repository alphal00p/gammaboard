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
