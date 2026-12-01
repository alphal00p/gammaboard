import { useSyncExternalStore } from "react";

const openDropdowns = new Set();
const listeners = new Set();

export const dropdownIsActive = () => openDropdowns.size > 0;
export const subscribeDropdownActivity = (listener) => {
  listeners.add(listener);
  return () => listeners.delete(listener);
};

export function setDropdownActive(id, active) {
  const wasActive = dropdownIsActive();
  if (active) openDropdowns.add(id);
  else openDropdowns.delete(id);
  if (wasActive !== dropdownIsActive()) listeners.forEach((listener) => listener());
}

export const useDropdownActivity = () => useSyncExternalStore(
  subscribeDropdownActivity, dropdownIsActive, () => false,
);
