import { expect, test } from "vitest";
import {
  buildScalarHeatmapScale,
  buildSignedHeatmapScale,
  heatmapColorForValue,
  signedColorForValue,
  signedLegendGradient,
} from "./heatmapColors";
import { symlog } from "./symlog";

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

test("signed colours separate zero, both signs and invalid pixels at any size", () => {
  const limit = symlog(1e6, 1e-6);
  const color = (value) => signedColorForValue(symlog(value, 1e-6), limit);
  const distance = (left, right) => Math.hypot(...left.map((channel, i) => channel - right[i]));
  const zero = color(0);
  for (const tiny of [1e-300, 1e-12]) {
    const [below, above] = [color(-tiny), color(tiny)];
    expect(below[2]).toBeGreaterThan(below[0]);
    expect(above[0]).toBeGreaterThan(above[2]);
    expect(Math.min(distance(zero, below), distance(zero, above), distance(below, above))).toBeGreaterThan(60);
  }
  const brightness = [1e-9, 1e-3, 1, 1e3, 1e6].map((value) => color(value).reduce((sum, channel) => sum + channel));
  expect(brightness).toEqual([...brightness].sort((left, right) => right - left));
  expect(color(1e9)).toEqual(color(1e6));
  for (const missing of [NaN, null, undefined, Infinity]) expect(color(missing)).toEqual([255, 0, 255]);
  // Tiny nonzero raw values whose symlog underflows to 0 keep their sign when rawValue is supplied.
  const underflowNeg = signedColorForValue(0, 10, -1e-300);
  const underflowPos = signedColorForValue(0, 10, 1e-300);
  expect(underflowNeg[2]).toBeGreaterThan(underflowNeg[0]);
  expect(underflowPos[0]).toBeGreaterThan(underflowPos[2]);
});

test("signed limits always contain zero and skip masked pixels", () => {
  expect(buildSignedHeatmapScale([2, 5, NaN, -9], new Set([3]))).toEqual({ low: 0, high: 5, limit: 5 });
  expect(buildSignedHeatmapScale([-3, 2])).toEqual({ low: -3, high: 2, limit: 3 });
  for (const flat of [[], [0, 0], [NaN]]) expect(buildSignedHeatmapScale(flat)).toEqual({ low: 0, high: 0, limit: 0 });
});

test("the signed legend steps from blue to red exactly at zero and stays neutral for all-zero data", () => {
  const gradient = signedLegendGradient(-1, 3, 3);
  expect(gradient).toContain("#9dc8f7 25%, #f7b3ad 25%");
  expect(gradient).toMatch(/rgb\(95,15,18\) 100%\)$/);
  expect(signedLegendGradient(0, 4, 4)).not.toContain("#9dc8f7");
  expect(signedLegendGradient(0, 0, 0)).toBe("#f4f4f2");
});
