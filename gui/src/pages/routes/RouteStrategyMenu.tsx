/**
 * Inline strategy selector for a route row.
 *
 * Uses a portaled listbox anchored to its trigger with viewport flip so dropdowns inside
 * scrollable lists are never clipped, plus full keyboard navigation (ArrowUp/Down/Home/End/Escape).
 */
import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type CSSProperties, type KeyboardEvent } from "react";
import { createPortal } from "react-dom";
import { COMBO_STRATEGIES } from "../../combo-workspace-data";
import { useT } from "../../i18n/shared";
import { IconCheck, IconChevron } from "../../icons";
import { computeSelectMenuStyle } from "../../select-position";
import { ROUTE_STRATEGY_HINT_KEYS, ROUTE_STRATEGY_LABEL_KEYS } from "./routes-helpers";
import type { RouteComboStrategy } from "./routes-types";

export function RouteStrategyMenu({
  value,
  disabled,
  onSelect,
  label,
}: {
  value: RouteComboStrategy;
  disabled?: boolean;
  onSelect: (strategy: RouteComboStrategy) => void;
  label: string;
}) {
  const t = useT();
  const listId = useId();
  const [open, setOpen] = useState(false);
  const [activeIndex, setActiveIndex] = useState(() => Math.max(0, COMBO_STRATEGIES.indexOf(value)));
  const [menuStyle, setMenuStyle] = useState<CSSProperties | undefined>();
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);

  const close = useCallback((restoreFocus = false) => {
    setOpen(false);
    if (restoreFocus) triggerRef.current?.focus();
  }, []);

  useLayoutEffect(() => {
    if (!open || !triggerRef.current) return;
    const update = () => {
      if (!triggerRef.current) return;
      const rect = triggerRef.current.getBoundingClientRect();
      const computed = computeSelectMenuStyle(rect, { align: "right", menuHeight: 280 });
      const spaceBelow = window.innerHeight - rect.bottom - 12;
      const spaceAbove = rect.top - 12;
      const maxH = Math.max(220, Math.min(440, computed.bottom !== undefined ? spaceAbove : spaceBelow));
      setMenuStyle({ ...computed, minWidth: 290, maxHeight: maxH });
    };
    update();
    window.addEventListener("resize", update);
    window.addEventListener("scroll", update, true);
    return () => {
      window.removeEventListener("resize", update);
      window.removeEventListener("scroll", update, true);
    };
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as Node | null;
      if (triggerRef.current?.contains(target) || menuRef.current?.contains(target)) return;
      close(false);
    };
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        close(true);
      }
    };
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [open, close]);

  const handleSelect = (strategy: RouteComboStrategy) => {
    close(true);
    if (strategy !== value) onSelect(strategy);
  };

  const handleTriggerKeyDown = (event: KeyboardEvent<HTMLButtonElement>) => {
    if (disabled) return;
    if (event.key === "ArrowDown" || event.key === "ArrowUp" || event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      setActiveIndex(Math.max(0, COMBO_STRATEGIES.indexOf(value)));
      setOpen(prev => !prev);
    }
  };

  const handleMenuKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.key === "ArrowDown") {
      event.preventDefault();
      setActiveIndex(idx => (idx + 1) % COMBO_STRATEGIES.length);
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      setActiveIndex(idx => (idx - 1 + COMBO_STRATEGIES.length) % COMBO_STRATEGIES.length);
    } else if (event.key === "Home") {
      event.preventDefault();
      setActiveIndex(0);
    } else if (event.key === "End") {
      event.preventDefault();
      setActiveIndex(COMBO_STRATEGIES.length - 1);
    } else if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      const chosen = COMBO_STRATEGIES[activeIndex];
      if (chosen) handleSelect(chosen);
    }
  };

  return (
    <div className="routes-strategy-control" onClick={e => e.stopPropagation()}>
      <button
        ref={triggerRef}
        type="button"
        className="routes-strategy-trigger text-control"
        disabled={disabled}
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-controls={open ? listId : undefined}
        aria-label={label}
        onClick={() => {
          setActiveIndex(Math.max(0, COMBO_STRATEGIES.indexOf(value)));
          setOpen(prev => !prev);
        }}
        onKeyDown={handleTriggerKeyDown}
      >
        <span>{t(ROUTE_STRATEGY_LABEL_KEYS[value])}</span>
        <IconChevron className={`routes-strategy-chevron${open ? " open" : ""}`} aria-hidden />
      </button>
      {open && createPortal(
        <div
          ref={menuRef}
          id={listId}
          role="listbox"
          tabIndex={-1}
          aria-label={label}
          className="routes-strategy-menu"
          style={menuStyle}
          onKeyDown={handleMenuKeyDown}
        >
          {COMBO_STRATEGIES.map((strategy, idx) => {
            const selected = strategy === value;
            const active = idx === activeIndex;
            return (
              <button
                key={strategy}
                type="button"
                role="option"
                aria-selected={selected}
                className={`routes-strategy-option${selected ? " selected" : ""}${active ? " active" : ""}`}
                onMouseEnter={() => setActiveIndex(idx)}
                onClick={() => handleSelect(strategy)}
              >
                <span className="routes-strategy-option-head">
                  <span className="routes-strategy-option-title">{t(ROUTE_STRATEGY_LABEL_KEYS[strategy])}</span>
                  {selected && <IconCheck className="routes-strategy-option-check" aria-hidden />}
                </span>
                <span className="routes-strategy-option-hint text-caption muted">
                  {t(ROUTE_STRATEGY_HINT_KEYS[strategy])}
                </span>
              </button>
            );
          })}
        </div>,
        document.body,
      )}
    </div>
  );
}
