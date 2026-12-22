// Symmetric log scale: sgn(x) * log10(1 + |x| / linthresh). It is linear around
// zero and gains one unit per decade beyond `linthresh`, so cancelling terms of
// opposite sign and very different size stay visible together.

const MAX_AUTO_DECADES = 10;
const AUTO_QUANTILE = 0.05;

/** The number in `value`, or NaN. Unlike `Number`, null and "" are not zero. */
const numeric = (value) => (value == null || value === "" ? NaN : Number(value));

export const isLinthresh = (value) => Number.isFinite(value) && value > 0;

/** A positive finite threshold typed by the user, or null for anything else. */
export const parseLinthresh = (text) => {
  const value = numeric(typeof text === "string" ? text.trim() : text);
  return isLinthresh(value) ? value : null;
};

/** Signed log of `value`; NaN for missing or nonfinite values. */
export const symlog = (value, linthresh) => {
  const x = numeric(value);
  if (!Number.isFinite(x) || !isLinthresh(linthresh)) return NaN;
  const ratio = Math.abs(x) / linthresh;
  // The ratio overflows for the largest values; 1 is negligible there.
  const magnitude = Number.isFinite(ratio)
    ? Math.log1p(ratio) / Math.LN10
    : Math.log10(Math.abs(x)) - Math.log10(linthresh);
  return x < 0 ? -magnitude : magnitude;
};

const MAX_LOG10 = Math.log10(Number.MAX_VALUE);

/** Inverse of `symlog`, using a logarithmic fallback when `expm1` overflows. */
export const symexp = (scaled, linthresh) => {
  const y = numeric(scaled);
  if (!Number.isFinite(y) || !isLinthresh(linthresh)) return NaN;
  const absY = Math.abs(y);
  let magnitude = linthresh * Math.expm1(absY * Math.LN10);
  if (!Number.isFinite(magnitude)) {
    const log10Mag = Math.log10(linthresh) + absY;
    if (log10Mag <= MAX_LOG10 + 1e-12) {
      magnitude = Math.min(Number.MAX_VALUE, Math.pow(10, Math.min(log10Mag, MAX_LOG10)));
    } else {
      magnitude = Infinity;
    }
  }
  return y < 0 ? -magnitude : magnitude;
};

/**
 * A power of ten below nearly all nonzero magnitudes of every group, e.g. each
 * curve, so the smallest curve is resolved too. Vanishing tails cannot stretch
 * the scale beyond ten decades below the largest value.
 */
export const autoLinthresh = (groups) => {
  let largest = 0;
  let smallest = Infinity;
  for (const group of groups) {
    const magnitudes = [];
    for (const value of group) {
      const magnitude = Math.abs(numeric(value));
      if (Number.isFinite(magnitude) && magnitude > 0) magnitudes.push(magnitude);
    }
    if (!magnitudes.length) continue;
    magnitudes.sort((left, right) => left - right);
    largest = Math.max(largest, magnitudes.at(-1));
    smallest = Math.min(smallest, magnitudes[Math.floor((magnitudes.length - 1) * AUTO_QUANTILE)]);
  }
  if (largest === 0) return 1;
  const exponent = Math.max(
    Math.floor(Math.log10(smallest)),
    Math.ceil(Math.log10(largest)) - MAX_AUTO_DECADES,
    -307, // The smallest normal power of ten.
  );
  return Number(`1e${exponent}`);
};

/**
 * Tick positions in scaled units inside `[low, high]`: zero and signed powers of
 * ten, thinned to about `maxTicks`. Windows without two of them get even steps.
 */
export const symlogTicks = (low, high, linthresh, maxTicks = 9) => {
  if (!Number.isFinite(low) || !Number.isFinite(high) || high <= low || !isLinthresh(linthresh)) return [];
  const inside = (tick) => tick >= low && tick <= high;
  const first = Math.ceil(Math.log10(linthresh) - 1e-9);
  const farthest = Math.max(Math.abs(low), Math.abs(high)) + Math.log10(linthresh);
  const last = Math.min(308, Math.floor(farthest + 1e-9));
  const spacing = (high - low) / maxTicks;
  const stride = Math.max(1, Math.ceil(spacing));
  const at = (exponent) => symlog(Number(`1e${exponent}`), linthresh);
  let start = first;
  // The first decades crowd zero in a wide window.
  while (start <= last && at(start) < 0.9 * spacing) start += 1;
  const ticks = inside(0) ? [0] : [];
  for (let exponent = start; exponent <= last; exponent += stride) {
    const tick = at(exponent);
    if (inside(-tick)) ticks.unshift(-tick);
    if (inside(tick)) ticks.push(tick);
  }
  if (ticks.length >= 2) return ticks;
  return Array.from({ length: 6 }, (_, i) => low + ((high - low) * i) / 5);
};
