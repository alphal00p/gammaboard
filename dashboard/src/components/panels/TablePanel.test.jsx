import { fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, test, vi } from "vitest";
import TablePanel from "./TablePanel";

test("pulls disclose full precision and panel notes use the shared information view", () => {
  const navigate = vi.fn();
  render(<TablePanel title="Campaign Sub-runs" onSelectRun={navigate} state={{ panel_id: "campaign_children",
    columns: ["name", "run", "real pull (σ)"], rows: [["child", 4, 2.34567]],
    payload: { column_formats: { "real pull (σ)": "comparison_decimal" },
      row_action: { kind: "select_run", column: "run" },
      description: "Campaign comparison.", help: { text: " Campaign comparison. " } },
  }} />);
  const pull = screen.getByRole("button", { name: "real pull (σ) details" });
  expect(pull).toHaveTextContent("2.35");
  fireEvent.click(pull);
  expect(screen.getByText(/before the campaign coefficient/)).toBeVisible();
  expect(screen.getByText(/2.3456700000000001e\+0/)).toBeVisible();
  expect(navigate).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Campaign Sub-runs information" }));
  expect(screen.getAllByText("Campaign comparison.")).toHaveLength(1);
});

test("sorting follows the field when signed-only pull columns disappear", () => {
  const state = { panel_id: "campaign_children", columns: ["name", "real", "real pull (σ)", "samples"],
    rows: [["a", 1, 5, 100], ["b", 2, 1, 200]], payload: { sortable: true,
      absolute_components: { columns: ["name", "abs real", "samples"], rows: [["a", 3, 100], ["b", 2, 200]] },
    } };
  render(<TablePanel title="Campaign Sub-runs" state={state} />);
  fireEvent.click(screen.getByRole("button", { name: "samples", exact: true }));
  fireEvent.click(screen.getByRole("switch", { name: "Absolute components" }));
  expect(screen.getByRole("columnheader", { name: "samples", exact: true })).toHaveAttribute("aria-sort", "descending");
  expect(within(screen.getAllByRole("row")[1]).getByText("b")).toBeVisible();
});

const columns = ["Component", "Sign", "Integrand", "Max Weighted Value", "Impact", "Point"];
const point = {
  kind: "sample_point",
  discrete: [2, 3],
  continuous: [0.9981234567890123, 1.2345678901234567e-8, -12.345678901234567],
  sampling_weight: 7.123456789012345,
  parameterization_jacobian: 0.00012345,
  total_weight: 7.123456789012345,
  stratum: { requested: [1, 3], actual: [0] },
};
const state = {
  panel_id: "max_weight_points", columns,
  rows: [["real", "+", 1234.5, 10500, 0.00001, point]],
  payload: { column_formats: Object.fromEntries(columns.slice(2, 5).map((column) => [column, "scientific"])) },
};

describe("Max Weight Points", () => {
  test("uses scientific columns and three significant digits with a full-precision disclosure", () => {
    const { rerender } = render(<TablePanel title="Max Weight Points" state={state} />);
    const cells = within(screen.getAllByRole("row")[1]).getAllByRole("cell");
    expect(cells.slice(2, 5).map((cell) => cell.textContent.replaceAll("▸", ""))).toEqual([
      "1.234500e+3", "1.050000e+4", "1.000000e-5",
    ]);
    fireEvent.click(within(cells[3]).getByRole("button", { name: "Max Weighted Value details" }));
    expect(cells[3]).toHaveTextContent(`Jacobian = ${point.parameterization_jacobian.toExponential(16)}`);
    expect(cells[3]).toHaveTextContent(`Sampling weight = ${point.sampling_weight.toExponential(16)}`);
    expect(cells[5]).toHaveTextContent("integrand d=[2, 3], c=[0.998, 1.23e-8, -12.3], total weight=7.123457e+0");
    const toggle = within(cells[5]).getByRole("button", { name: "Sample point details" });
    const details = document.getElementById(toggle.getAttribute("aria-controls"));
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    point.continuous.forEach((value) => expect(details).toHaveTextContent(value.toExponential(16)));
    expect(details).toHaveTextContent(`total weight=${point.total_weight.toExponential(16)}`);
    // Polling updates should retain the disclosure state.
    rerender(<TablePanel title="Max Weight Points" state={{ ...state, rows: state.rows.map((row) => [...row]) }} />);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
  });

  test("preserves unavailable metadata and distinguishes it from zero", () => {
    render(<TablePanel title="Max Weight Points" state={{ ...state, rows: [
      ["real", "+", "n/a", 0, 0, { ...point, continuous: [0, 1], parameterization_jacobian: null, sampling_weight: null, total_weight: null }],
    ] }} />);
    const cells = within(screen.getAllByRole("row")[1]).getAllByRole("cell");
    expect(cells.slice(2, 5).map((cell) => cell.textContent.replaceAll("▸", ""))).toEqual(["n/a", "0e+0", "0e+0"]);
    fireEvent.click(within(cells[3]).getByRole("button", { name: "Max Weighted Value details" }));
    expect(cells[3]).toHaveTextContent("Jacobian = n/a");
    expect(cells[3]).toHaveTextContent("Sampling weight = n/a");
    expect(cells[5]).toHaveTextContent("c=[0.00, 1.00], total weight=n/a");
  });
});

