import { beforeEach, expect, test, vi } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";
import { useObservableRebin } from "./useObservableRebin";
import { rebinObservableHistogram } from "../../services/api";

vi.mock("../../services/api", () => ({ rebinObservableHistogram: vi.fn() }));
beforeEach(() => vi.clearAllMocks());

test("reuses exact results for an unchanged resource and factor", async () => {
  const histogram = { sample_count: 2 };
  rebinObservableHistogram.mockResolvedValue({ exact: true, bins: [{ value: 0, error: 0 }] });
  const { result, rerender } = renderHook(({ factor }) => useObservableRebin(histogram, factor), { initialProps: { factor: 2 } });
  await waitFor(() => expect(result.current.exact).toBe(true));
  rerender({ factor: 1 });
  rerender({ factor: 2 });
  expect(result.current.bins[0].error).toBe(0);
  expect(rebinObservableHistogram).toHaveBeenCalledTimes(1);
});

test("ignores a late result after changing the selected histogram", async () => {
  const pending = [];
  rebinObservableHistogram.mockImplementation((histogram, factor, signal) => new Promise((resolve) => pending.push({ resolve, signal })));
  const { result, rerender } = renderHook(({ histogram }) => useObservableRebin(histogram, 2), { initialProps: { histogram: { name: "first" } } });
  rerender({ histogram: { name: "second" } });
  expect(pending[0].signal.aborted).toBe(true);
  await act(async () => pending[0].resolve({ exact: true, bins: [{ value: 99 }] }));
  expect(result.current.loading).toBe(true);
  await act(async () => pending[1].resolve({ exact: false, reason: "cross moments unavailable" }));
  expect(result.current).toMatchObject({ loading: false, exact: false, reason: "cross moments unavailable" });
});

test("comparison-only estimates do not request unavailable raw statistics", () => {
  const { result } = renderHook(() => useObservableRebin(null, 4));
  expect(result.current.loading).toBe(false);
  expect(rebinObservableHistogram).not.toHaveBeenCalled();
});
