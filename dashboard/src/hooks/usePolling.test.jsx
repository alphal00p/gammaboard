import { act, renderHook } from "@testing-library/react";
import { afterEach, expect, test, vi } from "vitest";
import { usePolling } from "./usePolling";

afterEach(() => vi.useRealTimers());

test("activation is immediate and the server interval starts after completion", async () => {
  vi.useFakeTimers();
  let finish;
  const poll = vi.fn(() => new Promise((resolve) => { finish = resolve; }));
  const { rerender } = renderHook(({ paused }) => usePolling({ poll, intervalMs: 10000, paused }), { initialProps: { paused: false } });
  expect(poll).toHaveBeenCalledTimes(1);
  await act(async () => vi.advanceTimersByTimeAsync(10000));
  expect(poll).toHaveBeenCalledTimes(1);
  await act(async () => finish(2000));
  await act(async () => vi.advanceTimersByTimeAsync(1999));
  expect(poll).toHaveBeenCalledTimes(1);
  await act(async () => vi.advanceTimersByTimeAsync(1));
  expect(poll).toHaveBeenCalledTimes(2);
  rerender({ paused: true });
  await act(async () => finish(2000));
  await act(async () => vi.advanceTimersByTimeAsync(20000));
  expect(poll).toHaveBeenCalledTimes(2);
  rerender({ paused: false });
  expect(poll).toHaveBeenCalledTimes(3);
});

test("debounces range changes but never delays returning to a tab", async () => {
  vi.useFakeTimers();
  const poll = vi.fn().mockResolvedValue(null);
  const { rerender } = renderHook(({ changeKey, paused }) => usePolling({ poll, intervalMs: 2000, debounceMs: 150, changeKey, paused }),
    { initialProps: { changeKey: "30s", paused: false } });
  await act(async () => {});
  expect(poll).toHaveBeenCalledTimes(1);
  rerender({ changeKey: "range-a", paused: false });
  await act(async () => vi.advanceTimersByTimeAsync(100));
  rerender({ changeKey: "range-b", paused: false });
  await act(async () => vi.advanceTimersByTimeAsync(149));
  expect(poll).toHaveBeenCalledTimes(1);
  await act(async () => vi.advanceTimersByTimeAsync(1));
  expect(poll).toHaveBeenCalledTimes(2);
  rerender({ changeKey: "range-b", paused: true });
  rerender({ changeKey: "range-b", paused: false });
  expect(poll).toHaveBeenCalledTimes(3);
});

test("failed polling backs off and successful polling restores the two-second cadence", async () => {
  vi.useFakeTimers();
  const poll = vi.fn().mockResolvedValueOnce({ retry: true }).mockResolvedValueOnce({ retry: true }).mockResolvedValue(2000);
  renderHook(() => usePolling({ poll, intervalMs: 2000 }));
  await act(async () => vi.advanceTimersByTimeAsync(4999));
  expect(poll).toHaveBeenCalledTimes(1);
  await act(async () => vi.advanceTimersByTimeAsync(1));
  expect(poll).toHaveBeenCalledTimes(2);
  await act(async () => vi.advanceTimersByTimeAsync(9999));
  expect(poll).toHaveBeenCalledTimes(2);
  await act(async () => vi.advanceTimersByTimeAsync(1));
  expect(poll).toHaveBeenCalledTimes(3);
  await act(async () => vi.advanceTimersByTimeAsync(2000));
  expect(poll).toHaveBeenCalledTimes(4);
});
