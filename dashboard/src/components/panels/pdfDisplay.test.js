import { expect, test } from "vitest";
import {
  comparisonModels,
  mismatchColor,
  MATCH_COLOR,
  mismatchValue,
  planeOption,
  plotColor,
  colorbarColorAt,
  colorbarTicks,
  colorScalePosition,
  colorScaleValue,
  distributionOption,
  curveOption,
} from "./pdfDisplay";
import { diagnosticExportData, diagnosticPlotOption } from "./pdfDiagnosticExport";
const state = {
  kind: "pdf_comparison",
  geometry: {
    kind: "plane",
    geometry: {
      u_linspace: { start: 0, stop: 1, count: 2 },
      v_linspace: { start: 0, stop: 1, count: 2 },
    },
  },
  data: {
    integrand_values: [1, 0, 0, -1],
    pdf_values: [0, 1, 0, 2],
    reference: { value: 1, error: 0.1 },
  },
};
const settings = {
  normalization: "reference",
  metric: "log_ratio",
  palette: "Viridis",
  auxiliary: "mismatch",
  log: false,
};
test("asymmetric mismatch limits pin green to zero and retain infinite/undefined cases", () => {
  expect(mismatchColor(0, { min: -1, max: 10 })).toBe(MATCH_COLOR);
  expect(mismatchColor(-1, { min: -1, max: 10 })).toBe("#c82d3c");
  expect(mismatchColor(10, { min: -1, max: 10 })).toBe("#2466c5");
  const models = comparisonModels(state, "overall", settings);
  expect(mismatchValue(models.c, 0, "log_ratio")).toBe(-Infinity);
  expect(mismatchValue(models.c, 1, "log_ratio")).toBe(Infinity);
  expect(mismatchValue(models.c, 2, "relative")).toBeNull();
  expect(plotColor(models.mismatch, 0)).toBe("#c82d3c");
  expect(plotColor(models.mismatch, 1)).toBe("#2466c5");
  expect(plotColor(models.mismatch, 2)).toBe("#e5e5e5");
  expect(models.target.limits).toEqual(models.sampler.limits);
  expect(planeOption(models.sign).series[0].data[3].itemStyle.color).toBe(
    "#d55e00",
  );
});
test("exports preserve raw data, selected extent, reference uncertainty and exceptional values", () => {
  const full = diagnosticExportData(
    state,
    settings,
    "overall",
    "mismatch",
    null,
  );
  expect(full.reference.error).toBe(0.1);
  expect(full.points.map((p) => p.raw_projection)).toEqual([1, 0, 0, -1]);
  expect(full.points[0].log_ratio).toBe("-Infinity");
  expect(full.points[1].log_ratio).toBe("+Infinity");
  const zoom = { x: { start: 50, end: 100 }, y: { start: 0, end: 100 } };
  const cut = diagnosticExportData(state, settings, "overall", "target", zoom);
  expect(cut.points).toHaveLength(2);
  const hist = diagnosticExportData(
    state,
    settings,
    "overall",
    "densityHistogram",
    zoom,
  );
  expect(hist.points).toHaveLength(4);
  expect(hist.histograms).toHaveLength(2);
});

test("mismatch legends center zero without changing asymmetric limits, including exports", () => {
  for (const metric of ["relative", "log_ratio"]) {
    const chosen = { ...settings, metric, limits: { mismatch: { min: -1, max: 10 } } };
    const model = comparisonModels(state, "overall", chosen).mismatch;
    expect(model.limits).toMatchObject({ min: -1, max: 10 });
    expect(colorbarColorAt(model, 0.5)).toBe(MATCH_COLOR);
    expect(colorbarTicks(model)).toEqual([{ position: 0, value: -1 }, { position: 0.5, value: 0 }, { position: 1, value: 10 }]);
    for (const value of [-1, -0.5, 0, 5, 10])
      expect(colorScaleValue(colorScalePosition(value, model.limits, true), model.limits, true)).toBeCloseTo(value);
    const exported = diagnosticPlotOption(state, chosen, "overall", "mismatch");
    const graphics = exported.graphic[0].children;
    expect(graphics.filter((item) => item.type === "rect")[32].style.fill).toBe(MATCH_COLOR);
    expect(graphics.find((item) => item.type === "text" && item.style.text === "0").style).toMatchObject({ x: 192, align: "center" });
  }
  // A manual range excluding zero stays monotonic and retains its actual bounds.
  expect(colorScaleValue(0.5, { min: 2, max: 10 }, true)).toBe(6);
});

test("density plots and histograms default to logarithmic scales and retain explicit linear choices", () => {
  const defaults = { normalization: "reference" };
  const models = comparisonModels(state, "overall", defaults);
  expect(models.target.log).toBe(true);
  expect(curveOption(models, defaults).yAxis[0].type).toBe("log");
  expect(distributionOption(models, defaults).xAxis.type).toBe("log");
  expect(comparisonModels(state, "overall", { ...defaults, log: false }).target.log).toBe(false);
  expect(distributionOption(models, { histogramLog: false }).xAxis.type).toBe("value");
  expect(models.mismatch.metric).toBe("log_ratio");
  const mismatch = curveOption(models, { ...defaults, auxiliary: "mismatch" }, true);
  expect(mismatch.series[0].name).toBe("log₁₀(PDF / target)");
  expect(mismatch.series[0].data[3][1]).toBeCloseTo(Math.log10(2));
  for (const plot of ["target", "sampler"]) {
    const exported = diagnosticPlotOption(state, defaults, "overall", plot);
    const labels = exported.graphic[0].children.filter((item) => item.type === "text").map((item) => item.style.text);
    expect(labels.every((label) => /^-?[\d.]+e-?\d+$/.test(label))).toBe(true);
  }
});
