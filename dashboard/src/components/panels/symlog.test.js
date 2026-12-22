import { describe, expect, test } from "vitest";
import { autoLinthresh, parseLinthresh, symexp, symlog, symlogTicks } from "./symlog";

describe("symlog", () => {
  test("follows sgn(x) log10(1 + |x|/linthresh)", () => {
    expect(symlog(0, 1e-3)).toBe(0);
    expect(symlog(1e-3, 1e-3)).toBeCloseTo(Math.log10(2), 14);
    expect(symlog(9, 1)).toBeCloseTo(1, 14);
    expect(symlog(-9, 1)).toBeCloseTo(-1, 14);
    expect(symlog(99, 1) - symlog(9, 1)).toBeCloseTo(1, 14);
  });

  test("is linear and keeps the sign for tiny values", () => {
    for (const tiny of [1e-18, 1e-200, 1e-300]) {
      expect(symlog(tiny, 1)).toBeCloseTo(tiny / Math.LN10, 30);
      expect(symlog(tiny, 1)).toBeGreaterThan(0);
      expect(symlog(-tiny, 1)).toBe(-symlog(tiny, 1));
    }
    // 1 + x would already round to 1 here.
    expect(symlog(1e-17, 1) / 1e-17).toBeCloseTo(1 / Math.LN10, 12);
  });

  test("stays finite, odd and increasing up to the largest binary64 values", () => {
    expect(symlog(1e300, 1e-300)).toBeCloseTo(600, 10);
    expect(symlog(-Number.MAX_VALUE, Number.MIN_VALUE)).toBeLessThan(-600);
    const values = [0, 1e-320, 1e-12, 1e-6, 1, 3, 1e12, 1e200, 1e308];
    const scaled = values.map((value) => symlog(value, 1e-100));
    expect(scaled.every(Number.isFinite)).toBe(true);
    for (let i = 1; i < scaled.length; i += 1) expect(scaled[i]).toBeGreaterThan(scaled[i - 1]);
    expect(values.map((value) => symlog(-value, 1e-100)).slice(1)).toEqual(scaled.slice(1).map((value) => -value));
  });

  test.each([null, undefined, "", "n/a", NaN, Infinity, -Infinity])("has no position for %s", (value) => {
    expect(symlog(value, 1)).toBeNaN();
  });

  test.each([0, -1, NaN, Infinity, null])("rejects the threshold %s", (linthresh) => {
    expect(symlog(1, linthresh)).toBeNaN();
    expect(symexp(1, linthresh)).toBeNaN();
    expect(symlogTicks(-1, 1, linthresh)).toEqual([]);
  });

  test("symexp inverts it, including extreme decades", () => {
    for (const linthresh of [1e-12, 0.5, 1e6])
      for (const value of [0, 1e-9, -3e-4, 7, -1e11]) {
        const back = symexp(symlog(value, linthresh), linthresh);
        // Rounding is relative to the threshold inside the linear region.
        expect(Math.abs(back - value)).toBeLessThanOrEqual(1e-12 * Math.max(Math.abs(value), linthresh));
      }
    const huge = symexp(symlog(1e300, 1e-300), 1e-300);
    expect(Number.isFinite(huge)).toBe(true);
    expect(Math.abs(Math.log10(huge) - 300)).toBeLessThan(1e-10);
    const negHuge = symexp(symlog(-1e300, 1e-300), 1e-300);
    expect(Number.isFinite(negHuge) && negHuge < 0).toBe(true);
    for (const extreme of [1.79e308, -1.79e308, Number.MAX_VALUE, -Number.MAX_VALUE]) {
      const roundTripped = symexp(symlog(extreme, 1e-300), 1e-300);
      expect(Number.isFinite(roundTripped)).toBe(true);
      expect(Math.sign(roundTripped)).toBe(Math.sign(extreme));
      expect(Math.abs(Math.log10(Math.abs(roundTripped)) - Math.log10(Math.abs(extreme)))).toBeLessThan(1e-10);
    }
  });
});

describe("parseLinthresh", () => {
  test("accepts positive finite numbers only", () => {
    expect(parseLinthresh(" 1e-5 ")).toBe(1e-5);
    expect(parseLinthresh(2)).toBe(2);
    for (const text of ["", "  ", "1e-", "0", "-1", "Infinity", "abc", null, undefined]) expect(parseLinthresh(text)).toBeNull();
  });
});

describe("autoLinthresh", () => {
  test("resolves the smallest curve of a cancellation", () => {
    const bare = [1e6, -2e6, 5e6];
    const net = [3e-2, -4e-2, 0];
    expect(autoLinthresh([bare, bare.map((value) => -value), net])).toBe(1e-2);
    expect(autoLinthresh([bare])).toBe(1e6);
  });

  test("ignores zeros, missing values and a few vanishing outliers", () => {
    const values = [0, null, NaN, Infinity, 1e-30, ...new Array(40).fill(2)];
    expect(autoLinthresh([values])).toBe(1);
  });

  test("spans at most ten decades and never returns an unusable threshold", () => {
    expect(autoLinthresh([[1e4], [1e-200]])).toBe(1e-6);
    expect(autoLinthresh([[Number.MIN_VALUE]])).toBe(1e-307);
    expect(autoLinthresh([[1e308, 1e308]])).toBe(1e308);
    for (const empty of [[], [[]], [[0, -0]], [[null, NaN]]]) expect(autoLinthresh(empty)).toBe(1);
  });

  test("handles rasters too large for argument spreading", () => {
    expect(autoLinthresh([new Array(300000).fill(-0.5)])).toBe(0.1);
  });
});

describe("symlogTicks", () => {
  test("places zero and signed powers of ten in increasing order", () => {
    const ticks = symlogTicks(symlog(-150, 1), symlog(2000, 1), 1);
    expect(ticks.map((tick) => Number(symexp(tick, 1).toPrecision(6)))).toEqual([-100, -10, 0, 10, 100, 1000]);
  });

  test("thins wide ranges and keeps zero apart from its neighbours", () => {
    const [low, high] = [-16, 16];
    const ticks = symlogTicks(low, high, 1e-9);
    expect(ticks).toContain(0);
    expect(ticks.length).toBeGreaterThanOrEqual(5);
    expect(ticks.length).toBeLessThanOrEqual(10);
    for (let i = 1; i < ticks.length; i += 1) expect(ticks[i] - ticks[i - 1]).toBeGreaterThan(2);
  });

  test("falls back to even steps between decades", () => {
    const ticks = symlogTicks(5.2, 5.4, 1);
    expect(ticks).toHaveLength(6);
    expect([ticks[0], ticks.at(-1)]).toEqual([5.2, 5.4]);
  });

  test("has no ticks without a range", () => {
    for (const [low, high] of [[1, 1], [2, 1], [NaN, 1], ["auto", "auto"]]) expect(symlogTicks(low, high, 1)).toEqual([]);
  });
});
