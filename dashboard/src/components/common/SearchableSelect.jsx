import { Autocomplete } from "@mui/material";
import { useState } from "react";
import { useWorkspaceActive } from "./WorkspaceTabs";

const sameOption = (left, right) => left === right;
const optionLabel = (option) => option?.label ?? option;

// Autocomplete treats a new selected object as a selection change, resetting
// both the input and highlighted row. Polls usually replace that object even
// when its identity and label are unchanged. Keep the selection reference in
// that case; options and the rest of the dashboard can continue updating.
export default function SearchableSelect({ open, onOpen, onClose, onChange, onKeyDown,
  renderOption, value, disableCloseOnSelect = false,
  isOptionEqualToValue = sameOption, getOptionLabel = optionLabel, ...props }) {
  const [localOpen, setLocalOpen] = useState(false);
  const [selection, setSelection] = useState(value);
  const equal = (left, right) => left === right || (left != null && right != null
    && isOptionEqualToValue(left, right) && getOptionLabel(left) === getOptionLabel(right));
  const unchanged = props.multiple && Array.isArray(value) && Array.isArray(selection)
    ? value.length === selection.length && value.every((item, index) => equal(item, selection[index]))
    : equal(value, selection);
  if (!unchanged) setSelection(value);
  const workspaceActive = useWorkspaceActive();
  const isOpen = open ?? localOpen;

  const close = (event, reason) => {
    if (open === undefined) setLocalOpen(false);
    onClose?.(event, reason);
  };

  // MUI also resynchronizes the highlight on the first unchanged render after
  // opening/filtering when it owns close-on-select. Own that close locally so
  // an unrelated poll cannot move the highlight back to the selected option.
  return <Autocomplete {...props} disableCloseOnSelect
    onChange={(event, next, reason, details) => {
      onChange?.(event, next, reason, details);
      if (!disableCloseOnSelect && ["selectOption", "createOption"].includes(reason)
        && !event?.ctrlKey && !event?.metaKey) close(event, reason);
    }} open={isOpen && workspaceActive}
    onKeyDown={(event) => {
      onKeyDown?.(event);
      // Selecting the already-selected item doesn't emit onChange.
      const highlighted = document.getElementById(event.target.getAttribute("aria-activedescendant"));
      if (!event.defaultMuiPrevented && !disableCloseOnSelect && !props.multiple
        && isOpen && event.key === "Enter" && highlighted?.getAttribute("aria-selected") === "true"
        && !event.ctrlKey && !event.metaKey) close(event, "selectOption");
    }}
    renderOption={(optionProps, option, ...rest) => {
      const { key, onClick, ...attributes } = optionProps;
      const click = (event) => {
        onClick?.(event);
        if (!disableCloseOnSelect && !props.multiple && equal(option, value)
          && !event.ctrlKey && !event.metaKey) close(event, "selectOption");
      };
      return renderOption ? renderOption({ ...attributes, key, onClick: click }, option, ...rest)
        : <li key={key} {...attributes} onClick={click}>{getOptionLabel(option)}</li>;
    }}
    value={unchanged ? selection : value}
    isOptionEqualToValue={isOptionEqualToValue} getOptionLabel={getOptionLabel}
    onOpen={(event) => {
      if (open === undefined) setLocalOpen(true);
      onOpen?.(event);
    }}
    onClose={close} />;
}
