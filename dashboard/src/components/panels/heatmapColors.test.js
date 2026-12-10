import { expect, test } from "vitest";
import { buildScalarHeatmapScale, heatmapColorForValue } from "./heatmapColors";

const blue = [29, 78, 216];
const green = [22, 163, 74];
const red = [220, 38, 38];

test.each([
  { values: [-8, 1], min: -8, max: 1 },
  { values: [3, 3], min: 2.7, max: 3.3 },
  { values: [0, 0], min: -1, max: 1 },
  { values: [NaN, Infinity, null], min: 0, max: 1 },
])("uses the data range, padding only degenerate data: $values", ({ values, min, max }) => {
  expect(buildScalarHeatmapScale(values)).toEqual({ zmin: min, zmax: max });
});

test("excludes masked pixels and handles large rasters without argument spreading", () => {
  const pixels = new Array(300000).fill(-2);
  pixels[0] = -1000;
  pixels[1] = 1000;
  pixels[2] = 4;
  pixels[3] = NaN;
  expect(buildScalarHeatmapScale(pixels, new Set([0, 1]))).toEqual({ zmin: -2, zmax: 4 });
});

test("maps min, midpoint and max to blue, green and red, clipping outside the limits", () => {
  expect(heatmapColorForValue(-8, -8, 1)).toEqual(blue);
  expect(heatmapColorForValue(-3.5, -8, 1)).toEqual(green);
  expect(heatmapColorForValue(1, -8, 1)).toEqual(red);
  expect(heatmapColorForValue(-20, -8, 1)).toEqual(blue);
  expect(heatmapColorForValue(20, -8, 1)).toEqual(red);
  expect(heatmapColorForValue(NaN, -8, 1)).toEqual([255, 0, 255]);
});
