import { render, screen, waitFor } from "@testing-library/react";
import { forwardRef, useImperativeHandle } from "react";
import { describe, expect, test, vi } from "vitest";
import HistogramPanel from "./HistogramPanel";

vi.mock("echarts-for-react", () => ({
  default: forwardRef(function MockECharts(props, ref) {
    useImperativeHandle(ref, () => ({
      getEchartsInstance: () => ({ isDisposed: () => false, clear: () => {}, resize: () => {} }),
    }), []);
    return (
      <div data-testid="echarts-mock">
        {(props.option?.series ?? []).map((series) => series.name).join("|")}
      </div>
    );
  }),
}));

vi.mock("../../lib/echarts", () => ({}));

const baseContinuousBins = [
  { start: 0, stop: 0.5, x: 0.25, value: 1.0, error: 0.1 },
  { start: 0.5, stop: 1.0, x: 0.75, value: 2.0, error: 0.2 },
];

const baseDiscreteBins = [
  {
    bin_id: "[0]",
    label: "d0=0",
    start: 0,
    stop: 1,
    value: 0.25,
    error: 0.02,
    pdf: 0.3,
    pdf_scaled_value: 0.3,
    value_pdf_mismatch: -0.05,
  },
  {
    bin_id: "[1]",
    label: "d0=1",
    start: 1,
    stop: 2,
    value: 0.75,
    error: 0.03,
    pdf: 0.7,
    pdf_scaled_value: 0.7,
    value_pdf_mismatch: 0.05,
  },
];

const renderHistogram = async (state, props = {}) => {
  render(<HistogramPanel title="Histogram smoke test" state={state} {...props} />);
  expect(screen.getByText(/Histogram smoke test/)).toBeInTheDocument();
  await waitFor(() => {
    expect(screen.getAllByTestId("echarts-mock").length).toBeGreaterThan(0);
  });
};

describe("HistogramPanel smoke tests", () => {
  test("renders continuous shared-edge overlays and uploaded comparisons as series", async () => {
    const scaled = (factor) => baseContinuousBins.map((bin) => ({ ...bin, value: bin.value * factor }));
    await renderHistogram({
      panel_id: "continuous_histogram",
      name: "cross_section",
      bins: baseContinuousBins,
      overlay_alignment: "shared_edges",
      overlay_histograms: [{ name: "comparison", bins: scaled(1.1) }],
    }, {
      uploadedBundles: [{ id: "reference", label: "Reference run", histograms: { cross_section: { bins: scaled(2) } } }],
    });
    const series = screen.getAllByTestId("echarts-mock").map((chart) => chart.textContent).join("|");
    expect(series).toContain("comparison");
    expect(series).toContain("Reference run: cross_section");
  });

  // Discrete projection payload as built by the server's sample panels.
  test("renders discrete pdf-comparison histogram", async () => {
    await renderHistogram({
      panel_id: "discrete_pdf_histogram",
      name: "discrete",
      discrete_ordering: true,
      bins: baseDiscreteBins,
      controls: {
        scale: true,
        x_scale: false,
        pdf_cdf: false,
        sort: true,
        relative_error: true,
        ratio: false,
        export: false,
        reset_view: false,
      },
      metric_descriptors: {
        value: { label: "Value", short_label: "value" },
        error: { label: "Absolute Error", short_label: "abs error" },
        pdf: { label: "PDF", short_label: "pdf" },
        pdf_scaled_value: { label: "PDF x <|I|>", short_label: "pdf x <|I|>" },
        value_pdf_mismatch: { label: "Value - PDF x <|I|>", short_label: "delta" },
      },
      views: [
        {
          id: "pdf_compare",
          label: "Compare PDF",
          kind: "bar_with_marker",
          default: true,
          value_metric: "value",
          error_metric: "error",
          marker_metric: "pdf_scaled_value",
          delta_metric: "value_pdf_mismatch",
          tooltip_metrics: ["value", "error", "pdf_scaled_value", "value_pdf_mismatch", "pdf"],
        },
      ],
    });
    expect(screen.getAllByTestId("echarts-mock").map((chart) => chart.textContent).join("|")).toContain("pdf x <|I|>");
  });
});
