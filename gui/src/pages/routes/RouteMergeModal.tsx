/**
 * Modal that groups identical bare model ids offered by 2+ enabled providers and creates
 * combos for the checked entries using `PUT /api/combos`.
 */
import { useEffect, useMemo, useRef, useState } from "react";
import { COMBO_STRATEGIES } from "../../combo-workspace-data";
import { ProviderIcon } from "../../components/provider-workspace/ProviderRail";
import { useT } from "../../i18n/shared";
import { IconX } from "../../icons";
import { formatProviderDisplayName } from "../../provider-icons";
import {
  buildProviderDisplayLabels,
  defaultMergeSelectionKeys,
  findDuplicateBatchComboIds,
  formatContextTokens,
  nextRouteTargetKey,
  ROUTE_STRATEGY_LABEL_KEYS,
} from "./routes-helpers";
import type {
  RouteComboItem,
  RouteComboStrategy,
  RouteProviderInfo,
  SameNameCandidate,
} from "./routes-types";

export interface BatchCreateResult {
  created: number;
  createdIds?: string[];
  conflictIds?: string[];
  failed: Array<{ id: string; error: string }>;
}

export function RouteMergeModal({
  candidates,
  providers,
  existingIds,
  onCreate,
  onClose,
}: {
  candidates: readonly SameNameCandidate[];
  providers: readonly RouteProviderInfo[];
  existingIds?: ReadonlySet<string>;
  onCreate: (items: RouteComboItem[]) => Promise<BatchCreateResult>;
  onClose: () => void;
}) {
  const t = useT();
  const dialogRef = useRef<HTMLDialogElement>(null);
  const providerMap = useMemo(() => new Map(providers.map(p => [p.name, p])), [providers]);
  const providerLabels = useMemo(
    () => buildProviderDisplayLabels(providers.map(p => p.name), id => formatProviderDisplayName(id, t)),
    [providers, t],
  );
  const labelFor = (id: string) => providerLabels[id] ?? formatProviderDisplayName(id, t);
  const existingIdSet = useMemo(() => {
    const set = new Set<string>();
    if (existingIds) {
      for (const id of existingIds) set.add(id.trim().toLowerCase());
    }
    for (const c of candidates) {
      if (c.alreadyExists) set.add(c.suggestedComboId.trim().toLowerCase());
    }
    return set;
  }, [candidates, existingIds]);
  const [succeededComboIds, setSucceededComboIds] = useState<ReadonlySet<string>>(() => new Set());
  const [conflictedComboIds, setConflictedComboIds] = useState<ReadonlySet<string>>(() => new Set());
  const [selected, setSelected] = useState<ReadonlySet<string>>(() => (
    new Set(defaultMergeSelectionKeys(candidates, existingIdSet))
  ));
  const [strategy, setStrategy] = useState<RouteComboStrategy>("failover");
  const [submitting, setSubmitting] = useState(false);
  const [validationError, setValidationError] = useState<string | null>(null);
  const [result, setResult] = useState<BatchCreateResult | null>(null);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
  }, []);

  const isLocked = (cand: SameNameCandidate): boolean => {
    const idKey = cand.suggestedComboId.trim().toLowerCase();
    return cand.alreadyExists
      || existingIdSet.has(idKey)
      || succeededComboIds.has(idKey)
      || conflictedComboIds.has(idKey);
  };

  const chosenCandidates = useMemo(
    () => candidates.filter(c => {
      const idKey = c.suggestedComboId.trim().toLowerCase();
      const locked = c.alreadyExists
        || existingIdSet.has(idKey)
        || succeededComboIds.has(idKey)
        || conflictedComboIds.has(idKey);
      return selected.has(c.modelId) && !locked;
    }),
    [candidates, selected, existingIdSet, succeededComboIds, conflictedComboIds],
  );
  const duplicateBatchIds = useMemo(
    () => findDuplicateBatchComboIds(chosenCandidates),
    [chosenCandidates],
  );
  const duplicateBatchIdSet = useMemo(
    () => new Set(duplicateBatchIds.map(id => id.toLowerCase())),
    [duplicateBatchIds],
  );

  const toggle = (cand: SameNameCandidate) => {
    if (isLocked(cand)) return;
    setValidationError(null);
    setSelected(prev => {
      const next = new Set(prev);
      if (next.has(cand.modelId)) next.delete(cand.modelId);
      else next.add(cand.modelId);
      return next;
    });
  };

  const handleSubmit = async () => {
    if (chosenCandidates.length === 0 || submitting) return;
    if (duplicateBatchIds.length > 0) {
      setValidationError(t("routes.merge.duplicateIdsError", { ids: duplicateBatchIds.join(", ") }));
      return;
    }
    setValidationError(null);
    setSubmitting(true);
    const items: RouteComboItem[] = chosenCandidates.map(c => ({
      id: c.suggestedComboId,
      model: `combo/${c.suggestedComboId}`,
      alias: null,
      nativeAlias: false,
      displayName: null,
      strategy,
      stickyLimit: 1,
      defaultEffort: null,
      imageInput: "auto",
      reasoningEffortMode: "strict",
      targets: c.providers.map(p => ({
        provider: p.provider,
        model: p.model,
        lastResort: false,
        clientKey: nextRouteTargetKey(),
      })),
    }));
    const outcome = await onCreate(items);
    const failedIds = new Set(outcome.failed.map(f => f.id.trim().toLowerCase()));
    const createdIdsThisRound = outcome.createdIds
      ? new Set(outcome.createdIds.map(id => id.trim().toLowerCase()))
      : new Set(items.map(item => item.id.trim().toLowerCase()).filter(id => !failedIds.has(id)));
    const conflictIdsThisRound = new Set(
      (outcome.conflictIds ?? []).map(id => id.trim().toLowerCase()),
    );
    if (createdIdsThisRound.size > 0) {
      setSucceededComboIds(prev => {
        const next = new Set(prev);
        for (const id of createdIdsThisRound) next.add(id);
        return next;
      });
    }
    if (conflictIdsThisRound.size > 0) {
      setConflictedComboIds(prev => {
        const next = new Set(prev);
        for (const id of conflictIdsThisRound) next.add(id);
        return next;
      });
    }
    if (createdIdsThisRound.size > 0 || conflictIdsThisRound.size > 0) {
      setSelected(prev => {
        const next = new Set(prev);
        for (const c of chosenCandidates) {
          const key = c.suggestedComboId.trim().toLowerCase();
          if (createdIdsThisRound.has(key) || conflictIdsThisRound.has(key)) {
            next.delete(c.modelId);
          }
        }
        return next;
      });
    }
    setResult(outcome);
    setSubmitting(false);
    if (outcome.failed.length === 0) onClose();
  };

  const excludedAll = useMemo(() => {
    const merged = new Set(existingIdSet);
    for (const id of succeededComboIds) merged.add(id);
    for (const id of conflictedComboIds) merged.add(id);
    return merged;
  }, [existingIdSet, succeededComboIds, conflictedComboIds]);
  const selectableKeys = useMemo(
    () => defaultMergeSelectionKeys(candidates, excludedAll),
    [candidates, excludedAll],
  );
  const selectableCount = selectableKeys.length;

  return (
    <dialog
      ref={dialogRef}
      className="routes-modal"
      aria-labelledby="routes-merge-title"
      onCancel={e => { e.preventDefault(); onClose(); }}
      onClick={e => { if (e.target === e.currentTarget) onClose(); }}
    >
      <div className="routes-modal-head">
        <div>
          <h3 id="routes-merge-title" className="text-subtitle font-semibold">{t("routes.merge.title")}</h3>
          <p className="text-caption muted">{t("routes.merge.sub")}</p>
        </div>
        <button type="button" className="btn-icon" aria-label={t("common.close")} onClick={onClose}>
          <IconX aria-hidden />
        </button>
      </div>

      {candidates.length === 0 ? (
        <p className="text-control muted routes-modal-empty">{t("routes.merge.empty")}</p>
      ) : (
        <>
          <div className="routes-merge-toolbar">
            <label className="routes-merge-strategy text-caption">
              <span className="muted">{t("routes.merge.strategy")}</span>
              <select
                className="input text-control"
                value={strategy}
                onChange={e => setStrategy(e.target.value as RouteComboStrategy)}
              >
                {COMBO_STRATEGIES.map(s => (
                  <option key={s} value={s}>{t(ROUTE_STRATEGY_LABEL_KEYS[s])}</option>
                ))}
              </select>
            </label>
            <div className="routes-merge-bulk">
              <button
                type="button"
                className="link-btn text-caption"
                onClick={() => {
                  setValidationError(null);
                  setSelected(new Set(selectableKeys));
                }}
              >
                {t("routes.merge.selectNew", { count: selectableCount })}
              </button>
              <button
                type="button"
                className="link-btn text-caption"
                onClick={() => {
                  setValidationError(null);
                  setSelected(new Set());
                }}
              >
                {t("routes.merge.clearAll")}
              </button>
            </div>
          </div>

          <ul className="routes-merge-list">
            {candidates.map(cand => {
              const idKey = cand.suggestedComboId.trim().toLowerCase();
              const alreadyCreatedNow = succeededComboIds.has(idKey);
              const locked = isLocked(cand);
              const checked = !locked && selected.has(cand.modelId);
              const hasConflict = checked && duplicateBatchIdSet.has(idKey);
              return (
                <li
                  key={cand.modelId}
                  className={`routes-merge-item${locked ? " exists" : ""}${hasConflict ? " conflict" : ""}`}
                >
                  <label className="routes-merge-label">
                    <input
                      type="checkbox"
                      checked={checked}
                      disabled={submitting || locked}
                      onChange={() => toggle(cand)}
                    />
                    <div className="routes-merge-body">
                      <div className="routes-merge-top">
                        <span className="mono text-control font-medium">{cand.modelId}</span>
                        <code className="mono text-micro muted">combo/{cand.suggestedComboId}</code>
                        {alreadyCreatedNow ? (
                          <span className="routes-status-pill text-micro">{t("routes.merge.createdBadge")}</span>
                        ) : locked ? (
                          <span className="routes-status-pill text-micro">{t("routes.merge.exists")}</span>
                        ) : null}
                        {hasConflict && (
                          <span className="routes-status-pill text-micro">{t("routes.merge.duplicateIdBadge")}</span>
                        )}
                      </div>
                      <div className="routes-merge-providers text-caption muted">
                        {cand.providers.map((p, idx) => {
                          const info = providerMap.get(p.provider);
                          return (
                            <span key={p.provider} className="routes-merge-provider-chip">
                              {idx > 0 && <span className="routes-chain-sep" aria-hidden="true">·</span>}
                              <ProviderIcon
                                name={p.provider}
                                adapter={info?.adapter}
                                baseUrl={info?.baseUrl}
                                cls="routes-provider-icon-xs"
                              />
                              <span>{labelFor(p.provider)}</span>
                              {p.contextWindow && (
                                <span className="mono">({formatContextTokens(p.contextWindow)})</span>
                              )}
                            </span>
                          );
                        })}
                      </div>
                    </div>
                  </label>
                </li>
              );
            })}
          </ul>
        </>
      )}

      {(duplicateBatchIds.length > 0 || validationError) && (
        <div className="routes-editor-error text-caption" role="alert">
          {validationError ?? t("routes.merge.duplicateIdsError", { ids: duplicateBatchIds.join(", ") })}
        </div>
      )}

      {result && result.failed.length > 0 && (
        <div className="routes-editor-error text-caption" role="alert">
          {t("routes.merge.partialError", {
            created: result.created,
            failed: result.failed.length,
          })}
          {" "}
          {result.failed.map(f => `${f.id}: ${f.error}`).join("; ")}
        </div>
      )}

      <div className="routes-modal-foot">
        <button type="button" className="btn btn-ghost btn-sm" disabled={submitting} onClick={onClose}>
          {t("common.cancel")}
        </button>
        <button
          type="button"
          className="btn btn-sm"
          disabled={submitting || chosenCandidates.length === 0 || duplicateBatchIds.length > 0}
          onClick={() => { void handleSubmit(); }}
        >
          {submitting
            ? t("routes.saving")
            : t("routes.merge.create", { count: chosenCandidates.length })}
        </button>
      </div>
    </dialog>
  );
}
