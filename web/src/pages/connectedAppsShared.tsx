// Pieces shared by the parts of Settings → Connected apps.
import { Fragment, useEffect, useRef } from "react";
import type { JSX, ReactNode, Ref } from "react";
import { useLingui } from "@lingui/react/macro";
import * as DialogPrimitive from "@radix-ui/react-dialog";
import { X } from "lucide-react";

import {
  Dialog,
  DialogOverlay,
  DialogPortal,
  DialogTitle,
} from "../components/ui/dialog";
import { scrollFocusedIntoView } from "./scrollFocusedIntoView";

/** A host name that may break after its dots, but not before the last label. */
export function Host({ name }: { readonly name: string }): JSX.Element {
  return (
    <>
      {name.split(".").map((label, index, labels) => (
        <Fragment key={index}>
          {index > 0 && (
            <>
              .{index < labels.length - 1 && <wbr />}
            </>
          )}
          {label}
        </Fragment>
      ))}
    </>
  );
}

/** A button label that keeps the width of a longer one it can change to. */
export function Label({
  reserve,
  children,
}: {
  readonly reserve: string;
  readonly children: ReactNode;
}): JSX.Element {
  return (
    <span className="ca-label" data-reserve={reserve}>
      {children}
    </span>
  );
}

/**
 * A modal of this section whose text scrolls while the button row stays put.
 * A click outside never closes it.
 */
export function SectionDialog({
  role = "dialog",
  title,
  describedBy,
  onEscape,
  onClose,
  closeDisabled = false,
  initialFocus,
  returnFocus,
  scrollRef,
  footer,
  children,
}: {
  readonly role?: "dialog" | "alertdialog";
  readonly title: ReactNode;
  readonly describedBy?: string | undefined;
  /** Escape, and the close button. */
  readonly onEscape: () => void;
  /** Present: the dialog has a close button. */
  readonly onClose?: (() => void) | undefined;
  readonly closeDisabled?: boolean;
  readonly initialFocus: () => HTMLElement | null;
  readonly returnFocus: () => void;
  readonly scrollRef?: Ref<HTMLDivElement>;
  readonly footer: ReactNode;
  readonly children: ReactNode;
}): JSX.Element {
  const { t } = useLingui();
  const content = useRef<HTMLDivElement>(null);
  const back = useRef(returnFocus);
  useEffect(() => {
    back.current = returnFocus;
  });
  return (
    <Dialog open>
      <DialogPortal>
        <DialogOverlay />
        <div className="ca-place">
          <DialogPrimitive.Content
            ref={content}
            className="connected-apps ca-dialog ca-fixed-foot"
            role={role}
            aria-modal="true"
            aria-describedby={describedBy}
            onOpenAutoFocus={(event): void => {
              event.preventDefault();
              initialFocus()?.focus();
            }}
            onCloseAutoFocus={(event): void => {
              event.preventDefault();
              back.current();
            }}
            onEscapeKeyDown={(event): void => {
              event.preventDefault();
              onEscape();
            }}
            onFocus={scrollFocusedIntoView}
            onInteractOutside={(event): void => {
              event.preventDefault();
            }}
          >
            <div className="ca-body">
              {/* A confirmation has no control inside its text, so the text itself
                  must be reachable to scroll it by keyboard. */}
              <div className="ca-scroll" ref={scrollRef} tabIndex={role === "alertdialog" ? 0 : -1}>
                <DialogTitle className="ca-title">{title}</DialogTitle>
                {children}
              </div>
              <div className="ca-foot">{footer}</div>
            </div>
            {onClose !== undefined && (
              <button
                type="button"
                className="ca-x"
                aria-label={t`Close`}
                aria-disabled={closeDisabled}
                onClick={onClose}
              >
                <X size={16} aria-hidden="true" />
              </button>
            )}
          </DialogPrimitive.Content>
        </div>
      </DialogPortal>
    </Dialog>
  );
}
