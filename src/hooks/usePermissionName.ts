import { useEffect, useState } from "react";
import { getControlPermissionName } from "../lib/api";

/**
 * macOS 27 renamed the Accessibility permission ("Device Control and Data
 * Access" in 27.0–27.2, "System & App Protection Override" from 27.3). Every
 * text that names the pane uses this, so users look for the name they see.
 * Fetched once per window; "Accessibility" until the answer arrives.
 */
let cached: string | null = null;
let pending: Promise<string> | null = null;

export function usePermissionName(): string {
  const [name, setName] = useState(cached ?? "Accessibility");
  useEffect(() => {
    if (cached) return;
    let alive = true;
    pending ??= getControlPermissionName()
      .then((value) => (cached = value))
      .catch(() => "Accessibility");
    void pending.then((value) => {
      if (alive) setName(value);
    });
    return () => {
      alive = false;
    };
  }, []);
  return name;
}
