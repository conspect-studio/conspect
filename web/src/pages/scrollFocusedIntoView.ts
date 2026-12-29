import type { FocusEvent } from "react";

/**
 * The dialog focus trap wraps with `preventScroll`, so on a short view Tab would
 * land on a control out of sight. The text area itself is left where it is.
 */
export function scrollFocusedIntoView(event: FocusEvent<HTMLElement>): void {
  const target: Element = event.target;
  if (!target.classList.contains("ca-scroll")) {
    target.scrollIntoView({ block: "nearest" });
  }
}
