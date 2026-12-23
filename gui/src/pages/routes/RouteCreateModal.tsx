/**
 * Minimal modal to create a new model route (`combo/<id>`) from the Routes cockpit page.
 */
import { useEffect, useMemo, useRef, useState } from "react";
import { COMBO_STRATEGIES, isValidComboId } from "../../combo-workspace-data";
import { useT } from "../../i18n/shared";
import { IconX } from "../../icons";
import { formatProviderDisplayName } from "../../provider-icons";
import { nextRouteTargetKey, ROUTE_STRATEGY_LABEL_KEYS } from "./routes-helpers";
import type {
  RouteComboItem,
  RouteComboStrategy,
  RouteModelRow,
  RouteProviderInfo,
} from "./routes-types";

export function RouteCreateModal({
  existingIds,
  providers,
  models,
  onCreate,
  onClose,
}: {
  existingIds: ReadonlySet<string>;
  providers: readonly RouteProviderInfo[];
  models: readonly RouteModelRow[];
  onCreate: (item: RouteComboItem) => Promise<{ ok: boolean; error?: string }>;
  onClose: () => void;
}) {
  const t = useT();
  const dialogRef = useRef<HTMLDialogElement>(null);
  const enabledProviders = useMemo(
    () => providers.filter(p => !p.disabled).toSorted((a, b) => a.name.localeCompare(b.name)),
    [providers],
  );
  const [id, setId] = useState("");
  const [strategy, setStrategy] = useState<RouteComboStrategy>("failover");
  const [provider, setProvider] = useState(() => enabledProviders[0]?.name ?? "");
  const availableModels = useMemo(() => {
    const fromCatalog = models.filter(m => m.provider === provider && !m.disabled).map(m => m.id);
    if (fromCatalog.length > 0) return [...new Set(fromCatalog)].toSorted();
    return [...new Set(enabledProviders.find(p => p.name === provider)?.models ?? [])].toSorted();
  }, [models, provider, enabledProviders]);
  const [model, setModel] = useState("");
  const effectiveModel = availableModels.includes(model) ? model : (availableModels[0] ?? "");
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
  }, []);

  const handleCreate = async () => {
    const trimmed = id.trim();
    if (!isValidComboId(trimmed)) {
      setError(t("routes.create.invalidId"));
      return;
    }
    const normalized = trimmed.toLowerCase();
    if ([...existingIds].some(existing => existing.trim().toLowerCase() === normalized)) {
      setError(t("routes.create.duplicateId"));
      return;
    }
    if (!provider || !effectiveModel) {
      setError(t("routes.editor.pickModelFirst"));
      return;
    }
    setSaving(true);
    setError(null);
    const result = await onCreate({
      id: trimmed,
      model: `combo/${trimmed}`,
      alias: null,
      nativeAlias: false,
      displayName: null,
      strategy,
      stickyLimit: 1,
      defaultEffort: null,
      imageInput: "auto",
      reasoningEffortMode: "strict",
      targets: [{ provider, model: effectiveModel, lastResort: false, clientKey: nextRouteTargetKey() }],
    });
    setSaving(false);
    if (result.ok) onClose();
    else setError(result.error ?? t("routes.saveFailed"));
  };

  return (
    <dialog
      ref={dialogRef}
      className="routes-modal routes-modal-narrow"
      aria-labelledby="routes-create-title"
      onCancel={e => { e.preventDefault(); onClose(); }}
      onClick={e => { if (e.target === e.currentTarget) onClose(); }}
    >
      <div className="routes-modal-head">
        <h3 id="routes-create-title" className="text-subtitle font-semibold">{t("routes.create.title")}</h3>
        <button type="button" className="btn-icon" aria-label={t("common.close")} onClick={onClose}>
          <IconX aria-hidden />
        </button>
      </div>

      <div className="routes-create-form">
        <label className="routes-pref-item">
          <span className="text-label font-medium">{t("routes.create.idLabel")}</span>
          <input
            type="text"
            className="input mono"
            placeholder="claude-opus-5-5"
            value={id}
            onChange={e => { setId(e.target.value); setError(null); }}
          />
          <span className="text-micro muted">{t("routes.create.idHint")}</span>
        </label>
        <label className="routes-pref-item">
          <span className="text-label font-medium">{t("routes.create.strategyLabel")}</span>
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
        <label className="routes-pref-item">
          <span className="text-label font-medium">{t("routes.editor.providerLabel")}</span>
          <select
            className="input text-control"
            value={provider}
            onChange={e => { setProvider(e.target.value); setModel(""); }}
          >
            {enabledProviders.map(p => (
              <option key={p.name} value={p.name}>{formatProviderDisplayName(p.name, t)}</option>
            ))}
          </select>
        </label>
        <label className="routes-pref-item">
          <span className="text-label font-medium">{t("routes.editor.modelLabel")}</span>
          <select
            className="input text-control mono"
            value={effectiveModel}
            onChange={e => setModel(e.target.value)}
          >
            {availableModels.length === 0 ? (
              <option value="">{t("routes.editor.noModels")}</option>
            ) : (
              availableModels.map(m => <option key={m} value={m}>{m}</option>)
            )}
          </select>
        </label>
      </div>

      {error && <p className="routes-editor-error text-caption" role="alert">{error}</p>}

      <div className="routes-modal-foot">
        <button type="button" className="btn btn-ghost btn-sm" disabled={saving} onClick={onClose}>
          {t("common.cancel")}
        </button>
        <button type="button" className="btn btn-sm" disabled={saving} onClick={() => { void handleCreate(); }}>
          {saving ? t("routes.saving") : t("routes.create.submit")}
        </button>
      </div>
    </dialog>
  );
}
