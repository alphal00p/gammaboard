import { useCallback, useEffect, useRef } from "react";
import { fetchRunPerformance } from "../services/api";
import { usePanelSource } from "./usePanelSource";

export const useRunPerformancePanels = ({ runId, taskId = null, evaluatorNodeName = null, selection = null, pollMs = 5000, paused = false, view = null } = {}) => {
  const parameters = useRef({ selection, evaluatorNodeName, view });
  useEffect(() => { parameters.current = { selection, evaluatorNodeName, view }; }, [selection, evaluatorNodeName, view]);
  // Window changes refresh this source without clearing its panels. Run changes
  // still reset the source, so another run's measurements are never retained.
  const fetchPanels = useCallback(
    async (_request, signal) => {
      const result = await fetchRunPerformance(runId, parameters.current.selection, parameters.current.evaluatorNodeName, signal, parameters.current.view, taskId);
      return { ...result, poll_after_ms: pollMs };
    },
    [runId, taskId, pollMs],
  );
  const source = usePanelSource({
    enabled: runId != null,
    pollMs,
    fetchPanels,
    useCursor: false,
    paused,
    retainOnCacheChange: true,
    cacheKey: `performance:${runId}:${taskId}:${JSON.stringify(selection)}:${evaluatorNodeName ?? "all"}:${view ?? "all"}`,
  });
  return { ...source, refreshing: source.isFetching };
};
