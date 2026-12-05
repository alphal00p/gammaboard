import { act, renderHook, waitFor } from "@testing-library/react";
import { expect, test, vi } from "vitest";
import { usePolledResource } from "./usePolledResource";

test("loading is distinct from an empty response and old requests cannot replace a new resource", async () => {
  let resolveOld;
  let resolveNew;
  const oldSource = vi.fn(() => new Promise((resolve) => { resolveOld = resolve; }));
  const newSource = vi.fn(() => new Promise((resolve) => { resolveNew = resolve; }));
  const { result, rerender } = renderHook(({ fetchResource, enabled = true }) =>
    usePolledResource({ initialData: [], fetchResource, pollMs: 60000, enabled }),
  { initialProps: { fetchResource: oldSource } });
  expect(result.current.isLoading).toBe(true);
  expect(result.current.isFetching).toBe(true);
  rerender({ fetchResource: newSource });
  await act(async () => resolveOld(["stale"]));
  expect(result.current.data).toEqual([]);
  expect(result.current.isFetching).toBe(true);
  await act(async () => resolveNew([]));
  await waitFor(() => expect(result.current.isLoading).toBe(false));
  expect(result.current.isFetching).toBe(false);
  expect(result.current.data).toEqual([]);
  rerender({ fetchResource: newSource, enabled: false });
  expect(result.current.isLoading).toBe(false);
});

test("failures end initial loading and expose the error", async () => {
  const fetchResource = vi.fn().mockRejectedValue(new Error("offline"));
  const { result } = renderHook(() => usePolledResource({ initialData: [], fetchResource, pollMs: 60000 }));
  await waitFor(() => expect(result.current.error?.message).toBe("offline"));
  expect(result.current.isLoading).toBe(false);
  expect(result.current.isFetching).toBe(false);
});

test("pausing a catalog retains its data while a resumed request refreshes it", async () => {
  let finish;
  const fetchResource = vi.fn().mockResolvedValueOnce(["saved"])
    .mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
  const { result, rerender } = renderHook(({ paused }) => usePolledResource({ initialData: [], fetchResource, paused, pollMs: 60000 }),
    { initialProps: { paused: false } });
  await waitFor(() => expect(result.current.data).toEqual(["saved"]));
  rerender({ paused: true });
  expect(result.current.data).toEqual(["saved"]);
  rerender({ paused: false });
  expect(result.current.data).toEqual(["saved"]);
  expect(result.current.isLoading).toBe(false);
  await act(async () => finish(["updated"]));
  expect(result.current.data).toEqual(["updated"]);
});

test("cache invalidation refreshes mounted data and discard fences a late response", async () => {
  const { clearResourceCache, invalidateResourceCache, readResourceCache } = await import("../services/resourceCache");
  const requests = [];
  const fetchResource = vi.fn(() => new Promise((resolve) => requests.push(resolve)));
  const { result } = renderHook(() => usePolledResource({ initialData: [], fetchResource, cacheKey: "invalidate", pollMs: 60000 }));
  await act(async () => requests[0](["first"]));
  act(() => invalidateResourceCache());
  expect(result.current.data).toEqual(["first"]);
  await waitFor(() => expect(requests).toHaveLength(2));
  act(() => clearResourceCache());
  expect(result.current.data).toEqual([]);
  await waitFor(() => expect(requests).toHaveLength(3));
  await act(async () => requests[1](["discarded"]));
  expect(result.current.data).toEqual([]);
  expect(readResourceCache("invalidate")).toBeNull();
  await act(async () => requests[2](["fresh"]));
  expect(result.current.data).toEqual(["fresh"]);
});

test("an imperative refresh joins the request started by a mutation invalidation", async () => {
  const { invalidateResourceCache } = await import("../services/resourceCache");
  const requests = [];
  const fetchResource = vi.fn(() => new Promise((resolve) => requests.push(resolve)));
  const { result } = renderHook(() => usePolledResource({ initialData: [], fetchResource, pollMs: 60000 }));
  await act(async () => requests[0](["before"]));
  const refresh = result.current.refresh;
  let joined;
  act(() => { invalidateResourceCache(); joined = refresh(); });
  await waitFor(() => expect(fetchResource).toHaveBeenCalledTimes(2));
  await act(async () => { await new Promise((resolve) => setTimeout(resolve, 10)); });
  expect(fetchResource).toHaveBeenCalledTimes(2);
  await act(async () => { requests[1](["after"]); await joined; });
  expect(result.current.data).toEqual(["after"]);
});
