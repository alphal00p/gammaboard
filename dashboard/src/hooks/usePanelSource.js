import { useResourceRevision } from "./useResourceRevision";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { usePolling } from "./usePolling";
import { asArray, isPlainObject } from "../utils/collections";
import { readResourceCache, writeResourceCache, deleteResourceCache, isResourceCurrent } from "../services/resourceCache";
import { useWorkspaceActive } from "../components/common/WorkspaceTabs";

const emptyState = Object.freeze({
  sourceId: null,
  panelSpecs: [],
  panelStates: [],
  panelValues: {},
  cursor: null,
  error: null,
  availableSections: null,
});

const asObject = (value) => (isPlainObject(value) ? value : {});
const PANEL_VALUES_STORAGE_PREFIX = "gammaboard.panel-values.v1.";
const canUseStorage = () => typeof window !== "undefined" && typeof window.localStorage !== "undefined";
const storageKeyForSource = (sourceId) => `${PANEL_VALUES_STORAGE_PREFIX}${sourceId}`;
const readStoredPanelValues = (sourceId) => {
  if (!sourceId || !canUseStorage()) return {};
  try {
    const raw = window.localStorage.getItem(storageKeyForSource(sourceId));
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    return asObject(parsed);
  } catch {
    return {};
  }
};
const writeStoredPanelValues = (sourceId, panelValues) => {
  if (!sourceId || !canUseStorage()) return;
  try {
    window.localStorage.setItem(storageKeyForSource(sourceId), JSON.stringify(asObject(panelValues)));
  } catch {
    // Ignore storage write errors to avoid breaking panel rendering in constrained browsers.
  }
};

const panelIdOf = (panel) => panel?.panel_id ?? null;

const mergePlotPoints = (previousPoints, incomingPoints) => {
  const byX = new Map();
  for (const point of asArray(previousPoints)) {
    const x = Number(point?.x);
    if (!Number.isFinite(x)) continue;
    byX.set(x, point);
  }
  for (const point of asArray(incomingPoints)) {
    const x = Number(point?.x);
    if (!Number.isFinite(x)) continue;
    byX.set(x, point);
  }
  let points = Array.from(byX.entries())
    .sort((left, right) => left[0] - right[0])
    .map(([, point]) => point);
  if (points.length > 1024) {
    const last = points.at(-1);
    const stride = Math.ceil(points.length / 1023);
    points = points.filter((_, index) => index % stride === 0);
    if (points.at(-1) !== last) points.push(last);
  }
  return points;
};

export const mergePanelState = (previous, incoming) => {
  if (!previous) return incoming;
  if (previous.kind === "strata" && incoming.kind === "strata") {
    const frames = new Map(asArray(previous.frames).map((frame) => [frame.samples, frame]));
    for (const frame of asArray(incoming.frames)) {
      const old = frames.get(frame.samples);
      frames.set(frame.samples, {
        ...frame,
        wall_time_ms: frame.wall_time_ms ?? old?.wall_time_ms ?? null,
        sampler_uptime_ms: frame.sampler_uptime_ms ?? old?.sampler_uptime_ms ?? null,
      });
    }
    let sorted = [...frames.values()].sort((a, b) => a.samples - b.samples);
    if (sorted.length > 1024) { const last = sorted.at(-1); const stride = Math.ceil(sorted.length / 1023); sorted = sorted.filter((_,i) => i % stride === 0); if (sorted.at(-1) !== last) sorted.push(last); }
    return { ...incoming, frames: sorted };
  }
  if (previous.kind === "scalar_timeseries" && incoming.kind === "scalar_timeseries") {
    return {
      ...previous,
      ...incoming,
      points: mergePlotPoints(previous.points, incoming.points),
    };
  }
  if (previous.kind === "multi_timeseries" && incoming.kind === "multi_timeseries") {
    const seriesMap = new Map(asArray(previous.series).map((series) => [series.id, { ...series }]));
    for (const series of asArray(incoming.series)) {
      const existing = seriesMap.get(series.id);
      seriesMap.set(series.id, { ...existing, ...series, points: mergePlotPoints(existing?.points, series.points) });
    }
    return {
      ...previous,
      ...incoming,
      series: Array.from(seriesMap.values()),
    };
  }
  return incoming;
};

const arraysEqualBy = (left, right, equal) => {
  if (left === right) return true;
  if (!Array.isArray(left) || !Array.isArray(right) || left.length !== right.length) return false;
  for (let index = 0; index < left.length; index += 1) {
    if (!equal(left[index], right[index])) return false;
  }
  return true;
};
const arraysEqual = (left, right) => arraysEqualBy(left, right, Object.is);

