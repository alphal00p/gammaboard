import { useCallback, useEffect, useRef } from "react";
import { fetchRunPerformanceGraphs } from "../services/api";
import { readResourceCache } from "../services/resourceCache";
import { usePolledResource } from "./usePolledResource";

export function usePerformanceHistory({ runId, taskId = null, selection, pollMs }) {
  const key = `performance-graphs:${runId}:${taskId}:${JSON.stringify(selection)}`;
  const parameters = useRef({ selection, key });
  useEffect(() => { parameters.current = { selection, key }; }, [selection, key]);
  const fetchResource = useCallback(async (signal) => {
    const { selection: range, key: cacheKey } = parameters.current;
    const saved = readResourceCache(cacheKey)?.data;
    // A fixed past viewport needs fresh navigation context less often. Its
    // validator is separate from the more recently refreshed selected detail.
    const context = !saved || !range || range.seconds != null || range.follow
      || Date.now() - (saved.contextAt ?? 0) >= 30000;
    const response = await fetchRunPerformanceGraphs(runId, range, signal, {
      ...(taskId != null ? { taskId } : {}), context, revision: context ? saved?.contextRevision : saved?.resource?.revision,
    });
    if (response.not_modified) {
      if (!saved) throw new Error("Performance history cache expired; retrying.");
      return context ? { ...saved, contextAt: Date.now() } : saved;
    }
    if (response.full) return { ...response, contextAt: Date.now(), contextRevision: response.resource?.revision };
    if (!context && saved) return { ...saved, detail: response, resource: response.resource };
    // Compatibility with a backend predating the combined graph response.
    return { full: response, detail: null, resource: response.resource,
      contextAt: Date.now(), contextRevision: response.resource?.revision };
  }, [runId, taskId]);
  return usePolledResource({ enabled: runId != null, pollMs, initialData: null, fetchResource,
    cacheKey: key, retainOnCacheChange: true, initialDelayMs: selection ? 150 : 0 });
}
