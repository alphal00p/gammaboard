import { afterEach, expect, test, vi } from "vitest";
import { clearResourceCache, readResourceCache, writeResourceCache, requestResource, resourceBytes } from "./resourceCache";
afterEach(() => { clearResourceCache(); vi.useRealTimers(); });
test("session cache evicts least-used entries and expires old snapshots", () => {
  vi.useFakeTimers();
  for (let i=0;i<64;i++) writeResourceCache(String(i), { result:i });
  expect(readResourceCache("0")).toEqual({ result:0 });
  writeResourceCache("new", { result:64 });
  expect(readResourceCache("1")).toBeNull();
  expect(readResourceCache("0")).toEqual({ result:0 });
  vi.advanceTimersByTime(30*60*1000+1);
  expect(readResourceCache("0")).toBeNull();
});


test("concurrent readers share a request and cancel independently", async () => {
  let resolve;
  let sharedSignal;
  const load = vi.fn((signal) => { sharedSignal = signal; return new Promise((done) => { resolve = done; }); });
  const a = new AbortController();
  const b = new AbortController();
  const first = requestResource("shared", load, a.signal);
  const second = requestResource("shared", load, b.signal);
  const rejected = expect(first).rejects.toMatchObject({ name: "AbortError" });
  await Promise.resolve();
  a.abort();
  await rejected;
  expect(load).toHaveBeenCalledTimes(1);
  expect(sharedSignal.aborted).toBe(false);
  resolve({ value: 7 });
  await expect(second).resolves.toEqual({ value: 7 });
});

test("the last reader leaving aborts the transport and a new reader starts fresh", async () => {
  const controller = new AbortController();
  let sharedSignal;
  const load = vi.fn((signal) => { sharedSignal = signal; return new Promise((_resolve, reject) => signal.addEventListener("abort", () => reject(new DOMException("Aborted", "AbortError")))); });
  const first = requestResource("one", load, controller.signal);
  const rejected = expect(first).rejects.toMatchObject({ name: "AbortError" });
  await Promise.resolve();
  controller.abort();
  await rejected;
  expect(sharedSignal.aborted).toBe(true);
  await expect(requestResource("one", async () => 42)).resolves.toBe(42);
});

test("invalidation rejects shared reads even when the transport ignores abort", async () => {
  let resolve;
  const first = requestResource("late", () => new Promise((done) => { resolve = done; }));
  const rejected = expect(first).rejects.toMatchObject({ name: "AbortError" });
  await Promise.resolve();
  clearResourceCache();
  await rejected;
  resolve("old session");
  await expect(requestResource("late", async () => "new session")).resolves.toBe("new session");
});


test("cache accounting handles shared data and stops before oversized graphs are traversed", () => {
  const shared = { values: [1, 2, 3] };
  expect(resourceBytes({ a: shared, b: shared })).toBeLessThan(resourceBytes({ a: shared, b: { values: [1, 2, 3] } }));
  const cyclic = {}; cyclic.self = cyclic;
  expect(Number.isFinite(resourceBytes(cyclic))).toBe(true);
  const stringify = vi.spyOn(JSON, "stringify");
  writeResourceCache("plot", shared);
  expect(stringify).not.toHaveBeenCalled();
  stringify.mockRestore();
  expect(resourceBytes("x".repeat(100), 10)).toBeGreaterThan(10);
});