const panelStateEquals = (left, right) => {
  if (left === right) return true;
  if (!isPlainObject(left) || !isPlainObject(right)) return false;
  if (left.kind !== right.kind || panelIdOf(left) !== panelIdOf(right)) return false;
  if (left.kind === "pdf_comparison") {
    const a=left.data, b=right.data;
    if(!a||!b)return a===b;
    const {integrand_values: av,pdf_values: ap,strata: as,pdf_steps: ast,...am}=a;
    const {integrand_values: bv,pdf_values: bp,strata: bs,pdf_steps: bst,...bm}=b;
    return JSON.stringify(left.geometry)===JSON.stringify(right.geometry)
      && JSON.stringify(am)===JSON.stringify(bm)
      && arraysEqual(av,bv) && arraysEqual(ap,bp)
      && arraysEqualBy(as?.prefixes,bs?.prefixes,arraysEqual)
      && arraysEqual(as?.probabilities,bs?.probabilities)
      && arraysEqual(as?.actual_strata,bs?.actual_strata)
      && arraysEqualBy(as?.pdf_values,bs?.pdf_values,arraysEqual)
      && arraysEqual(ast?.edges,bst?.edges)
      && arraysEqualBy(ast?.densities,bst?.densities,arraysEqual);
  }
  if (left.kind === "image2d" && right.kind === "image2d") {
    return (
      left.width === right.width &&
      left.height === right.height &&
      left.color_mode === right.color_mode &&
      left.normalization_mode === right.normalization_mode &&
      arraysEqual(left.x_range, right.x_range) &&
      arraysEqual(left.y_range, right.y_range) &&
      arraysEqual(left.values, right.values) &&
      arraysEqual(left.imag_values, right.imag_values) &&
      arraysEqual(left.invalid_indices, right.invalid_indices) &&
      left.metric_label === right.metric_label &&
      left.metric_mode === right.metric_mode &&
      left.x_label === right.x_label &&
      left.y_label === right.y_label
    );
  }
  if (left.kind === "progress" && right.kind === "progress") {
    return (
      left.current === right.current &&
      left.total === right.total &&
      left.unit === right.unit &&
      left.eta_seconds === right.eta_seconds
    );
  }
  return false;
};

const panelStateArraysEqual = (left, right) => arraysEqualBy(left, right, panelStateEquals);

const applyUpdates = (previousStates, updates, resetRequired) => {
  if (!resetRequired && asArray(updates).length === 0) return previousStates;
  const next = resetRequired
    ? new Map()
    : new Map(
        asArray(previousStates)
          .map((panel) => [panelIdOf(panel), panel])
          .filter(([id]) => id),
      );

  for (const update of asArray(updates)) {
    const panel = update?.panel;
    const panelId = panelIdOf(panel);
    if (!panelId) continue;
    if (update?.mode === "append") {
      next.set(panelId, mergePanelState(next.get(panelId), panel));
    } else {
      const previousPanel = next.get(panelId) ?? asArray(previousStates).find(state => panelIdOf(state) === panelId);
      next.set(panelId, panelStateEquals(previousPanel, panel) ? previousPanel : panel);
    }
  }

  const nextStates = Array.from(next.values());
  return panelStateArraysEqual(previousStates, nextStates) ? previousStates : nextStates;
};

const defaultPanelValue = (spec) => {
  const state = spec?.state;
  if (!state || typeof state !== "object") return undefined;
  if (state.kind === "select") return state.default_value ?? null;
  return undefined;
};

const reconcilePanelValues = (previousValues, panelSpecs, resetRequired) => {
  const previous = asObject(previousValues);
  const next = resetRequired ? {} : { ...previous };
  let changed = resetRequired && Object.keys(previous).length > 0;
  const knownIds = new Set();

  for (const spec of asArray(panelSpecs)) {
    if (!spec?.panel_id) continue;
    knownIds.add(spec.panel_id);
    if (!(spec.panel_id in next)) {
      const defaultValue = defaultPanelValue(spec);
      if (defaultValue !== undefined) {
        next[spec.panel_id] = defaultValue;
        changed = true;
      }
    }
  }

  for (const key of Object.keys(next)) {
    if (!knownIds.has(key)) {
      delete next[key];
      changed = true;
    }
  }

  return changed ? next : previous;
};

const panelValueEquals = (left, right) => {
  if (Object.is(left, right)) return true;
  if (!isPlainObject(left) || !isPlainObject(right)) return false;
  const leftEntries = Object.entries(left);
  const rightEntries = Object.entries(right);
  if (leftEntries.length !== rightEntries.length) return false;
  return leftEntries.every(([key, value]) => Object.is(value, right[key]));
};

