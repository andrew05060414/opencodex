/**
 * One model route row matching design d1: stacked provider icons, display name + route id,
 * target chain line, per-provider quota summary line, context window badge, inline strategy
 * menu, edit trigger, and master enable/disable switch.
 */
import { useMemo } from "react";
import { ProviderIcon } from "../../components/provider-workspace/ProviderRail";
import { useT } from "../../i18n/shared";
import { formatProviderDisplayName } from "../../provider-icons";
import { Switch } from "../../ui";
import { RouteChannelEditor } from "./RouteChannelEditor";
import { RouteStrategyMenu } from "./RouteStrategyMenu";
import {
  buildProviderDisplayLabels,
  classifyNoWindowQuotaState,
  formatComboDisplayName,
  formatContextTokens,
  pickDisplayQuotaWindows,
  quotaTone,
  resolveComboContextSummary,
} from "./routes-helpers";
import type {
  RouteComboItem,
  RouteComboStrategy,
  RouteModelRow,
  RouteProviderInfo,
  RouteProviderQuota,
} from "./routes-types";

export function RouteModelRow({
  combo,
  catalogEntry,
  providers,
  models,
  quotas,
  expanded,
  saving,
  toggling,
  onToggleExpand,
  onChangeStrategy,
  onToggleEnabled,
  onSaveCombo,
  onDeleteCombo,
}: {
  combo: RouteComboItem;
  catalogEntry?: { inCatalog: boolean; disabled: boolean; contextWindow?: number; displayName?: string };
  providers: readonly RouteProviderInfo[];
  models: readonly RouteModelRow[];
  quotas: Readonly<Record<string, RouteProviderQuota>>;
  expanded: boolean;
  saving: boolean;
  toggling: boolean;
  onToggleExpand: () => void;
  onChangeStrategy: (strategy: RouteComboStrategy) => void;
  onToggleEnabled: (enabled: boolean) => void;
  onSaveCombo: (next: RouteComboItem) => Promise<{ ok: boolean; error?: string }>;
  onDeleteCombo: (id: string) => Promise<{ ok: boolean; error?: string }>;
}) {
  const t = useT();
  const providerMap = useMemo(() => new Map(providers.map(p => [p.name, p])), [providers]);
  const displayName = formatComboDisplayName(combo, catalogEntry?.displayName);
  const enabled = catalogEntry ? !catalogEntry.disabled : true;
  const inCatalog = catalogEntry?.inCatalog === true;

  const uniqueProviders = useMemo(() => {
    const seen = new Set<string>();
    const out: string[] = [];
    for (const target of combo.targets) {
      if (!seen.has(target.provider)) {
        seen.add(target.provider);
        out.push(target.provider);
      }
    }
    return out;
  }, [combo.targets]);

  const ctxSummary = useMemo(
    () => resolveComboContextSummary(combo, catalogEntry, models, providerMap),
    [combo, catalogEntry, models, providerMap],
  );

  const providerLabels = useMemo(
    () => buildProviderDisplayLabels(uniqueProviders, id => formatProviderDisplayName(id, t)),
    [uniqueProviders, t],
  );
  const labelFor = (id: string) => providerLabels[id] ?? formatProviderDisplayName(id, t);

  const separator = combo.strategy === "failover" ? " → " : " · ";

  const quotaParts = useMemo(() => {
    return uniqueProviders.map(provider => {
      const q = quotas[provider];
      const name = providerLabels[provider] ?? formatProviderDisplayName(provider, t);
      const acctSuffix = q && q.accountCount > 0 ? ` ${t("routes.accountCount", { count: q.accountCount })}` : "";
      const windows = pickDisplayQuotaWindows(q);
      if (windows.length === 0) {
        const anyTargetMetered = combo.targets.some(target => target.provider === provider && target.metered === true);
        const state = classifyNoWindowQuotaState(q, anyTargetMetered);
        if (state === "exhausted") {
          return { provider, text: `${name}${acctSuffix} ${t("routes.quotaExhausted")}`, tone: "bad" as const };
        }
        if (state === "metered") {
          return { provider, text: `${name}${acctSuffix} ${t("routes.quotaMetered")}`, tone: "unknown" as const };
        }
        return { provider, text: `${name}${acctSuffix} ${t("routes.quotaUnknown")}`, tone: "unknown" as const };
      }
      const winTexts = windows
        .filter(w => w.remainingPercent !== undefined)
        .map(w => t("routes.quotaLeft", { label: w.label, pct: w.remainingPercent! }));
      const worstTone = windows.reduce<"ok" | "warn" | "bad" | "unknown">((acc, w) => {
        const cur = quotaTone(w.remainingPercent, w.exhausted);
        if (cur === "bad" || acc === "bad") return "bad";
        if (cur === "warn" || acc === "warn") return "warn";
        if (cur === "ok" || acc === "ok") return "ok";
        return "unknown";
      }, "unknown");
      return {
        provider,
        text: `${name}${acctSuffix} ${winTexts.join(" · ")}`,
        tone: worstTone,
      };
    });
  }, [uniqueProviders, providerLabels, quotas, combo.targets, t]);

  return (
    <article className={`routes-model-card${expanded ? " expanded" : ""}${enabled ? "" : " disabled"}`}>
      <div
        className="routes-model-row"
        role="button"
        tabIndex={0}
        aria-expanded={expanded}
        onClick={onToggleExpand}
        onKeyDown={e => {
          if (e.target === e.currentTarget && (e.key === "Enter" || e.key === " ")) {
            e.preventDefault();
            onToggleExpand();
          }
        }}
      >
        <div className="routes-icon-stack" aria-hidden="true">
          {uniqueProviders.slice(0, 3).map((provider, idx) => {
            const pInfo = providerMap.get(provider);
            return (
              <span
                key={provider}
                className="routes-icon-stack-item"
                style={{ zIndex: 3 - idx }}
              >
                <ProviderIcon
                  name={provider}
                  adapter={pInfo?.adapter}
                  baseUrl={pInfo?.baseUrl}
                  cls="routes-provider-icon-sm"
                />
              </span>
            );
          })}
          {uniqueProviders.length > 3 && (
            <span className="routes-icon-stack-more text-micro mono">+{uniqueProviders.length - 3}</span>
          )}
        </div>

        <div className="routes-model-main">
          <div className="routes-model-heading">
            <span className="routes-model-name text-body font-semibold">{displayName}</span>
            <code className="routes-model-id mono text-label muted">{combo.model}</code>
            {!enabled && (
              <span className="routes-status-pill text-micro">
                <span className="routes-dot dot-muted" aria-hidden="true" />
                {t("routes.statusDisabled")}
              </span>
            )}
            {enabled && !inCatalog && (
              <span className="routes-status-pill text-micro" title={t("routes.statusUnlistedHint")}>
                <span className="routes-dot dot-warn" aria-hidden="true" />
                {t("routes.statusUnlisted")}
              </span>
            )}
            {combo.targets.some(target => target.lastResort) && (
              <span className="routes-status-pill text-micro">
                {t("routes.hasLastResort")}
              </span>
            )}
          </div>

          <div className="routes-model-chain text-control muted">
            {combo.targets.map((target, idx) => (
              <span key={target.clientKey ?? `${target.provider}/${target.model}-${idx}`}>
                {idx > 0 && <span className="routes-chain-sep">{separator}</span>}
                <span>{labelFor(target.provider)}</span>
                {target.lastResort && (
                  <span className="routes-chain-tag text-micro">{t("routes.editor.lastResort")}</span>
                )}
              </span>
            ))}
          </div>

          <div className="routes-model-quota-line text-caption muted">
            {quotaParts.map((part, idx) => (
              <span key={part.provider} className={`routes-quota-part tone-${part.tone}`}>
                {idx > 0 && <span className="routes-quota-sep"> · </span>}
                {part.text}
              </span>
            ))}
          </div>
        </div>

        <div className="routes-model-controls" onClick={e => e.stopPropagation()}>
          <span
            className="routes-ctx-chip mono text-caption"
            title={
              ctxSummary.estimated
                ? t("routes.contextEstimatedHint")
                : t("routes.contextReportedHint")
            }
          >
            {t("routes.contextBadge", { size: formatContextTokens(ctxSummary.reported) })}
          </span>
          <RouteStrategyMenu
            value={combo.strategy}
            disabled={saving}
            label={t("routes.strategyMenuLabel", { name: displayName })}
            onSelect={onChangeStrategy}
          />
          <button
            type="button"
            className="btn btn-ghost btn-sm"
            aria-expanded={expanded}
            onClick={onToggleExpand}
          >
            {t(expanded ? "routes.collapse" : "routes.edit")}
          </button>
          <Switch
            on={enabled}
            disabled={toggling || !inCatalog}
            label={t("routes.toggleModelLabel", { name: displayName })}
            title={inCatalog ? t("routes.toggleModelHint") : t("routes.statusUnlistedHint")}
            onClick={() => onToggleEnabled(!enabled)}
          />
        </div>
      </div>

      {expanded && (
        <RouteChannelEditor
          key={`${combo.id}:${combo.targets.map(x => `${x.provider}/${x.model}:${x.lastResort ? 1 : 0}`).join("|")}:${combo.strategy}:${combo.stickyLimit}:${combo.waitForCooldownMs ?? 0}:${combo.cooldownWaitPolicy ?? ""}:${combo.defaultEffort ?? ""}`}
          combo={combo}
          providers={providers}
          models={models}
          quotas={quotas}
          saving={saving}
          onSave={onSaveCombo}
          onDelete={onDeleteCombo}
          onClose={onToggleExpand}
        />
      )}
    </article>
  );
}
