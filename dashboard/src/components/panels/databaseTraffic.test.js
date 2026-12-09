import { expect, test } from "vitest";
import { databaseTrafficRows, workerKey } from "./databaseTraffic";
const stats = (sent, received, samples = 10) => ({ categories: [[sent, received, 1, 2], [20, 10, 1, 1], [0, 0, 0, 0], [0, 0, 0, 0]], samples });
const a = { worker: "local-looking-name", role: "evaluator", total: stats(100, 200), selected: stats(50, 100), seconds: 10 };
const b = { worker: "remote-looking-name", role: "sampler_aggregator", total: stats(200, 100), selected: stats(100, 50), seconds: 10 };
test("endpoints stay separate and names do not imply placement", () => {
  const rows = databaseTrafficRows({ workers: [a, b] }); expect(rows).toHaveLength(4);
  expect(rows[0].slice(0, 4)).toEqual(["Evaluators", "All", "120 B", "210 B"]); expect(rows[1][0]).toBe("Sampler / aggregator");
});
test("explicit worker and category selection recomputes rates", () => {
  const rows = databaseTrafficRows({ workers: [a, b] }, [workerKey(a)], "0"); expect(rows).toHaveLength(2);
  expect(rows[0].slice(2)).toEqual(["100 B", "200 B", "5 B/s", "10 B/s", 5, 10, 3, 0.3]); expect(databaseTrafficRows({ workers: [a, b] }, [])).toEqual([]);
});
test("campaign totals do not require parent copies of child workers", () => { expect(databaseTrafficRows({ roles: [a, b], workers: [] })).toHaveLength(2); });
test("missing duration or samples does not invent rates", () => {
  expect(databaseTrafficRows({ workers: [{ ...a, selected: stats(1, 2, 0), seconds: 0 }] })[0].slice(4, 8)).toEqual([null, null, null, null]);
});
