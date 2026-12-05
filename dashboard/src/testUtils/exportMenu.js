import { fireEvent, screen, within } from "@testing-library/react";

export const openExport = (title) => {
  fireEvent.click(screen.getByRole("button", { name: title, exact: true }));
  return within(screen.getByRole("dialog", { name: title, exact: true }));
};

export const chooseFormat = (view, format) => {
  fireEvent.mouseDown(view.getByRole("combobox", { name: "Format" }));
  fireEvent.click(screen.getByRole("option", { name: format, exact: true }));
};
