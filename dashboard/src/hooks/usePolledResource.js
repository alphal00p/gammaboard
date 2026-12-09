import { useResourceRevision } from "./useResourceRevision";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { readResourceCache, writeResourceCache, deleteResourceCache, isResourceCurrent } from "../services/resourceCache";
import { usePolling } from "./usePolling";

const formatTime = () => new Date().toLocaleTimeString(undefined, { hourCycle: "h23", hour: "2-digit", minute: "2-digit", second: "2-digit" });

export const usePolledResource = ({ enabled = true, pollMs, initialData, fetchResource, onError = null, paused = false, cacheKey = null, retainOnCacheChange = false, initialDelayMs = 0, debounceMs = 0, refreshKey = null } = {}) => {
  const revision = useResourceRevision();
  const cached = useMemo(() => cacheKey ? readResourceCache(cacheKey) : null, [cacheKey, revision]);
  const [data, setData] = useState(initialData);
  const [isConnected, setIsConnected] = useState(false);
  const [lastUpdate, setLastUpdate] = useState(null);
  const [error, setError] = useState(null);
  const [isFetching, setIsFetching] = useState(false);
  const [source, setSource] = useState(null);
  const resetSource = useRef(null);
  const initialDataRef = useRef(initialData);
  const onErrorRef = useRef(onError);

  useEffect(() => {
    initialDataRef.current = initialData;
  }, [initialData]);

  useEffect(() => {
    onErrorRef.current = onError;
  }, [onError]);

  const poll = useCallback(
    async (signal) => {
      if (!enabled || typeof fetchResource !== "function") {
        setData(initialDataRef.current);
        setError(null);
        setIsConnected(false);
        return;
      }

      setSource({ fetch: fetchResource, key: cacheKey, discarded: revision.discarded });
      setIsFetching(true);
      try {
        const nextData = await fetchResource(signal);
        if (signal.aborted || !isResourceCurrent(revision)) return;
        if (nextData?.not_modified) {
          if (!cacheKey || !readResourceCache(cacheKey)?.data) throw new Error("Cached resource expired; retrying.");
          setError(null); setIsConnected(true);
          return nextData.poll_after_ms;
        }
        setData(nextData);
        setError(null);
        setIsConnected(true);
        const updated = formatTime();
        setLastUpdate(updated);
        if (cacheKey) writeResourceCache(cacheKey, { data: nextData, lastUpdate: updated }, revision);
        return nextData?.poll_after_ms;
      } catch (err) {
        if (signal.aborted || !isResourceCurrent(revision) || err?.name === "AbortError") return;
        if ([401,403,404].includes(err?.status)) { deleteResourceCache(cacheKey); setData(initialDataRef.current); }
        setError(err);
        setIsConnected(false);
        onErrorRef.current?.(err);
        return { retry: true };
      } finally {
        if (!signal.aborted && isResourceCurrent(revision)) setIsFetching(false);
      }
    },
    [enabled, fetchResource, cacheKey, revision, refreshKey],
  );

  const reset = useCallback(() => {
    const saved = cacheKey ? readResourceCache(cacheKey) : null;
    const previous = resetSource.current;
    const retain = previous?.fetch === fetchResource && previous.discarded === revision.discarded
      && (retainOnCacheChange || previous.key === cacheKey);
    resetSource.current = { fetch: fetchResource, key: cacheKey, discarded: revision.discarded };
    setData((previous) => saved?.data ?? (retain ? previous : initialDataRef.current)); setError(null); setLastUpdate((previous) => saved?.lastUpdate ?? (retain ? previous : null)); setIsConnected(false); setIsFetching(false);
  }, [cacheKey, retainOnCacheChange, fetchResource, revision]);
  const trigger = usePolling({ enabled, intervalMs: pollMs, poll, reset, paused, initialDelayMs, debounceMs, changeKey: cacheKey });

  const refresh = useCallback(() => trigger({ join: true }), [trigger]);
  const matches = source?.fetch === fetchResource && source.discarded === revision.discarded
    && (source.key === cacheKey || retainOnCacheChange);
  return useMemo(
    () => ({
      data: matches ? data : cached?.data ?? initialDataRef.current,
      isConnected: matches && isConnected,
      lastUpdate: matches ? lastUpdate : cached?.lastUpdate ?? null,
      error: matches ? error : null,
      isLoading: enabled && (!matches ? !cached : !lastUpdate && !error),
      isFetching: enabled && (!matches || isFetching),
      refresh,
    }),
    [data, error, isConnected, lastUpdate, source, fetchResource, enabled, isFetching, refresh, cached, matches],
  );
};
