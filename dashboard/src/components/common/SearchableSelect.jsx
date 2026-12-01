import { Autocomplete } from "@mui/material";
import { useEffect, useRef, useState } from "react";
import { setDropdownActive } from "../../hooks/dropdownActivity";
import { useWorkspaceActive } from "./WorkspaceTabs";

// Background snapshots must not replace options underneath the pointer.
// Search requests and explicit pagination remain available while the popup is open.
export default function SearchableSelect({ open, onOpen, onClose, ...props }) {
  const [localOpen, setLocalOpen] = useState(false);
  const id = useRef(Symbol("searchable-dropdown"));
  const workspaceActive = useWorkspaceActive();
  const isOpen = open ?? localOpen;

  useEffect(() => {
    const token = id.current;
    setDropdownActive(token, isOpen && workspaceActive);
    return () => setDropdownActive(token, false);
  }, [isOpen, workspaceActive]);

  return <Autocomplete {...props} open={isOpen && workspaceActive}
    onOpen={(event) => {
      setDropdownActive(id.current, workspaceActive);
      if (open === undefined) setLocalOpen(true);
      onOpen?.(event);
    }}
    onClose={(event, reason) => {
      if (open === undefined) {
        setLocalOpen(false);
        setDropdownActive(id.current, false);
      }
      // Controlled callers can keep the popup open (e.g. "load more").
      onClose?.(event, reason);
    }} />;
}
