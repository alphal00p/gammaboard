import { useEffect, useState } from "react";
import { rebinObservableHistogram } from "../../services/api";

// Immutable resource responses own their cache lifetime; inactive data needs no repeat request.
const cache = new WeakMap();
export function useObservableRebin(histogram, factor) {
  const [response, setResponse] = useState(null);
  useEffect(() => {
    if (!histogram || factor <= 1) return undefined;
    let factors = cache.get(histogram);
    if (!factors) { factors = new Map(); cache.set(histogram, factors); }
    const saved = factors.get(factor);
    if (saved) return undefined;
    const controller = new AbortController();
    rebinObservableHistogram(histogram, factor, controller.signal).then((result) => {
      if (controller.signal.aborted) return;
      factors.set(factor, result);
      setResponse({ histogram, factor, result });
    }).catch((error) => {
      if (!controller.signal.aborted) setResponse({ histogram, factor, result: { error: error.message || "Could not load recorded statistics" } });
    });
    return () => controller.abort();
  }, [histogram, factor]);
  if (!histogram || factor <= 1) return { loading: false, exact: false };
  const result = cache.get(histogram)?.get(factor)
    || (response?.histogram === histogram && response.factor === factor ? response.result : null);
  return result ? { ...result, loading: false } : { loading: true, exact: false };
}
