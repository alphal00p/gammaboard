import { useCallback, useEffect, useRef } from "react";
import { usePageVisible } from "./usePageVisible";
import { useWorkspaceActive } from "../components/common/WorkspaceTabs";

export const usePolling = ({ enabled = true, intervalMs, poll, reset = null, paused = false, initialDelayMs = 0, debounceMs = 0, changeKey = null }) => {
  const workspaceActive = useWorkspaceActive();
  const pageVisible = usePageVisible();
  const active = workspaceActive && !paused && pageVisible;
  const resetSource = useRef(null);
  const timeoutRef = useRef(null);
  const controllerRef = useRef(null);
  const cancelledRef = useRef(true);
  const runTokenRef = useRef(0);
  const promiseRef = useRef(null);
  const triggerRef = useRef(null);
  const retryDelayRef = useRef(0);
  const cadenceRef = useRef(intervalMs);
  const activationRef = useRef(null);

  const clearScheduled = useCallback(() => {
    if (timeoutRef.current) {
      clearTimeout(timeoutRef.current);
      timeoutRef.current = null;
    }
  }, []);

  const run = useCallback(
    async (token) => {
      const controller = new AbortController();
      controllerRef.current = controller;
      let nextIntervalMs = intervalMs;
      try {
        const requestedInterval = await poll(controller.signal);
        if (requestedInterval?.retry) {
          retryDelayRef.current = Math.min(60000, retryDelayRef.current ? retryDelayRef.current * 2 : Math.max(5000, cadenceRef.current ?? intervalMs ?? 0));
          nextIntervalMs = retryDelayRef.current;
        } else if (requestedInterval === null || requestedInterval === false) {
          retryDelayRef.current = 0;
          nextIntervalMs = null;
          cadenceRef.current = null;
        } else if (Number.isFinite(Number(requestedInterval)) && Number(requestedInterval) > 0) {
          retryDelayRef.current = 0;
          nextIntervalMs = Number(requestedInterval);
          cadenceRef.current = nextIntervalMs;
        } else {
          retryDelayRef.current = 0;
        }
      } finally {
        if (controllerRef.current === controller) controllerRef.current = null;
        if (!cancelledRef.current && token === runTokenRef.current && nextIntervalMs != null) {
          timeoutRef.current = setTimeout(() => {
            const nextToken = runTokenRef.current + 1;
            runTokenRef.current = nextToken;
            promiseRef.current = run(nextToken);
          }, nextIntervalMs);
        }
      }
    },
    [intervalMs, poll],
  );

  useEffect(() => {
    triggerRef.current = ({ join = false } = {}) => {
      if (!enabled || !active || cancelledRef.current) return;
      if (join && controllerRef.current && !controllerRef.current.signal.aborted) return promiseRef.current;
      clearScheduled();
      runTokenRef.current += 1;
      controllerRef.current?.abort();
      promiseRef.current = run(runTokenRef.current);
      return promiseRef.current;
    };
  }, [clearScheduled, enabled, active, run]);

  const trigger = useCallback((options = {}) => {
    // A mutation can invalidate resources just before its caller asks to refresh.
    // Wait for that render, then join its new request instead of aborting it with
    // the caller's previous closure. Panel-input changes still refresh immediately.
    if (options.join) return new Promise((resolve) => setTimeout(() => resolve(triggerRef.current?.(options)), 0));
    return triggerRef.current?.(options);
  }, []);

  useEffect(() => {
    const activation = activationRef.current;
    const delay = active && activation?.active && activation.key !== changeKey ? debounceMs : initialDelayMs;
    if (!activation?.active || activation.key !== changeKey) { retryDelayRef.current = 0; cadenceRef.current = intervalMs; }
    activationRef.current = { active, key: changeKey };
    const previous = resetSource.current;
    if (!previous || previous.poll !== poll || previous.reset !== reset || previous.enabled !== enabled) {
      reset?.();
      resetSource.current = { poll, reset, enabled };
    }
    cancelledRef.current = !enabled || !active;
    clearScheduled();
    if (controllerRef.current) controllerRef.current.abort();
    if (!enabled || !active) return undefined;

    runTokenRef.current += 1;
    if (delay) timeoutRef.current = setTimeout(() => { promiseRef.current = run(runTokenRef.current); }, delay);
    else promiseRef.current = run(runTokenRef.current);

    return () => {
      cancelledRef.current = true;
      runTokenRef.current += 1;
      clearScheduled();
      if (controllerRef.current) controllerRef.current.abort();
    };
  }, [clearScheduled, enabled, active, run, reset, poll, initialDelayMs, debounceMs, changeKey, intervalMs]);

  return trigger;
};
