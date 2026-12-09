import { useCallback, useEffect, useMemo, useRef } from "react";
import { fetchCampaign } from "../services/api";
import { usePolledResource } from "./usePolledResource";
import { readResourceCache } from "../services/resourceCache";

export function useCampaign({ runId, taskId, section = "settings", group = null, selection = null, paused = false, refreshKey = null }) {
  const parameters = JSON.stringify({ section, group, selection });
  const settings = section === "settings";
  const enabled = runId != null && taskId != null;
  const cacheKey = ["settings", "children"].includes(section) ? null : `campaign:${runId}:${taskId}:${parameters}`;
  const fetchResource = useCallback((signal) => fetchCampaign(runId, taskId, { ...JSON.parse(parameters), revision: readResourceCache(cacheKey)?.data?.resource?.revision }, signal), [runId, taskId, parameters, cacheKey]);
  const configuration = usePolledResource({ enabled, pollMs: settings ? null : section === "overview" ? 2000 : section === "diagnostics" ? 30000 : 10000,
    initialData: null, fetchResource, paused, cacheKey, refreshKey });
  const fetchActivity = useCallback((signal) => fetchCampaign(runId, taskId, { section: "activity" }, signal), [runId, taskId]);
  const activity = usePolledResource({ enabled: enabled && settings && Boolean(configuration.data), pollMs: 10000,
    initialData: null, fetchResource: fetchActivity, paused, refreshKey });
  const requestedRevision = useRef(null);
  useEffect(() => {
    const revision = activity.data?.configuration_revision;
    const key = `${runId}:${taskId}:${revision}`;
    if (settings && revision && revision !== configuration.data?.configuration_revision && requestedRevision.current !== key) {
      requestedRevision.current = key;
      configuration.refresh();
    }
  }, [settings, runId, taskId, activity.data?.configuration_revision, configuration.data?.configuration_revision, configuration.refresh]);
  const data = useMemo(() => {
    if (!settings || !configuration.data || !activity.data) return configuration.data;
    const live = new Map(activity.data.children.map((c) => [c.run_id, c]));
    const children = configuration.data.children.map((child) => {
      const current = live.get(child.run_id);
      if (!current) return child;
      const tasks = new Map(child.tasks.map((t) => [String(t.id), t]));
      return { ...child, ...current, tasks: current.tasks.map((t) => ({ ...tasks.get(String(t.id)), ...t })) };
    });
    const allocation = configuration.data.settings.allocation;
    return { ...configuration.data, ...activity.data, children,
      capacity: Math.min(allocation.max_active_runs, activity.data.samplers, Math.floor(activity.data.evaluators / allocation.min_evaluators_per_run)) };
  }, [settings, configuration.data, activity.data]);
  const refresh = useCallback(() => Promise.all([configuration.refresh(), ...(settings ? [activity.refresh()] : [])]), [settings, configuration.refresh, activity.refresh]);
  return { ...configuration, data, refresh, error: configuration.error || (settings && activity.error),
    isFetching: configuration.isFetching || (settings && activity.isFetching) };
}
