import { expect, test } from "vitest";
import { databaseTrafficRows, workerKey } from "./databaseTraffic";
const stats = (sent, received, samples = 10) => ({ categories: [[sent, received, 1, 2], [20, 10, 1, 1], [0, 0, 0, 0], [0, 0, 0, 0], [5, 3, 1, 1]], samples });
const a = { worker: "local-looking-name", role: "evaluator", total: stats(100, 200), selected: stats(50, 100), seconds: 10, window: "recent" };
const b = { worker: "remote-looking-name", role: "sampler_aggregator", total: stats(200, 100), selected: stats(100, 50), seconds: 10, window: "recent" };
const roles = [{ role: "evaluator", total: stats(1000, 2000), selected: stats(600, 300, 30), seconds: 60 },
  { role: "sampler_aggregator", total: stats(200, 100), selected: stats(60, 30), seconds: 60 }];
test("all workers keep the selected-interval role rows and names do not imply placement", () => {
  const rows = databaseTrafficRows({ roles, workers: [a, b] }); expect(rows).toHaveLength(4);
  expect(rows[0].slice(0, 6)).toEqual(["Evaluators", "All", "1 KiB", "1.97 KiB", "10.4 B/s", "5.22 B/s"]);
  expect(rows[1][0]).toBe("Sampler / aggregator"); expect(rows[2][1]).toBe("local-looking-name");
});
test("explicit worker and category selection recomputes rates", () => {
  const rows = databaseTrafficRows({ roles, workers: [a, b] }, [workerKey(a)], "0"); expect(rows).toHaveLength(2);
  expect(rows[0].slice(1)).toEqual(["Selected workers", "100 B", "200 B", "5 B/s", "10 B/s", 5, 10, 3, 0.3]);
  expect(databaseTrafficRows({ roles, workers: [a, b] }, [])).toEqual([]);
});
test("chosen workers add their own recent rates", () => {
  const slow = { ...a, worker: "slow", selected: stats(50, 100, 5), seconds: 50 };
  const [group] = databaseTrafficRows({ roles, workers: [a, slow] }, [workerKey(a), workerKey(slow)], "0");
  // 5 B/s + 1 B/s sent, over 1 + 0.1 samples/s.
  expect(group.slice(4, 8)).toEqual(["6 B/s", "12 B/s", 6 / 1.1, 12 / 1.1]);
});
test("campaign totals do not require parent copies of child workers", () => { expect(databaseTrafficRows({ roles, workers: [] })).toHaveLength(2); });
test("missing duration or samples does not invent rates", () => {
  expect(databaseTrafficRows({ workers: [{ ...a, selected: stats(1, 2, 0), seconds: 0 }] })[0].slice(4, 8)).toEqual([null, null, null, null]);
});
