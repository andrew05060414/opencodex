/**
 * Inline channel editor expanded under a model route row.
 *
 * Supports pointer drag reordering (via dedicated handle with pointer capture and no sibling
 * shift jitter) plus accessible Up/Down buttons, add/remove target, per-target `lastResort`
 * toggle ("last resort only"), and a collapsible "More settings" panel for low-frequency knobs.
 */
import { useMemo, useRef, useState } from "react";
import { COMBO_EFFORTS, type ComboEffort } from "../../combo-workspace-data";
import { ProviderIcon } from "../../components/provider-workspace/ProviderRail";
import { useT } from "../../i18n/shared";
import { IconArrowDown, IconArrowUp, IconGrip, IconPlus, IconTrash } from "../../icons";
import { formatProviderDisplayName } from "../../provider-icons";
import {
  buildProviderDisplayLabels,
  classifyNoWindowQuotaState,
  comboDraftDirty,
  formatContextTokens,
  formatResetRelative,
  moveArrayItem,
  nextRouteTargetKey,
  pickDisplayQuotaWindows,
  quotaTone,
  resolveTargetContextWindow,
  ROUTE_STRATEGY_HINT_KEYS,
} from "./routes-helpers";
import type {
  RouteComboItem,
  RouteModelRow,
  RouteProviderInfo,
  RouteProviderQuota,
} from "./routes-types";