describe("Campaign Sub-runs", () => {
  const columns = ["name", "status", "run", "real", "real err", "real err (%)", "coeff"];
  const rows = [
    ["graph-a", "running", 11, -2, 0.25, 12.5, 1],
    ["graph-b", "waiting", 12, 100, 1, 1, 2],
    ["graph-c", "pending", 13, null, null, null, 1],
    ["graph-d", "waiting", 14, 3, 0.6, 20, 1],
  ];
  const state = {
    panel_id: "campaign_children", columns, rows,
    visible_column_indices: [0, 1, 3, 4, 5, 6],
    payload: {
      sortable: true, row_numbers: true,
      row_action: { kind: "select_run", column: "run" },
      column_formats: { real: "scientific", "real err": "scientific", "abs real": "scientific", "abs real err": "scientific", "real err (%)": "comparison_decimal" },
      column_precision: { real: 3, "real err": 2, "abs real": 3, "abs real err": 2 },
      absolute_components: {
        columns: ["name", "status", "run", "abs real", "abs real err", "real err (%)", "coeff"],
        rows: rows.map((row, index) => index === 0 ? [...row.slice(0, 3), 200, 0.1, 0.05, row[6]] : row),
      },
    },
  };
  const body = () => screen.getAllByRole("row").slice(1).map((row) => within(row).getAllByRole("cell").map((cell) => cell.textContent.replaceAll("▸", "")));

  test("sorts raw numbers descending then ascending, renumbers rows, and selects the right run", () => {
    const onSelectRun = vi.fn();
    const { rerender } = render(<TablePanel title="Campaign Sub-runs" state={state} onSelectRun={onSelectRun} />);
    fireEvent.click(screen.getByRole("button", { name: "real", exact: true }));
    expect(body().map((row) => row[1])).toEqual(["graph-b", "graph-d", "graph-a", "graph-c"]);
    expect(body().map((row) => row[0])).toEqual(["1", "2", "3", "4"]);
    expect(screen.getByRole("columnheader", { name: "real", exact: true })).toHaveAttribute("aria-sort", "descending");
    fireEvent.click(screen.getByText("graph-b"));
    expect(onSelectRun).toHaveBeenCalledWith(12);
    fireEvent.click(screen.getByRole("button", { name: "real", exact: true }));
    expect(body().map((row) => row[1])).toEqual(["graph-a", "graph-d", "graph-b", "graph-c"]);
    expect(body()[0].slice(3)).toEqual(["-2.000e+0", "2.50e-1", "12.5", "1"]);
    rerender(<TablePanel title="Campaign Sub-runs" state={{ ...state, rows: rows.map((row) => [...row]) }} onSelectRun={onSelectRun} />);
    expect(body().map((row) => row[1])).toEqual(["graph-a", "graph-d", "graph-b", "graph-c"]);
    // A new column starts descending, including textual columns.
    fireEvent.click(screen.getByRole("button", { name: "name" }));
    expect(body().map((row) => row[1])).toEqual(["graph-d", "graph-c", "graph-b", "graph-a"]);
  });

  test("switches values, errors, and relative errors together and reapplies the selected sort", () => {
    const { rerender } = render(<TablePanel title="Campaign Sub-runs" state={state} />);
    fireEvent.click(screen.getByRole("button", { name: "real", exact: true }));
    fireEvent.click(screen.getByRole("switch", { name: "Absolute components" }));
    expect(body().map((row) => row[1])).toEqual(["graph-a", "graph-b", "graph-d", "graph-c"]);
    expect(body()[0].slice(3)).toEqual(["2.000e+2", "1.00e-1", "0.050", "1"]);
    expect(screen.getByRole("columnheader", { name: "abs real", exact: true })).toHaveAttribute("aria-sort", "descending");
    rerender(<TablePanel title="Campaign Sub-runs" state={{ ...state }} />);
    expect(screen.getByRole("switch", { name: "Absolute components" })).toBeChecked();
    fireEvent.click(screen.getByRole("switch", { name: "Absolute components" }));
    expect(body()[0][1]).toBe("graph-b");
  });

  test("sorts infinite relative errors ahead of finite errors and keeps missing values last", () => {
    render(<TablePanel title="Campaign Sub-runs" state={{ ...state, rows: rows.map((row, i) => i === 0 ? [...row.slice(0, 5), "∞", row[6]] : row) }} />);
    fireEvent.click(screen.getByRole("button", { name: "real err (%)" }));
    expect(body().map((row) => row[1])).toEqual(["graph-a", "graph-d", "graph-b", "graph-c"]);
    fireEvent.click(screen.getByRole("button", { name: "real err (%)" }));
    expect(body().map((row) => row[1])).toEqual(["graph-b", "graph-d", "graph-a", "graph-c"]);
  });
});

