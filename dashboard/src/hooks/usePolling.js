import { useCallback, useEffect, useRef } from "react";
import { usePageVisible } from "./usePageVisible";
import { useWorkspaceActive } from "../components/common/WorkspaceTabs";
import { dropdownIsActive, subscribeDropdownActivity, useDropdownActivity } from "./dropdownActivity";

export const usePolling = ({ enabled = true, intervalMs, poll, reset = null, paused = false }) => {
  const workspaceActive = useWorkspaceActive();
  const pageVisible = usePageVisible();
  const dropdownActive = useDropdownActivity();
  const active = workspaceActive && !paused && pageVisible && !dropdownActive;
  const resetSource = useRef(null);
  const timeoutRef = useRef(null);
  const controllerRef = useRef(null);
  const cancelledRef = useRef(true);
  const runTokenRef = useRef(0);

  const clearScheduled = useCallback(() => {
    if (timeoutRef.current) {
      clearTimeout(timeoutRef.current);
      timeoutRef.current = null;
    }
  }, []);

  useEffect(() => subscribeDropdownActivity(() => {
    // Abort synchronously on open, including responses that arrive before
    // React applies the paused render. Existing data stays on screen.
    if (dropdownIsActive()) {
      clearScheduled();
      controllerRef.current?.abort();
    }
  }), [clearScheduled]);

  const run = useCallback(
    async (token) => {
      if (dropdownIsActive()) return;
      const controller = new AbortController();
      controllerRef.current = controller;
      let nextIntervalMs = intervalMs;
      try {
        const requestedInterval = await poll(controller.signal);
        if (requestedInterval === null || requestedInterval === false) {
          nextIntervalMs = null;
        } else if (Number.isFinite(Number(requestedInterval)) && Number(requestedInterval) > 0) {
          nextIntervalMs = Number(requestedInterval);
        }
      } finally {
        if (controllerRef.current === controller) controllerRef.current = null;
        if (!cancelledRef.current && !dropdownIsActive() && token === runTokenRef.current && nextIntervalMs != null) {
          timeoutRef.current = setTimeout(() => {
            const nextToken = runTokenRef.current + 1;
            runTokenRef.current = nextToken;
            run(nextToken);
          }, nextIntervalMs);
        }
      }
    },
    [intervalMs, poll],
  );

  const trigger = useCallback(() => {
    if (!enabled || !active || cancelledRef.current || dropdownIsActive()) return;
    clearScheduled();
    runTokenRef.current += 1;
    if (controllerRef.current) controllerRef.current.abort();
    return run(runTokenRef.current);
  }, [clearScheduled, enabled, active, run]);

  useEffect(() => {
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
    run(runTokenRef.current);

    return () => {
      cancelledRef.current = true;
      runTokenRef.current += 1;
      clearScheduled();
      if (controllerRef.current) controllerRef.current.abort();
    };
  }, [clearScheduled, enabled, active, run, reset, poll]);

  return trigger;
};
