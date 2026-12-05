// Page-session LRU. Control responses are never retained; readers share only
// concurrent work. An invalidation fences every response started before it.
const entries = new Map();
const inFlight = new Map();
const listeners = new Set();
const MAX_BYTES = 64 * 1024 * 1024;
const MAX_ENTRIES = 64;
const TTL_MS = 30 * 60 * 1000;
let bytes = 0;
let revision = { generation: 0, discarded: 0 };
const abortError = () => new DOMException("Aborted", "AbortError");

export const getResourceRevision = () => revision;
export const subscribeResourceCache = (listener) => {
  listeners.add(listener);
  return () => listeners.delete(listener);
};
export const isResourceCurrent = (version) => version === revision;

export function invalidateResourceCache({ discard = false } = {}) {
  if (discard) { entries.clear(); bytes = 0; }
  revision = { generation: revision.generation + 1, discarded: revision.discarded + Number(discard) };
  for (const entry of inFlight.values()) entry.controller.abort();
  inFlight.clear();
  for (const listener of listeners) listener();
}
export const clearResourceCache = () => invalidateResourceCache({ discard: true });
export function deleteResourceCache(key) {
  const entry = entries.get(key);
  if (entry) { bytes -= entry.bytes; entries.delete(key); }
}
export function readResourceCache(key) {
  const entry = entries.get(key);
  if (!entry) return null;
  if (Date.now() - entry.saved > TTL_MS) { deleteResourceCache(key); return null; }
  entries.delete(key);
  entries.set(key, entry);
  return entry.value;
}
export function writeResourceCache(key, value, version = revision) {
  if (!key || !isResourceCurrent(version)) return;
  const size = JSON.stringify(value).length * 2;
  deleteResourceCache(key);
  if (size > MAX_BYTES) return;
  entries.set(key, { value, bytes: size, saved: Date.now() });
  bytes += size;
  while (bytes > MAX_BYTES || entries.size > MAX_ENTRIES) deleteResourceCache(entries.keys().next().value);
}

export function requestResource(key, fetchResource, signal) {
  if (signal?.aborted) return Promise.reject(abortError());
  let entry = inFlight.get(key);
  if (!entry || entry.controller.signal.aborted) {
    const controller = new AbortController();
    entry = { controller, consumers: new Set(), version: revision };
    const current = entry;
    entry.promise = Promise.resolve().then(() => {
      controller.signal.throwIfAborted();
      return fetchResource(controller.signal);
    }).finally(() => {
      if (inFlight.get(key) === current) inFlight.delete(key);
    });
    inFlight.set(key, entry);
  }
  const current = entry;
  return new Promise((resolve, reject) => {
    const consumer = {};
    current.consumers.add(consumer);
    let finished = false;
    const finish = (callback, value) => {
      if (finished) return;
      finished = true;
      signal?.removeEventListener("abort", abort);
      current.controller.signal.removeEventListener("abort", abort);
      current.consumers.delete(consumer);
      if (!current.consumers.size) current.controller.abort();
      callback(value);
    };
    const abort = () => finish(reject, abortError());
    signal?.addEventListener("abort", abort, { once: true });
    current.controller.signal.addEventListener("abort", abort, { once: true });
    current.promise.then(
      (value) => isResourceCurrent(current.version) ? finish(resolve, value) : abort(),
      (error) => isResourceCurrent(current.version) ? finish(reject, error) : abort(),
    );
  });
}