export function RouteChannelEditor({
  combo,
  providers,
  models,
  quotas,
  saving,
  onSave,
  onDelete,
  onClose,
}: {
  combo: RouteComboItem;
  providers: readonly RouteProviderInfo[];
  models: readonly RouteModelRow[];
  quotas: Readonly<Record<string, RouteProviderQuota>>;
  saving: boolean;
  onSave: (next: RouteComboItem) => Promise<{ ok: boolean; error?: string }>;
  onDelete: (id: string) => Promise<{ ok: boolean; error?: string }>;
  onClose: () => void;
}) {
  const t = useT();
  const [draft, setDraft] = useState<RouteComboItem>(() => ({
    ...combo,
    targets: combo.targets.map(target => ({ ...target })),
  }));
  const [addingOpen, setAddingOpen] = useState(false);
  const [moreOpen, setMoreOpen] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [confirmingDelete, setConfirmingDelete] = useState(false);
  const [dragIndex, setDragIndex] = useState<number | null>(null);
  const [dropIndex, setDropIndex] = useState<number | null>(null);
  const listRef = useRef<HTMLOListElement>(null);
  const dragPointerId = useRef<number | null>(null);

  const providerMap = useMemo(() => new Map(providers.map(p => [p.name, p])), [providers]);
  const providerLabels = useMemo(
    () => buildProviderDisplayLabels(providers.map(p => p.name), id => formatProviderDisplayName(id, t)),
    [providers, t],
  );
  const labelFor = (id: string) => providerLabels[id] ?? formatProviderDisplayName(id, t);
  const enabledProviders = useMemo(
    () => providers.filter(p => !p.disabled).toSorted((a, b) => a.name.localeCompare(b.name)),
    [providers],
  );
  const [newProvider, setNewProvider] = useState(() => enabledProviders[0]?.name ?? "");
  const availableModelsForNewProvider = useMemo(() => {
    const fromCatalog = models.filter(m => m.provider === newProvider && !m.disabled).map(m => m.id);
    if (fromCatalog.length > 0) return [...new Set(fromCatalog)].toSorted();
    const info = providerMap.get(newProvider);
    return [...new Set(info?.models ?? [])].toSorted();
  }, [models, newProvider, providerMap]);
  const [newModel, setNewModel] = useState("");
  const effectiveNewModel = availableModelsForNewProvider.includes(newModel)
    ? newModel
    : (availableModelsForNewProvider[0] ?? "");

  const dirty = useMemo(() => comboDraftDirty(draft, combo), [draft, combo]);

  const moveTarget = (from: number, to: number) => {
    setDraft(prev => ({ ...prev, targets: moveArrayItem(prev.targets, from, to) }));
    setError(null);
  };

  const toggleLastResort = (index: number) => {
    setDraft(prev => ({
      ...prev,
      targets: prev.targets.map((target, idx) => (
        idx === index ? { ...target, lastResort: !target.lastResort } : target
      )),
    }));
    setError(null);
  };

  const removeTarget = (index: number) => {
    setDraft(prev => ({
      ...prev,
      targets: prev.targets.filter((_, idx) => idx !== index),
    }));
    setError(null);
  };

  const addTarget = () => {
    const provider = newProvider.trim();
    const model = effectiveNewModel.trim();
    if (!provider || !model) {
      setError(t("routes.editor.pickModelFirst"));
      return;
    }
    if (draft.targets.some(target => target.provider === provider && target.model === model)) {
      setError(t("routes.editor.duplicateTarget"));
      return;
    }
    setDraft(prev => ({
      ...prev,
      targets: [
        ...prev.targets,
        { provider, model, clientKey: nextRouteTargetKey(), lastResort: false },
      ],
    }));
    setAddingOpen(false);
    setError(null);
  };

  const handleSave = async () => {
    if (draft.targets.length === 0) {
      setError(t("routes.editor.emptyTargets"));
      return;
    }
    setError(null);
    const result = await onSave(draft);
    if (!result.ok) setError(result.error ?? t("routes.saveFailed"));
  };

  const handleDelete = async () => {
    if (!confirmingDelete) {
      setConfirmingDelete(true);
      return;
    }
    setError(null);
    const result = await onDelete(combo.id);
    if (!result.ok) {
      setError(result.error ?? t("routes.deleteFailed"));
      setConfirmingDelete(false);
    }
  };

  const resolveDropIndex = (clientY: number): number => {
    const list = listRef.current;
    if (!list) return 0;
    const rows = Array.from(list.querySelectorAll<HTMLLIElement>(":scope > .routes-channel-row"));
    for (let i = 0; i < rows.length; i++) {
      const rect = rows[i]!.getBoundingClientRect();
      if (clientY < rect.top + rect.height / 2) return i;
    }
    return rows.length;
  };

  const onHandlePointerDown = (index: number, event: React.PointerEvent<HTMLButtonElement>) => {
    if (event.button !== 0 || draft.targets.length < 2) return;
    event.preventDefault();
    dragPointerId.current = event.pointerId;
    event.currentTarget.setPointerCapture(event.pointerId);
    setDragIndex(index);
    setDropIndex(index);
  };

  const onHandlePointerMove = (event: React.PointerEvent<HTMLButtonElement>) => {
    if (dragPointerId.current !== event.pointerId || dragIndex === null) return;
    setDropIndex(resolveDropIndex(event.clientY));
  };

  const finishDrag = (event: React.PointerEvent<HTMLButtonElement>, cancel = false) => {
    if (dragPointerId.current !== event.pointerId) return;
    const from = dragIndex;
    const rawTo = dropIndex;
    dragPointerId.current = null;
    setDragIndex(null);
    setDropIndex(null);
    if (!cancel && from !== null && rawTo !== null) {
      const targetIndex = rawTo > from ? rawTo - 1 : rawTo;
      if (targetIndex !== from) moveTarget(from, targetIndex);
    }
  };

  return (
    <div className="routes-editor" onClick={e => e.stopPropagation()}>
      <ol ref={listRef} className="routes-channel-list">
        {draft.targets.map((target, idx) => {
          const providerInfo = providerMap.get(target.provider);
          const quota = quotas[target.provider];
          const windows = pickDisplayQuotaWindows(quota);
          const primaryWindow = windows[0];
          const tone = quotaTone(primaryWindow?.remainingPercent, primaryWindow?.exhausted);
          const resetRel = formatResetRelative(primaryWindow?.resetsAt);
          const ctxWindow = resolveTargetContextWindow(target.provider, target.model, models, providerMap);
          const isDragging = dragIndex === idx;
          const showDropBefore = dragIndex !== null && dropIndex === idx && dropIndex !== dragIndex && dropIndex !== dragIndex + 1;
          const showDropAfter = dragIndex !== null && idx === draft.targets.length - 1 && dropIndex === draft.targets.length && dragIndex !== draft.targets.length - 1;
          return (
            <li
              key={target.clientKey ?? `${target.provider}/${target.model}-${idx}`}
              className={`routes-channel-row${isDragging ? " dragging" : ""}${showDropBefore ? " drop-before" : ""}${showDropAfter ? " drop-after" : ""}`}
            >
              <span className="routes-channel-index mono text-caption muted">{idx + 1}</span>
              <button
                type="button"
                className="routes-drag-handle"
                aria-label={t("routes.editor.dragHandle", { name: `${target.provider}/${target.model}` })}
                onPointerDown={e => onHandlePointerDown(idx, e)}
                onPointerMove={onHandlePointerMove}
                onPointerUp={e => finishDrag(e, false)}
                onPointerCancel={e => finishDrag(e, true)}
                onKeyDown={e => {
                  if (e.key === "ArrowUp" && idx > 0) {
                    e.preventDefault();
                    moveTarget(idx, idx - 1);
                  } else if (e.key === "ArrowDown" && idx < draft.targets.length - 1) {
                    e.preventDefault();
                    moveTarget(idx, idx + 1);
                  }
                }}
              >
                <IconGrip aria-hidden />
              </button>
              <div className="routes-channel-identity">
                <ProviderIcon
                  name={target.provider}
                  adapter={providerInfo?.adapter}
                  baseUrl={providerInfo?.baseUrl}
                  cls="routes-provider-icon"
                />
                <div className="routes-channel-names">
                  <span className="routes-channel-provider text-control font-medium">
                    {labelFor(target.provider)}
                    {quota && quota.accountCount > 0 && (
                      <span className="muted text-caption"> · {t("routes.accountCount", { count: quota.accountCount })}</span>
                    )}
                  </span>
                  <code className="mono text-caption muted">{target.model}</code>
                </div>
              </div>
              <div className="routes-channel-quota">
                {primaryWindow && primaryWindow.remainingPercent !== undefined ? (
                  <>
                    <div className="routes-quota-bar-track" aria-hidden="true">
                      <span
                        className={`routes-quota-bar-fill tone-${tone}`}
                        style={{ width: `${Math.max(0, Math.min(100, primaryWindow.remainingPercent))}%` }}
                      />
                    </div>
                    <span className={`text-caption mono routes-quota-text tone-${tone}`}>
                      {t("routes.quotaLeft", { label: primaryWindow.label, pct: primaryWindow.remainingPercent })}
                      {resetRel ? ` · ${t("routes.quotaResetIn", { when: resetRel })}` : ""}
                    </span>
                  </>
                ) : (
                  <span className="text-caption muted">
                    {(() => {
                      const state = classifyNoWindowQuotaState(quota, target.metered === true);
                      if (state === "exhausted") return t("routes.quotaExhausted");
                      if (state === "metered") return t("routes.quotaMetered");
                      return t("routes.quotaUnknown");
                    })()}
                  </span>
                )}
              </div>
              <span className="routes-channel-ctx mono text-caption muted" title={t("routes.contextWindow")}>
                {formatContextTokens(ctxWindow)}
              </span>
              <button
                type="button"
                className={`routes-last-resort-btn text-caption${target.lastResort ? " on" : ""}`}
                aria-pressed={target.lastResort === true}
                onClick={() => toggleLastResort(idx)}
                title={t("routes.editor.lastResortHint")}
              >
                {t("routes.editor.lastResort")}
              </button>
              <div className="routes-channel-actions">
                <button
                  type="button"
                  className="btn-icon"
                  disabled={idx === 0}
                  aria-label={t("routes.editor.moveUp")}
                  onClick={() => moveTarget(idx, idx - 1)}
                >
                  <IconArrowUp aria-hidden />
                </button>
                <button
                  type="button"
                  className="btn-icon"
                  disabled={idx === draft.targets.length - 1}
                  aria-label={t("routes.editor.moveDown")}
                  onClick={() => moveTarget(idx, idx + 1)}
                >
                  <IconArrowDown aria-hidden />
                </button>
                <button
                  type="button"
                  className="btn-icon routes-btn-danger"
                  disabled={draft.targets.length <= 1}
                  aria-label={t("routes.editor.removeTarget")}
                  onClick={() => removeTarget(idx)}
                >
                  <IconTrash aria-hidden />
                </button>
              </div>
            </li>
          );
        })}
      </ol>

      {addingOpen && (
        <div className="routes-add-target-row">
          <select
            className="input text-control"
            value={newProvider}
            aria-label={t("routes.editor.providerLabel")}
            onChange={e => { setNewProvider(e.target.value); setNewModel(""); }}
          >
            {enabledProviders.map(p => (
              <option key={p.name} value={p.name}>{labelFor(p.name)}</option>
            ))}
          </select>
          <select
            className="input text-control mono"
            value={effectiveNewModel}
            aria-label={t("routes.editor.modelLabel")}
            onChange={e => setNewModel(e.target.value)}
          >
            {availableModelsForNewProvider.length === 0 ? (
              <option value="">{t("routes.editor.noModels")}</option>
            ) : (
              availableModelsForNewProvider.map(m => <option key={m} value={m}>{m}</option>)
            )}
          </select>
          <button type="button" className="btn btn-sm" onClick={addTarget}>{t("routes.editor.confirmAdd")}</button>
          <button type="button" className="btn btn-ghost btn-sm" onClick={() => setAddingOpen(false)}>{t("common.cancel")}</button>
        </div>
      )}

      <div className="routes-editor-meta">
        <p className="text-caption muted routes-editor-hint">
          {t(ROUTE_STRATEGY_HINT_KEYS[draft.strategy])}
        </p>
        <div className="routes-editor-links">
          <button
            type="button"
            className="link-btn text-control"
            onClick={() => setAddingOpen(v => !v)}
          >
            <IconPlus className="routes-inline-icon" aria-hidden />
            {t("routes.editor.addChannel")}
          </button>
          <button
            type="button"
            className="link-btn text-control"
            aria-expanded={moreOpen}
            onClick={() => setMoreOpen(v => !v)}
          >
            {t("routes.editor.moreSettings")}
          </button>
        </div>
      </div>

      {moreOpen && (
        <div className="routes-more-settings">
          {draft.strategy === "round-robin" && (
            <label className="routes-pref-item">
              <span className="text-label font-medium">{t("routes.editor.stickyLimit")}</span>
              <input
                type="number"
                className="input mono"
                min={1}
                max={100}
                value={draft.stickyLimit}
                onChange={e => setDraft(prev => ({
                  ...prev,
                  stickyLimit: Math.max(1, Math.min(100, Math.round(Number(e.target.value) || 1))),
                }))}
              />
            </label>
          )}
          <label className="routes-pref-item">
            <span className="text-label font-medium">{t("routes.editor.waitForCooldownMs")}</span>
            <input
              type="number"
              className="input mono"
              min={0}
              max={600000}
              step={1000}
              value={draft.waitForCooldownMs ?? 0}
              onChange={e => {
                const n = Math.round(Number(e.target.value) || 0);
                setDraft(prev => ({ ...prev, waitForCooldownMs: n > 0 ? Math.min(600000, n) : 0 }));
              }}
            />
          </label>
          <label className="routes-pref-item">
            <span className="text-label font-medium">{t("routes.editor.defaultEffort")}</span>
            <select
              className="input text-control"
              value={draft.defaultEffort ?? ""}
              onChange={e => setDraft(prev => ({
                ...prev,
                defaultEffort: (e.target.value || null) as ComboEffort | null,
              }))}
            >
              <option value="">{t("routes.editor.effortInherit")}</option>
              {COMBO_EFFORTS.map(eff => <option key={eff} value={eff}>{eff}</option>)}
            </select>
          </label>
          <label className="routes-pref-item">
            <span className="text-label font-medium">{t("routes.editor.cooldownPolicy")}</span>
            <select
              className="input text-control"
              value={draft.cooldownWaitPolicy ?? ""}
              onChange={e => setDraft(prev => ({
                ...prev,
                cooldownWaitPolicy: e.target.value === "before-last-resort" ? "before-last-resort" : null,
              }))}
            >
              <option value="">{t("routes.editor.cooldownPolicyDefault")}</option>
              <option value="before-last-resort">{t("routes.editor.cooldownPolicyBeforeLastResort")}</option>
            </select>
          </label>
        </div>
      )}

      {error && <p className="routes-editor-error text-caption" role="alert">{error}</p>}

      <div className="routes-editor-footer">
        <div className="routes-editor-footer-left">
          <button
            type="button"
            className={`btn btn-ghost btn-sm routes-btn-danger${confirmingDelete ? " armed" : ""}`}
            disabled={saving}
            onClick={() => { void handleDelete(); }}
          >
            {confirmingDelete ? t("routes.editor.confirmDelete") : t("routes.editor.deleteRoute")}
          </button>
          {dirty && <span className="routes-unsaved-badge text-caption">{t("routes.editor.unsaved")}</span>}
        </div>
        <div className="routes-editor-footer-right">
          <button type="button" className="btn btn-ghost btn-sm" disabled={saving} onClick={onClose}>
            {t("common.cancel")}
          </button>
          <button type="button" className="btn btn-sm" disabled={saving || !dirty} onClick={() => { void handleSave(); }}>
            {saving ? t("routes.saving") : t("common.save")}
          </button>
        </div>
      </div>
    </div>
  );
}
