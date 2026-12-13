import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { MoreVertical } from "lucide-react";

export interface RowAction {
  label: string;
  icon: ReactNode;
  /** Drawn in the danger colour: the action destroys something. */
  danger?: boolean;
  /** Receives the menu's button, so a dialog can give focus back to it. */
  onSelect: (trigger: HTMLButtonElement | null) => void;
}

/** Room kept between the menu and the window's edge. */
const EDGE = 8;
const GAP = 6;

/**
 * The three-dot button at the end of a table row, and the menu it opens.
 *
 * The menu is drawn in a portal with fixed positioning. Inside the table it
 * would be clipped by the table's horizontal scroll container at the narrow
 * window sizes; at the body it is placed from the button's own rectangle,
 * flipped above the button when there is no room below, and held inside the
 * window on every side.
 *
 * Keyboard: Enter, Space or ArrowDown opens it on the first item, ArrowUp on
 * the last; arrows and Home/End move; Escape closes and returns focus to the
 * button; Tab closes it and returns focus to the button. A click outside
 * closes it. Clicks inside do
 * not reach the row (React carries portal events up the component tree).
 */
export function RowActions({ label, actions }: { label: string; actions: RowAction[] }) {
  const [open, setOpen] = useState(false);
  const [place, setPlace] = useState<{ top: number; left: number } | null>(null);
  const button = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  const items = useRef<(HTMLButtonElement | null)[]>([]);
  const startAt = useRef<"first" | "last">("first");
  const menuId = useId();

  const close = useCallback((refocus: boolean) => {
    setOpen(false);
    setPlace(null);
    if (refocus) button.current?.focus();
  }, []);

  // Placed before paint, from the menu's measured size, so it never flashes
  // at the wrong spot or off-screen.
  useLayoutEffect(() => {
    if (!open || !button.current || !menu.current) return;
    const anchor = button.current.getBoundingClientRect();
    const { offsetWidth: width, offsetHeight: height } = menu.current;
    const viewWidth = window.innerWidth;
    const viewHeight = window.innerHeight;
    const left = Math.max(EDGE, Math.min(anchor.right - width, viewWidth - width - EDGE));
    let top = anchor.bottom + GAP;
    if (top + height > viewHeight - EDGE && anchor.top - GAP - height >= EDGE) {
      top = anchor.top - GAP - height;
    }
    top = Math.max(EDGE, Math.min(top, viewHeight - height - EDGE));
    setPlace({ top, left });
  }, [open]);

  useEffect(() => {
    if (!open || !place) return;
    const index = startAt.current === "last" ? actions.length - 1 : 0;
    items.current[index]?.focus();
  }, [open, place, actions.length]);

  useEffect(() => {
    if (!open) return;
    const outside = (event: PointerEvent) => {
      const target = event.target as Node;
      if (menu.current?.contains(target) || button.current?.contains(target)) return;
      close(false);
    };
    // The menu is anchored to where the button was; once the page moves under
    // it, the honest thing is to close rather than float somewhere stale.
    const moved = () => close(false);
    document.addEventListener("pointerdown", outside, true);
    window.addEventListener("resize", moved);
    window.addEventListener("scroll", moved, true);
    return () => {
      document.removeEventListener("pointerdown", outside, true);
      window.removeEventListener("resize", moved);
      window.removeEventListener("scroll", moved, true);
    };
  }, [open, close]);

  function openAt(where: "first" | "last") {
    startAt.current = where;
    setOpen(true);
  }

  function onButtonKey(event: KeyboardEvent<HTMLButtonElement>) {
    // Enter and Space are the button's own click, which opens on the first
    // item; handling them here too would let the key's release land on it.
    if (event.key === "ArrowDown") {
      event.preventDefault();
      event.stopPropagation();
      openAt("first");
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      event.stopPropagation();
      openAt("last");
    }
  }

  function onMenuKey(event: KeyboardEvent<HTMLDivElement>) {
    const list = items.current.filter((item): item is HTMLButtonElement => item !== null);
    const at = list.indexOf(document.activeElement as HTMLButtonElement);
    const move = (to: number) => {
      event.preventDefault();
      list[(to + list.length) % list.length]?.focus();
    };
    switch (event.key) {
      case "ArrowDown":
        return move(at + 1);
      case "ArrowUp":
        return move(at - 1);
      case "Home":
        return move(0);
      case "End":
        return move(list.length - 1);
      case "Escape":
        event.preventDefault();
        event.stopPropagation();
        return close(true);
      case "Tab":
        // The menu sits at the end of the document, so letting Tab run would
        // send focus out of the page; back to the button instead.
        event.preventDefault();
        close(true);
        return;
      default:
        return;
    }
  }

  return (
    <>
      <button
        ref={button}
        type="button"
        className="btn btn--ghost row-actions__button"
        aria-label={label}
        aria-haspopup="menu"
        aria-expanded={open}
        aria-controls={open ? menuId : undefined}
        onClick={(event) => {
          event.stopPropagation();
          if (open) close(false);
          else openAt("first");
        }}
        onKeyDown={onButtonKey}
      >
        <MoreVertical size={18} aria-hidden="true" />
      </button>
      {open &&
        createPortal(
          <div
            ref={menu}
            id={menuId}
            role="menu"
            aria-label={label}
            className="row-menu"
            style={place ? { top: place.top, left: place.left } : { top: 0, left: 0, visibility: "hidden" }}
            onKeyDown={onMenuKey}
            onClick={(event) => event.stopPropagation()}
          >
            {actions.map((action, index) => (
              <button
                key={action.label}
                ref={(element) => {
                  items.current[index] = element;
                }}
                type="button"
                role="menuitem"
                tabIndex={-1}
                className={`row-menu__item${action.danger ? " row-menu__item--danger" : ""}`}
                onClick={() => {
                  const trigger = button.current;
                  close(false);
                  action.onSelect(trigger);
                }}
              >
                <span className="row-menu__icon" aria-hidden="true">
                  {action.icon}
                </span>
                {action.label}
              </button>
            ))}
          </div>,
          document.body,
        )}
    </>
  );
}
