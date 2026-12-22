/**
 * Standalone Routes cockpit page (`#routes`).
 *
 * Implements the Magpie-inspired layout from PX-1447 (`devlog/_plan/261104_cockpit/d1.png`
 * and `d2.png`) without modifying the legacy Models/Combos/Logs pages.
 */
import { useMemo, useState } from "react";
import { DataSurfaceSkeleton } from "../components/data-surface";
import { useDataSurface } from "../data-surface";
import { useT } from "../i18n/shared";
import { IconPlus, IconRefresh } from "../icons";
import { Notice } from "../ui";
import {
  loadRoutesSnapshot,
  refreshProviderQuotas,
  removeRouteCombo,
  saveRouteCombo,
  setRouteComboEnabled,
} from "./routes/routes-api";
import { RouteCreateModal } from "./routes/RouteCreateModal";
import { RouteMergeModal } from "./routes/RouteMergeModal";
import { RouteModelRow } from "./routes/RouteModelRow";
import { RouteRecentRequests } from "./routes/RouteRecentRequests";
import { findSameNameCandidates } from "./routes/routes-helpers";
import type { RouteComboItem, RouteComboStrategy, RoutesSnapshot } from "./routes/routes-types";
import "./routes/routes.css";

export default function Routes({ apiBase }: { apiBase: string }) {
  const t = useT();
  const [query, setQuery] = useState("");
  const [expandedId, setExpandedId] = useState<string | null>(null);
  const [savingId, setSavingId] = useState<string | null>(null);
  const [togglingId, setTogglingId] = useState<string | null>(null);
  const [refreshingQuota, setRefreshingQuota] = useState(false);
  const [mergeOpen, setMergeOpen] = useState(false);
  const [createOpen, setCreateOpen] = useState(false);
  const [banner, setBanner] = useState<{ tone: "ok" | "err"; msg: string } | null>(null);

  const resource = useDataSurface<RoutesSnapshot>(
    `routes-cockpit:${apiBase}`,
    [apiBase],
    signal => loadRoutesSnapshot(apiBase, signal),
    { isEmpty: data => data.combos.length === 0 },
  );

  const snapshot = resource.state.data;
  const combos = useMemo(() => snapshot?.combos ?? [], [snapshot]);
  const providers = useMemo(() => snapshot?.providers ?? [], [snapshot]);
  const models = useMemo(() => snapshot?.models ?? [], [snapshot]);
  const quotas = useMemo(() => snapshot?.quotas ?? {}, [snapshot]);
  const comboCatalogState = useMemo(() => snapshot?.comboCatalogState ?? {}, [snapshot]);

  const filteredCombos = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return combos;
    return combos.filter(c => (
      c.id.toLowerCase().includes(q)
      || c.model.toLowerCase().includes(q)
      || (c.displayName?.toLowerCase().includes(q) ?? false)
      || c.targets.some(target => (
        target.provider.toLowerCase().includes(q) || target.model.toLowerCase().includes(q)
      ))
    ));
  }, [combos, query]);

  const sameNameCandidates = useMemo(
    () => findSameNameCandidates(models, providers, combos),
    [models, providers, combos],
  );
  const newCandidateCount = useMemo(
    () => sameNameCandidates.filter(c => !c.alreadyExists).length,
    [sameNameCandidates],
  );
  const existingIdLower = useMemo(
    () => new Set(combos.map(c => c.id.trim().toLowerCase())),
    [combos],
  );

  const handleSaveCombo = async (next: RouteComboItem): Promise<{ ok: boolean; error?: string }> => {
    setSavingId(next.id);
    const result = await saveRouteCombo(apiBase, next);
    setSavingId(null);
    if (result.ok) {
      setBanner({ tone: "ok", msg: t("routes.saved") });
      resource.refresh();
    } else {
      setBanner({ tone: "err", msg: result.error });
    }
    return result;
  };

  const handleCreateCombo = async (next: RouteComboItem): Promise<{ ok: boolean; error?: string }> => {
    setSavingId(next.id);
    const result = await saveRouteCombo(apiBase, next, { createOnly: true });
    setSavingId(null);
    if (result.ok) {
      setBanner({ tone: "ok", msg: t("routes.saved") });
      resource.refresh();
      return result;
    }
    const msg = result.conflict ? t("routes.create.duplicateId") : result.error;
    setBanner({ tone: "err", msg });
    if (result.conflict) resource.refresh();
    return { ok: false, error: msg };
  };

  const handleQuickStrategy = (combo: RouteComboItem, strategy: RouteComboStrategy) => {
    void handleSaveCombo({ ...combo, strategy });
  };

  const handleToggleEnabled = async (comboId: string, enabled: boolean) => {
    setTogglingId(comboId);
    const result = await setRouteComboEnabled(apiBase, comboId, enabled);
    setTogglingId(null);
    if (result.ok) {
      setBanner({ tone: "ok", msg: t(enabled ? "routes.enabledMsg" : "routes.disabledMsg", { id: comboId }) });
      resource.refresh();
    } else {
      setBanner({ tone: "err", msg: result.error });
    }
  };

  const handleDeleteCombo = async (id: string): Promise<{ ok: boolean; error?: string }> => {
    setSavingId(id);
    const result = await removeRouteCombo(apiBase, id);
    setSavingId(null);
    if (result.ok) {
      setExpandedId(cur => (cur === id ? null : cur));
      setBanner({ tone: "ok", msg: t("routes.deleted", { id }) });
      resource.refresh();
    } else {
      setBanner({ tone: "err", msg: result.error });
    }
    return result;
  };

  const handleRefreshQuotas = async () => {
    if (refreshingQuota) return;
    setRefreshingQuota(true);
    try {
      await refreshProviderQuotas(apiBase);
      resource.refresh();
    } finally {
      setRefreshingQuota(false);
    }
  };

  const handleBatchCreate = async (items: RouteComboItem[]) => {
    const idCounts = new Map<string, number>();
    for (const item of items) {
      const key = item.id.trim().toLowerCase();
      idCounts.set(key, (idCounts.get(key) ?? 0) + 1);
    }
    const taken = new Set(existingIdLower);
    let created = 0;
    const createdIds: string[] = [];
    const conflictIds: string[] = [];
    const failed: Array<{ id: string; error: string }> = [];
    for (const item of items) {
      const key = item.id.trim().toLowerCase();
      if ((idCounts.get(key) ?? 0) > 1) {
        failed.push({ id: item.id, error: t("routes.merge.duplicateIdBadge") });
        continue;
      }
      if (taken.has(key)) {
        conflictIds.push(item.id);
        failed.push({ id: item.id, error: t("routes.create.duplicateId") });
        continue;
      }
      const res = await saveRouteCombo(apiBase, item, { createOnly: true });
      if (res.ok) {
        created += 1;
        createdIds.push(item.id);
        taken.add(key);
      } else {
        if (res.conflict) {
          conflictIds.push(item.id);
          taken.add(key);
        }
        failed.push({
          id: item.id,
          error: res.conflict ? t("routes.create.duplicateId") : res.error,
        });
      }
    }
    if (created > 0 || conflictIds.length > 0) {
      resource.refresh();
    }
    if (created > 0 && failed.length === 0) {
      setBanner({ tone: "ok", msg: t("routes.merge.createdMsg", { count: created }) });
    } else if (failed.length > 0) {
      setBanner({
        tone: "err",
        msg: `${t("routes.merge.partialError", { created, failed: failed.length })} ${failed.map(f => `${f.id}: ${f.error}`).join("; ")}`,
      });
    }
    return { created, createdIds, conflictIds, failed };
  };

  return (
    <section className="routes-page" aria-labelledby="routes-heading">
      <div className="page-head">
        <div>
          <h2 id="routes-heading">{t("routes.title")}</h2>
          <p className="page-sub">{t("routes.sub")}</p>
        </div>
        <div className="routes-toolbar-actions">
          <button
            type="button"
            className="btn btn-ghost btn-sm"
            disabled={refreshingQuota}
            onClick={() => { void handleRefreshQuotas(); }}
          >
            <IconRefresh className="routes-inline-icon" aria-hidden />
            {t("routes.refreshQuota")}
          </button>
          <button
            type="button"
            className="btn btn-ghost btn-sm"
            onClick={() => setMergeOpen(true)}
          >
            {newCandidateCount > 0
              ? t("routes.mergeButtonCount", { count: newCandidateCount })
              : t("routes.mergeButton")}
          </button>
          <button
            type="button"
            className="btn btn-sm"
            onClick={() => setCreateOpen(true)}
          >
            <IconPlus className="routes-inline-icon" aria-hidden />
            {t("routes.newRoute")}
          </button>
        </div>
      </div>

      <div className="routes-toolbar">
        <input
          type="search"
          className="input routes-search text-control"
          placeholder={t("routes.filterPlaceholder")}
          aria-label={t("routes.filterPlaceholder")}
          value={query}
          onChange={e => setQuery(e.target.value)}
        />
        <span className="text-caption muted">
          {t("routes.countLabel", { shown: filteredCombos.length, total: combos.length })}
        </span>
      </div>

      {banner && (
        <Notice tone={banner.tone}>{banner.msg}</Notice>
      )}

      {resource.state.showError && (
        <Notice tone="err">{t("routes.loadFailed")}</Notice>
      )}

      {resource.state.showSkeleton && !snapshot ? (
        <DataSurfaceSkeleton label={t("routes.loading")} rows={6} />
      ) : filteredCombos.length === 0 ? (
        <div className="routes-empty text-control muted">
          {query.trim() ? t("routes.emptyFiltered") : t("routes.empty")}
        </div>
      ) : (
        <div className="routes-list">
          {filteredCombos.map(combo => (
            <RouteModelRow
              key={combo.id}
              combo={combo}
              catalogEntry={comboCatalogState[combo.id]}
              providers={providers}
              models={models}
              quotas={quotas}
              expanded={expandedId === combo.id}
              saving={savingId === combo.id}
              toggling={togglingId === combo.id}
              onToggleExpand={() => setExpandedId(cur => (cur === combo.id ? null : combo.id))}
              onChangeStrategy={strategy => handleQuickStrategy(combo, strategy)}
              onToggleEnabled={enabled => { void handleToggleEnabled(combo.id, enabled); }}
              onSaveCombo={handleSaveCombo}
              onDeleteCombo={handleDeleteCombo}
            />
          ))}
        </div>
      )}

      <RouteRecentRequests
        apiBase={apiBase}
        combos={combos}
        comboCatalogState={comboCatalogState}
        models={models}
        providers={providers}
      />

      {mergeOpen && (
        <RouteMergeModal
          candidates={sameNameCandidates}
          providers={providers}
          existingIds={existingIdLower}
          onCreate={handleBatchCreate}
          onClose={() => setMergeOpen(false)}
        />
      )}

      {createOpen && (
        <RouteCreateModal
          existingIds={existingIdLower}
          providers={providers}
          models={models}
          onCreate={handleCreateCombo}
          onClose={() => setCreateOpen(false)}
        />
      )}
    </section>
  );
}
