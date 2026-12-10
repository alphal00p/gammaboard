export const trafficCategories = ["Inputs", "Results / feedback", "Definitions / configuration", "Publications / checkpoints", "Telemetry / monitoring"];
export const workerKey = w => `${w.role}:${w.worker}`;
export const workerLabel = w => `${w.worker} · ${w.role === "evaluator" ? "Evaluator" : "Sampler / aggregator"}`;
const totals = (stats, category) => (category === "all" ? stats.categories : [stats.categories[Number(category)]])
  .reduce((a, b) => a.map((v, i) => v + b[i]), [0, 0, 0, 0]);
const bytes = n => { const units = ["B", "KiB", "MiB", "GiB", "TiB"]; let i = 0; while (n >= 1024 && i < units.length - 1) { n /= 1024; i += 1; } return `${Number(n.toPrecision(3))} ${units[i]}`; };
// Totals, rates (sent, received, operations per second) and samples/s of one
// row; rates need a duration.
const measure = (item, category) => {
  const seconds = item.seconds;
  const selected = totals(item.selected, category);
  return { total: totals(item.total, category), rates: seconds > 0 ? [selected[0], selected[1], selected[2] + selected[3]].map(v => v / seconds) : null,
    samples: seconds > 0 ? item.selected.samples / seconds : 0 };
};
// Worker rows are recent-weighted with their own durations: a group of chosen
// workers adds their totals and their rates, never their weighted sums.
const combine = measures => {
  const rated = measures.filter(m => m.rates);
  return { total: measures.reduce((a, m) => a.map((v, i) => v + m.total[i]), [0, 0, 0, 0]),
    rates: rated.length ? rated.reduce((a, m) => a.map((v, i) => v + m.rates[i]), [0, 0, 0]) : null,
    samples: rated.reduce((a, m) => a + m.samples, 0) };
};
const row = (role, worker, m) => [role === "evaluator" ? "Evaluators" : "Sampler / aggregator", worker,
  bytes(m.total[0]), bytes(m.total[1]), m.rates ? `${bytes(m.rates[0])}/s` : null, m.rates ? `${bytes(m.rates[1])}/s` : null,
  m.rates && m.samples > 0 ? m.rates[0] / m.samples : null, m.rates && m.samples > 0 ? m.rates[1] / m.samples : null,
  m.total[2] + m.total[3], m.rates ? m.rates[2] : null];
// Keep endpoints separate: placement cannot be inferred from worker names.
// All workers: the server's role rows over the selected interval. Chosen
// workers: one combined row per role from their recent-weighted rows.
export function databaseTrafficRows(data, selected = null, category = "all") {
  const workers = (data?.workers || []).filter(w => selected === null || selected.includes(workerKey(w)));
  const roles = selected === null
    ? (data?.roles || []).map(r => row(r.role, "All", measure(r, category)))
    : ["evaluator", "sampler_aggregator"].map(role => workers.filter(w => w.role === role))
      .filter(group => group.length).map(group => row(group[0].role, "Selected workers", combine(group.map(w => measure(w, category)))));
  return [...roles, ...workers.map(w => row(w.role, w.worker, measure(w, category)))];
}
