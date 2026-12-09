export const trafficCategories = ["Inputs", "Results / feedback", "Definitions / configuration", "Publications / checkpoints"];
export const workerKey = w => `${w.role}:${w.worker}`;
export const workerLabel = w => `${w.worker} · ${w.role === "evaluator" ? "Evaluator" : "Sampler / aggregator"}`;
const empty = () => ({ categories: Array.from({ length: 4 }, () => [0, 0, 0, 0]), samples: 0 });
const add = (a, b) => { a.samples += b.samples; a.categories.forEach((c, i) => c.forEach((_, j) => { c[j] += b.categories[i][j]; })); };
const totals = (stats, category) => (category === "all" ? stats.categories : [stats.categories[Number(category)]])
  .reduce((a, b) => a.map((v, i) => v + b[i]), [0, 0, 0, 0]);
const bytes = n => { const units = ["B", "KiB", "MiB", "GiB", "TiB"]; let i = 0; while (n >= 1024 && i < units.length - 1) { n /= 1024; i += 1; } return `${Number(n.toPrecision(3))} ${units[i]}`; };
// Keep endpoints separate: placement cannot be inferred from worker names.
export function databaseTrafficRows(data, selected = null, category = "all") {
  const available = data?.workers || [];
  let roles = data?.roles || [];
  const workers = available.filter(w => selected === null || selected.includes(workerKey(w)));
  if (available.length) {
    const groups = new Map();
    for (const w of workers) {
      if (!groups.has(w.role)) groups.set(w.role, { role: w.role, total: empty(), selected: empty(), seconds: w.seconds });
      const group = groups.get(w.role); add(group.total, w.total); add(group.selected, w.selected);
    }
    roles = [...groups.values()];
  }
  return [...roles, ...workers].map(item => {
    const a = totals(item.total, category), b = totals(item.selected, category), seconds = item.seconds, samples = item.selected.samples;
    return [item.role === "evaluator" ? "Evaluators" : "Sampler / aggregator", item.worker ?? (selected === null ? "All" : "Selected workers"),
      bytes(a[0]), bytes(a[1]), seconds > 0 ? `${bytes(b[0] / seconds)}/s` : null, seconds > 0 ? `${bytes(b[1] / seconds)}/s` : null,
      samples > 0 ? b[0] / samples : null, samples > 0 ? b[1] / samples : null, a[2] + a[3], seconds > 0 ? (b[2] + b[3]) / seconds : null];
  });
}
