// Formatting only: preserve the raw title and map key used to match bundles.
export const observableLabel = (name, title) => {
  const key = typeof name === "string" ? name.trim() : "";
  const label = typeof title === "string" ? title.trim() : "";
  return label && key && label !== key ? `${label} (${key})` : label || key;
};