test("stratum estimates use estimate formatting and preserve unavailable errors", () => {
  render(<TablePanel title="Stratum results" state={{ panel_id: "stratum_results", columns: ["Stratum", "Value estimate"], rows: [
    [[0], { kind: "estimate", value: 1.25, error: 0.05, estimator: "stratified", sample_count: 64 }],
    [[1], { kind: "estimate", value: 0, error: null, estimator: "stratified", sample_count: 64 }],
  ] }} />);
  const cells = screen.getAllByRole("row").slice(1).map((row) => within(row).getAllByRole("cell")[1]);
  expect(cells[0]).toHaveTextContent("1.25");
  fireEvent.click(within(cells[0]).getByRole("button", { name: "Estimate details" }));
  expect(cells[0]).toHaveTextContent("stratified");
  expect(cells[0].textContent).not.toContain('"kind"');
  expect(cells[1]).toHaveTextContent("unavailable");
});

test("campaign collapsed precision preserves full disclosures and raw values", () => {
  const values = [123456789, 0.000123456789, 12.3456789, 0.0023456789, 1.75123456789];
  const columns = ["real", "real err", "real err (%)", "var ctrb (%)", "core-hours"];
  render(<TablePanel title="Campaign Sub-runs" state={{ panel_id:"campaign_children", columns, rows:[values], payload:{
    column_formats:{real:"scientific","real err":"scientific","real err (%)":"comparison_decimal","var ctrb (%)":"comparison_decimal"},
    column_precision:{real:3,"real err":2},
  } }} />);
  const cells = within(screen.getAllByRole("row")[1]).getAllByRole("cell");
  expect(cells.map((cell)=>cell.textContent.replaceAll("▸",""))).toEqual(["1.235e+8","1.23e-4","12.3","0.002","1.7512"]);
  for (let i=0;i<values.length;i++) {
    fireEvent.click(within(cells[i]).getByRole("button",{name:`${columns[i]} details`}));
    expect(cells[i]).toHaveTextContent(values[i].toExponential(16));
  }
  expect(cells[4]).toHaveTextContent("publish_result = true");
  expect(values).toEqual([123456789,0.000123456789,12.3456789,0.0023456789,1.75123456789]);
});

test("database traffic keeps the payload category beside the title and recomputes rows", () => {
  const stats = (inputs, telemetry) => ({ categories: [[inputs, 0, 1, 0], [0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0], [telemetry, 0, 1, 0]], samples: 10 });
  const role = { role: "evaluator", total: stats(1024, 2048), selected: stats(1024, 2048), seconds: 1 };
  render(<TablePanel title="Database payload traffic" state={{ panel_id: "database_payload_traffic",
    columns: ["Role", "Worker", "Sent", "Received", "Sent rate", "Received rate", "Sent / sample", "Received / sample", "Operations", "Operations / s"],
    rows: [], payload: { traffic: { roles: [role], workers: [] } } }} />);
  const title = screen.getByText("Database payload traffic");
  const category = screen.getByRole("combobox", { name: "Payload category" });
  expect(title.parentElement).toContainElement(category);
  expect(screen.queryByRole("button", { name: "All workers" })).toBeNull();
  expect(screen.getByText("3 KiB")).toBeVisible();
  fireEvent.mouseDown(category);
  fireEvent.click(screen.getByRole("option", { name: "Telemetry / monitoring" }));
  expect(screen.getByText("2 KiB")).toBeVisible();
});
