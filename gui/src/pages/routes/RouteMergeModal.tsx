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

export function RouteMergeModal({
  candidates,
  providers,
  onCreate,
  onClose,
}: {
  candidates: readonly SameNameCandidate[];
  providers: readonly RouteProviderInfo[];
  onCreate: (items: RouteComboItem[]) => Promise<{ created: number; failed: Array<{ id: string; error: string }> }>;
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
  const [selected, setSelected] = useState<ReadonlySet<string>>(() => (
    new Set(candidates.filter(c => !c.alreadyExists).map(c => c.suggestedComboId))
  ));
  const [strategy, setStrategy] = useState<RouteComboStrategy>("failover");
  const [submitting, setSubmitting] = useState(false);
  const [result, setResult] = useState<{ created: number; failed: Array<{ id: string; error: string }> } | null>(null);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
  }, []);

  const toggle = (id: string) => {
    setSelected(prev => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const handleSubmit = async () => {
    const chosen = candidates.filter(c => selected.has(c.suggestedComboId));
    if (chosen.length === 0 || submitting) return;
    setSubmitting(true);
    const items: RouteComboItem[] = chosen.map(c => ({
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
    setResult(outcome);
    setSubmitting(false);
    if (outcome.failed.length === 0) onClose();
  };

  const selectableCount = candidates.filter(c => !c.alreadyExists).length;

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
                onClick={() => setSelected(new Set(candidates.filter(c => !c.alreadyExists).map(c => c.suggestedComboId)))}
              >
                {t("routes.merge.selectNew", { count: selectableCount })}
              </button>
              <button
                type="button"
                className="link-btn text-caption"
                onClick={() => setSelected(new Set())}
              >
                {t("routes.merge.clearAll")}
              </button>
            </div>
          </div>

          <ul className="routes-merge-list">
            {candidates.map(cand => {
              const checked = selected.has(cand.suggestedComboId);
              return (
                <li key={cand.suggestedComboId} className={`routes-merge-item${cand.alreadyExists ? " exists" : ""}`}>
                  <label className="routes-merge-label">
                    <input
                      type="checkbox"
                      checked={checked}
                      disabled={submitting}
                      onChange={() => toggle(cand.suggestedComboId)}
                    />
                    <div className="routes-merge-body">
                      <div className="routes-merge-top">
                        <span className="mono text-control font-medium">{cand.modelId}</span>
                        <code className="mono text-micro muted">combo/{cand.suggestedComboId}</code>
                        {cand.alreadyExists && (
                          <span className="routes-status-pill text-micro">{t("routes.merge.exists")}</span>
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
          disabled={submitting || selected.size === 0}
          onClick={() => { void handleSubmit(); }}
        >
          {submitting
            ? t("routes.saving")
            : t("routes.merge.create", { count: selected.size })}
        </button>
      </div>
    </dialog>
  );
}
