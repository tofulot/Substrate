import { useCallback, useLayoutEffect, useRef } from "react";

/**
 * Return keyboard focus to whatever opened a controlled dialog.
 *
 * Radix restores focus only to a Dialog.Trigger. Settings and approval
 * dialogs open from other controls and shortcuts, so this records the focused
 * element as the dialog opens and focuses it again on close. When that
 * element is gone or disabled, it focuses `fallback` instead.
 *
 * Pass the returned handler as Dialog.Content's onCloseAutoFocus. Call its
 * `forget()` when the action taken will remove the opener, so focus goes
 * straight to the fallback.
 */
export function useReturnFocus(
  open: boolean,
  fallback?: () => HTMLElement | null | undefined,
) {
  const opener = useRef<HTMLElement | null>(null);
  // Layout effects run before Radix moves focus into the dialog.
  useLayoutEffect(() => {
    if (open) {
      const active = document.activeElement;
      opener.current =
        active instanceof HTMLElement && active !== document.body
          ? active
          : null;
    }
  }, [open]);
  const restore = useCallback(
    (event: Event) => {
      event.preventDefault();
      const target = opener.current;
      opener.current = null;
      if (target?.isConnected && !target.matches(":disabled")) {
        target.focus();
        if (document.activeElement === target) return;
      }
      fallback?.()?.focus();
    },
    [fallback],
  );
  return Object.assign(restore, {
    forget: () => {
      opener.current = null;
    },
  });
}
