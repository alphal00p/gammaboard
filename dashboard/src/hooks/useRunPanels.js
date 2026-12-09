import { fetchRunPanels } from "../services/api";
import { useCallback } from "react";
import { usePanelSource } from "./usePanelSource";

export const useRunPanels = ({ runId, section = "summary", refreshKey } = {}) => {
  const fetchPanels = useCallback((_request, signal) => fetchRunPanels(runId, signal, section), [runId, section]);
  return usePanelSource({ enabled: runId != null, pollMs: section === "settings" ? null : 5000,
    fetchPanels, refreshKey, useCursor: false, cacheKey: `run-panels:${runId}:${section}` });
};
