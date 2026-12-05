import { useSyncExternalStore } from "react";
import { getResourceRevision, subscribeResourceCache } from "../services/resourceCache";

// Authentication/deletion discards data; other successful edits keep the last
// display while every mounted active reader revalidates immediately.
export const useResourceRevision = () => useSyncExternalStore(
  subscribeResourceCache, getResourceRevision, getResourceRevision,
);