export const usePanelSource = ({ enabled = true, pollMs = 5000, fetchPanels, useCursor = true, refreshKey = null, paused = false, cacheKey = null, persistValues = true, retainOnCacheChange = false, initialSourceId = null } = {}) => {
  const resetSourceRef = useRef(null);
  const lastUpdateRef = useRef(null);
  const revision = useResourceRevision();
  const cached = useMemo(() => cacheKey ? readResourceCache(cacheKey) : null, [cacheKey, revision]);
  const workspaceActive = useWorkspaceActive();
  const active = enabled && workspaceActive && !paused;
  const [state, setState] = useState(emptyState);
  const stateRef = useRef(emptyState);
  const [lastUpdate, setLastUpdate] = useState(null);
  const [isFetching, setIsFetching] = useState(false);
  const [source, setSource] = useState(null);
  const previousRefreshKey = useRef(refreshKey);
  const cursorRef = useRef(null);
  const panelValuesRef = useRef({});
  const pendingActionsRef = useRef([]);
  const refreshSeededPanelValuesRef = useRef(false);
  const revalidating = useRef(true);
  useEffect(() => { if (active) revalidating.current = true; }, [active, fetchPanels]);

  useEffect(() => {
    cursorRef.current = state.cursor;
  }, [state.cursor]);

  useEffect(() => {
    panelValuesRef.current = state.panelValues;
  }, [state.panelValues]);

  useEffect(() => {
    if (persistValues) writeStoredPanelValues(state.sourceId, state.panelValues);
  }, [state.panelValues, state.sourceId, persistValues]);

  const poll = useCallback(
    async (signal) => {
      if (!enabled || typeof fetchPanels !== "function") return;
      setSource({ fetch: fetchPanels, key: cacheKey, discarded: revision.discarded });
      setIsFetching(true);
      try {
        const response = await fetchPanels(
          {
            cursor: useCursor ? cursorRef.current : null,
            panelState: panelValuesRef.current,
            panelActions: pendingActionsRef.current,
            revision: stateRef.current.resource?.revision ?? null,
          },
          signal,
        );
        if (signal.aborted || !isResourceCurrent(revision)) return;
        pendingActionsRef.current = [];
        const nextPollAfterMs =
          response && Object.prototype.hasOwnProperty.call(response, "poll_after_ms")
            ? response.poll_after_ms
            : undefined;

        if (response?.not_modified) {
          if (!stateRef.current.resource?.revision) throw new Error("Cached panel revision is unavailable; reload the view.");
          if (stateRef.current.error) {
            stateRef.current = { ...stateRef.current, error: null };
            setState(stateRef.current);
          }
          return nextPollAfterMs;
        }

        const nextState = (() => {
          const previous = stateRef.current;
          const nextSourceId = response?.source_id ?? previous.sourceId;
          const sourceChanged =
            previous.sourceId != null && response?.source_id != null && previous.sourceId !== response.source_id;
          const shouldSeedFromStorage = sourceChanged || (previous.sourceId == null && nextSourceId != null);
          const resetRequired = response?.reset_required === true || sourceChanged;
          const receivedPanelSpecs = Array.isArray(response?.panels) ? response.panels : null;
          const panelSpecs =
            receivedPanelSpecs && (receivedPanelSpecs.length > 0 || resetRequired || !useCursor)
              ? receivedPanelSpecs
              : previous.panelSpecs;
          const seededPanelValues = shouldSeedFromStorage
            ? persistValues ? readStoredPanelValues(nextSourceId) : {}
            : panelValuesRef.current;
          const panelValues = reconcilePanelValues(seededPanelValues, panelSpecs, resetRequired && !sourceChanged);
          if (shouldSeedFromStorage && nextSourceId !== initialSourceId && Object.keys(panelValues).length > 0) {
            refreshSeededPanelValuesRef.current = true;
          }
          panelValuesRef.current = panelValues;
          const panelStates = applyUpdates(previous.panelStates, response?.updates, resetRequired || !useCursor);
          const cursor = Object.hasOwn(response ?? {}, "cursor") ? response.cursor : resetRequired ? null : previous.cursor;
          const availableSections = response?.available_sections ?? (resetRequired ? null : previous.availableSections);
          if (
            previous.sourceId === nextSourceId &&
            previous.panelSpecs === panelSpecs &&
            previous.panelStates === panelStates &&
            previous.panelValues === panelValues &&
            previous.cursor === cursor &&
            previous.availableSections === availableSections &&
            previous.error == null && previous.resource?.revision === response?.resource?.revision
          ) {
            return previous;
          }
          return {
            sourceId: nextSourceId,
            panelSpecs,
            panelStates,
            panelValues,
            cursor,
            error: null,
            availableSections,
            resource: response?.resource ?? null,
          };
        })();
        stateRef.current = nextState;
        cursorRef.current = nextState.cursor;
        setState(nextState);
        const updated = new Date().toLocaleTimeString();
        lastUpdateRef.current = updated;
        setLastUpdate(updated);
        writeResourceCache(cacheKey, { state: nextState, lastUpdate: updated }, revision);
        if (refreshSeededPanelValuesRef.current) {
          refreshSeededPanelValuesRef.current = false;
          return 1;
        }
        if (nextPollAfterMs === null) return null;
        if (Number.isFinite(Number(nextPollAfterMs)) && Number(nextPollAfterMs) > 0) return Number(nextPollAfterMs);
        return undefined;
      } catch (err) {
        if (signal.aborted || !isResourceCurrent(revision) || err?.name === "AbortError") return;
        const invalid = [401,403,404].includes(err?.status);
        if (invalid) deleteResourceCache(cacheKey);
        const next = { ...(invalid ? emptyState : stateRef.current), error: err?.message || "Failed to fetch panels" };
        stateRef.current = next;
        setState(next);
        return { retry: true };
      } finally {
        if (!signal.aborted && isResourceCurrent(revision)) { revalidating.current = false; setIsFetching(false); }
      }
    },
    [enabled, fetchPanels, useCursor, cacheKey, persistValues, revision, initialSourceId],
  );

  const reset = useCallback(() => {
    const saved = cacheKey ? readResourceCache(cacheKey) : null;
    const previous = resetSourceRef.current;
    const retain = previous?.fetch === fetchPanels && previous.discarded === revision.discarded
      && (retainOnCacheChange || previous.key === cacheKey);
    resetSourceRef.current = { fetch: fetchPanels, key: cacheKey, discarded: revision.discarded };
    const restored = saved?.state ?? (retain ? stateRef.current : emptyState);
    cursorRef.current = restored.cursor;
    panelValuesRef.current = persistValues && (restored.sourceId || initialSourceId) ? { ...restored.panelValues, ...readStoredPanelValues(restored.sourceId || initialSourceId) } : restored.panelValues;
    pendingActionsRef.current = [];
    stateRef.current = { ...restored, panelValues: panelValuesRef.current, error: null };
    refreshSeededPanelValuesRef.current = false;
    setState(stateRef.current);
    const updated = saved?.lastUpdate ?? (retain ? lastUpdateRef.current : null);
    lastUpdateRef.current = updated;
    setLastUpdate(updated);
    setIsFetching(false);
    revalidating.current = true;
  }, [cacheKey, persistValues, retainOnCacheChange, fetchPanels, revision, initialSourceId]);

  const triggerPoll = usePolling({ enabled, intervalMs: pollMs, poll, reset, paused });
  useEffect(() => {
    if (previousRefreshKey.current !== refreshKey) {
      previousRefreshKey.current = refreshKey;
      triggerPoll();
    }
  }, [refreshKey, triggerPoll]);

  const setPanelValue = useCallback(
    (panelId, value, shouldTriggerPoll = true) => {
      const existing = panelValuesRef.current?.[panelId];
      if (panelValueEquals(existing, value)) return;
      const nextPanelValues = {
        ...asObject(panelValuesRef.current),
        [panelId]: value,
      };
      panelValuesRef.current = nextPanelValues;
      const next = { ...stateRef.current, panelValues: nextPanelValues };
      stateRef.current = next;
      setState(next);
      if (shouldTriggerPoll) triggerPoll();
    },
    [triggerPoll],
  );

  const invokePanelAction = useCallback(
    (panelId, actionId, payload = null) => {
      pendingActionsRef.current = [
        ...pendingActionsRef.current,
        {
          panel_id: panelId,
          action_id: actionId,
          payload,
        },
      ];
      triggerPoll();
    },
    [triggerPoll],
  );

  const matches = source?.fetch === fetchPanels && source.discarded === revision.discarded
    && (source.key === cacheKey || retainOnCacheChange);
  const displayState = matches ? state : cached?.state ?? emptyState;
  const displayUpdate = matches ? lastUpdate : cached?.lastUpdate ?? null;
  return useMemo(
    () => ({
      ...displayState,
      lastUpdate: displayUpdate,
      isLoading: enabled && !displayUpdate && !displayState.error,
      isFetching: enabled && (!matches || isFetching),
      isRevalidating: active && Boolean(displayUpdate) && revalidating.current && (!matches || isFetching),
      setPanelValue,
      invokePanelAction,
    }),
    [invokePanelAction, setPanelValue, displayState, displayUpdate, source, fetchPanels, enabled, isFetching, active, matches],
  );
};

export const usePanelResource = ({ id, pollMs, fetchById, refreshKey, cache = false }) => {
  const enabled = id != null;
  const fetchPanels = useCallback(
    (_request, signal) => fetchById(id, signal),
    [fetchById, id],
  );
  return usePanelSource({ enabled, pollMs, fetchPanels, useCursor: false, refreshKey, cacheKey: enabled && cache ? `${cache}:${id}` : null });
};
