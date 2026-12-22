/**
 * Data access for the standalone Routes cockpit page (`#routes`).
 *
 * Reuses the existing management routes (`/api/combos`, `/api/models`, `/api/providers`,
 * `/api/quota-pool`, `/api/provider-quotas`, `/api/model-visibility`, `/api/request-history`,
 * `/api/logs`). Adds no new backend routes.
 */
import { comboPublicModelId, normalizeDefaultEffort, normalizeStickyLimit, normalizeStrategy } from "../../combo-workspace-data";
import { nextRouteTargetKey } from "./routes-helpers";
import type {
  RouteComboItem,
  RouteComboTarget,
  RouteDecisionDetail,
  RouteModelRow,
  RouteProviderInfo,
  RouteProviderQuota,
  RouteQuotaWindow,
  RouteRequestAttempt,
  RouteRequestFeed,
  RouteRequestRow,
  RoutesSnapshot,
} from "./routes-types";

function rec(v: unknown): Record<string, unknown> | null {
  return v && typeof v === "object" && !Array.isArray(v) ? v as Record<string, unknown> : null;
}

function str(v: unknown): string {
  return typeof v === "string" ? v.trim() : "";
}

function num(v: unknown): number | undefined {
  return typeof v === "number" && Number.isFinite(v) ? v : undefined;
}

function parseComboItem(raw: unknown): RouteComboItem | null {
  const r = rec(raw);
  if (!r) return null;
  const id = str(r.id);
  if (!id) return null;
  const alias = str(r.alias) || null;
  const targetsRaw = Array.isArray(r.targets) ? r.targets : [];
  const targets: RouteComboTarget[] = [];
  for (const item of targetsRaw) {
    const tr = rec(item);
    if (!tr) continue;
    const provider = str(tr.provider);
    const model = str(tr.model);
    if (!provider || !model) continue;
    const weight = num(tr.weight);
    const efforts = Array.isArray(tr.reasoningEfforts)
      ? tr.reasoningEfforts.filter((e): e is NonNullable<RouteComboTarget["reasoningEfforts"]>[number] => typeof e === "string")
      : undefined;
    targets.push({
      provider,
      model,
      ...(weight !== undefined ? { weight } : {}),
      ...(efforts && efforts.length > 0 ? { reasoningEfforts: efforts } : {}),
      ...(typeof tr.modelProfile === "string" ? { modelProfile: tr.modelProfile } : {}),
      ...(tr.lastResort === true ? { lastResort: true } : {}),
      ...(tr.metered === true ? { metered: true } : {}),
      clientKey: nextRouteTargetKey(),
    });
  }
  const cooldownMs = num(r.cooldownMs);
  const waitForCooldownMs = num(r.waitForCooldownMs);
  const decisionTimeoutMs = num(r.decisionTimeoutMs);
  const sessionPinRaw = rec(r.sessionPin);
  const sessionPinTtl = num(sessionPinRaw?.ttlMs);
  return {
    id,
    model: str(r.model) || comboPublicModelId(id, alias),
    alias,
    nativeAlias: r.nativeAlias === true,
    displayName: str(r.displayName) || null,
    ...(typeof r.description === "string" ? { description: r.description } : {}),
    strategy: normalizeStrategy(r.strategy),
    stickyLimit: normalizeStickyLimit(r.stickyLimit),
    ...(cooldownMs !== undefined ? { cooldownMs } : {}),
    ...(waitForCooldownMs !== undefined ? { waitForCooldownMs } : {}),
    ...(r.cooldownWaitPolicy === "before-last-resort" ? { cooldownWaitPolicy: "before-last-resort" } : {}),
    ...(r.allowMeteredTargets === true ? { allowMeteredTargets: true } : {}),
    defaultEffort: normalizeDefaultEffort(r.defaultEffort),
    ...(r.defaultEffortMode === "force" || r.defaultEffortMode === "fallback" ? { defaultEffortMode: r.defaultEffortMode } : {}),
    imageInput: r.imageInput === "disabled" ? "disabled" : "auto",
    reasoningEffortMode: r.reasoningEffortMode === "adaptive" ? "adaptive" : "strict",
    ...(str(r.decisionProvider) ? { decisionProvider: str(r.decisionProvider) } : {}),
    ...(str(r.decisionModel) ? { decisionModel: str(r.decisionModel) } : {}),
    ...(decisionTimeoutMs !== undefined ? { decisionTimeoutMs } : {}),
    ...(r.sessionPin === null ? { sessionPin: null } : sessionPinTtl !== undefined ? { sessionPin: { ttlMs: sessionPinTtl } } : {}),
    targets,
  };
}

function parseProvider(raw: unknown): RouteProviderInfo | null {
  const r = rec(raw);
  if (!r) return null;
  const name = str(r.name);
  if (!name) return null;
  const models = Array.isArray(r.models) ? r.models.filter((m): m is string => typeof m === "string") : [];
  const mcwRaw = rec(r.modelContextWindows);
  const modelContextWindows: Record<string, number> = {};
  if (mcwRaw) {
    for (const [k, v] of Object.entries(mcwRaw)) {
      if (typeof v === "number" && Number.isFinite(v) && v > 0) modelContextWindows[k] = v;
    }
  }
  return {
    name,
    adapter: str(r.adapter) || undefined,
    baseUrl: str(r.baseUrl) || undefined,
    disabled: r.disabled === true,
    hasApiKey: r.hasApiKey === true,
    authMode: str(r.authMode) || undefined,
    defaultModel: str(r.defaultModel) || undefined,
    models,
    contextWindow: num(r.contextWindow),
    ...(Object.keys(modelContextWindows).length > 0 ? { modelContextWindows } : {}),
  };
}

function parseModelRow(raw: unknown): RouteModelRow | null {
  const r = rec(raw);
  if (!r) return null;
  const provider = str(r.provider);
  const id = str(r.id);
  if (!provider || !id) return null;
  return {
    provider,
    id,
    namespaced: str(r.namespaced) || `${provider}/${id}`,
    disabled: r.disabled === true,
    displayName: str(r.displayName) || undefined,
    contextWindow: num(r.contextWindow),
    native: r.native === true,
  };
}

function parseQuotaWindow(raw: unknown): RouteQuotaWindow | null {
  const r = rec(raw);
  if (!r) return null;
  const kindRaw = str(r.kind);
  const kind: RouteQuotaWindow["kind"] = (
    kindRaw === "burst_5h"
    || kindRaw === "daily"
    || kindRaw === "weekly"
    || kindRaw === "monthly"
    || kindRaw === "credits"
    || kindRaw === "custom"
  ) ? kindRaw : "custom";
  const usedPercent = num(r.usedPercent);
  const clampedUsed = usedPercent !== undefined ? Math.max(0, Math.min(100, usedPercent)) : undefined;
  return {
    id: str(r.id) || kind,
    kind,
    label: str(r.label) || kind,
    ...(clampedUsed !== undefined ? { usedPercent: clampedUsed, remainingPercent: Math.round(100 - clampedUsed) } : {}),
    ...(str(r.resetsAt) ? { resetsAt: str(r.resetsAt) } : {}),
    ...(r.exhausted === true ? { exhausted: true } : {}),
    ...(str(r.scopeModel) ? { scopeModel: str(r.scopeModel) } : {}),
  };
}

function buildQuotaMap(
  quotaPoolPayload: unknown,
  providerQuotasPayload: unknown,
  providers: readonly RouteProviderInfo[],
): Record<string, RouteProviderQuota> {
  const map: Record<string, RouteProviderQuota> = {};
  const quotaEndpointsOk = quotaPoolPayload !== null || providerQuotasPayload !== null;
  const poolProviders = Array.isArray(rec(quotaPoolPayload)?.providers)
    ? (rec(quotaPoolPayload)!.providers as unknown[])
    : [];
  for (const raw of poolProviders) {
    const p = rec(raw);
    const provider = str(p?.provider);
    if (!provider || !p) continue;
    const accounts = Array.isArray(p.accounts) ? p.accounts : [];
    const availableAccounts = accounts.filter(acc => rec(acc)?.state === "available").length;
    const allExhausted = accounts.length > 0 && accounts.every(acc => rec(acc)?.state === "exhausted");
    const pooled = rec(p.pooled);
    const windowsRaw = Array.isArray(pooled?.windows) ? pooled!.windows : [];
    const windows = windowsRaw.map(parseQuotaWindow).filter((w): w is RouteQuotaWindow => w !== null);
    // Per src/quota-pool/contract.ts, an omitted window means unknown, never metered or 0%.
    map[provider] = {
      provider,
      accountCount: accounts.length,
      availableAccounts,
      routingState: allExhausted ? "exhausted" : availableAccounts > 0 ? "available" : "unknown",
      windows,
      hasMeteredHint: false,
    };
  }
  const reports = Array.isArray(rec(providerQuotasPayload)?.reports)
    ? (rec(providerQuotasPayload)!.reports as unknown[])
    : [];
  for (const raw of reports) {
    const rep = rec(raw);
    const provider = str(rep?.provider);
    if (!provider || !rep) continue;
    const routingQuota = rec(rep.routingQuota);
    const routingState = routingQuota?.state === "available" || routingQuota?.state === "exhausted"
      ? routingQuota.state
      : "unknown";
    const existing = map[provider] ?? {
      provider,
      accountCount: 0,
      availableAccounts: 0,
      routingState: "unknown" as const,
      windows: [] as RouteQuotaWindow[],
      hasMeteredHint: false,
    };
    const windows = [...existing.windows];
    if (windows.length === 0) {
      const q = rec(rep.quota);
      if (q) {
        const w5 = num(q.fiveHourPercent);
        if (w5 !== undefined) {
          windows.push({
            id: "five-hour",
            kind: "burst_5h",
            label: "5h",
            usedPercent: Math.max(0, Math.min(100, w5)),
            remainingPercent: Math.round(100 - Math.max(0, Math.min(100, w5))),
            resetsAt: typeof q.fiveHourResetAt === "number" ? new Date(q.fiveHourResetAt).toISOString() : undefined,
          });
        }
        const ww = num(q.weeklyPercent);
        if (ww !== undefined) {
          windows.push({
            id: "weekly",
            kind: "weekly",
            label: "7d",
            usedPercent: Math.max(0, Math.min(100, ww)),
            remainingPercent: Math.round(100 - Math.max(0, Math.min(100, ww))),
            resetsAt: typeof q.weeklyResetAt === "number" ? new Date(q.weeklyResetAt).toISOString() : undefined,
          });
        }
        const wm = num(q.monthlyPercent);
        if (wm !== undefined) {
          windows.push({
            id: "monthly",
            kind: "monthly",
            label: "30d",
            usedPercent: Math.max(0, Math.min(100, wm)),
            remainingPercent: Math.round(100 - Math.max(0, Math.min(100, wm))),
            resetsAt: typeof q.monthlyResetAt === "number" ? new Date(q.monthlyResetAt).toISOString() : undefined,
          });
        }
      }
    }
    map[provider] = {
      ...existing,
      routingState,
      windows,
      hasMeteredHint: false,
    };
  }
  for (const p of providers) {
    if (!map[p.name]) {
      const isOAuthOrSubscription = p.authMode === "oauth" || p.authMode === "subscription";
      const hasMeteredEvidence = quotaEndpointsOk
        && !isOAuthOrSubscription
        && (p.hasApiKey === true || p.authMode === "proxy");
      map[p.name] = {
        provider: p.name,
        accountCount: 0,
        availableAccounts: 0,
        routingState: "unknown",
        windows: [],
        hasMeteredHint: hasMeteredEvidence,
      };
    }
  }
  return map;
}

async function fetchJsonOptional(url: string, signal?: AbortSignal): Promise<unknown | null> {
  try {
    const res = await fetch(url, { signal });
    if (!res.ok) return null;
    return await res.json();
  } catch {
    return null;
  }
}

export async function loadRoutesSnapshot(apiBase: string, signal?: AbortSignal): Promise<RoutesSnapshot> {
  const [combosRes, providersRes, modelsRes, quotaPoolPayload, providerQuotasPayload] = await Promise.all([
    fetch(`${apiBase}/api/combos`, { signal }),
    fetch(`${apiBase}/api/providers`, { signal }),
    fetch(`${apiBase}/api/models`, { signal }),
    fetchJsonOptional(`${apiBase}/api/quota-pool`, signal),
    fetchJsonOptional(`${apiBase}/api/provider-quotas`, signal),
  ]);
  if (!combosRes.ok) throw new Error(`HTTP ${combosRes.status}`);
  const combosJson = await combosRes.json() as unknown;
  const providersJson = providersRes.ok ? await providersRes.json() as unknown : [];
  const modelsJson = modelsRes.ok ? await modelsRes.json() as unknown : [];

  const combosRaw = Array.isArray(rec(combosJson)?.combos) ? (rec(combosJson)!.combos as unknown[]) : [];
  const combos = combosRaw
    .map(parseComboItem)
    .filter((c): c is RouteComboItem => c !== null)
    .toSorted((a, b) => a.id.localeCompare(b.id, undefined, { sensitivity: "base" }));
  const providers = Array.isArray(providersJson)
    ? providersJson.map(parseProvider).filter((p): p is RouteProviderInfo => p !== null)
    : [];
  const models = Array.isArray(modelsJson)
    ? modelsJson.map(parseModelRow).filter((m): m is RouteModelRow => m !== null)
    : [];

  const comboCatalogState: RoutesSnapshot["comboCatalogState"] = {};
  for (const m of models) {
    if (m.provider !== "combo") continue;
    comboCatalogState[m.id] = {
      inCatalog: true,
      disabled: m.disabled,
      contextWindow: m.contextWindow,
      displayName: m.displayName,
    };
  }
  const quotas = buildQuotaMap(quotaPoolPayload, providerQuotasPayload, providers);
  return { combos, providers, models, quotas, comboCatalogState, generatedAt: Date.now() };
}

export async function refreshProviderQuotas(apiBase: string, signal?: AbortSignal): Promise<void> {
  await fetch(`${apiBase}/api/provider-quotas?refresh=1`, { signal });
}

export async function saveRouteCombo(
  apiBase: string,
  item: RouteComboItem,
  options?: { createOnly?: boolean },
): Promise<{ ok: true } | { ok: false; error: string; conflict?: boolean }> {
  const weighted = item.strategy === "round-robin" || item.strategy === "random";
  const comboPayload: Record<string, unknown> = {
    targets: item.targets.map(target => ({
      provider: target.provider.trim(),
      model: target.model.trim(),
      ...(weighted ? { weight: target.weight ?? 1 } : {}),
      ...(target.reasoningEfforts !== undefined ? { reasoningEfforts: [...target.reasoningEfforts] } : {}),
      ...(target.modelProfile?.trim() ? { modelProfile: target.modelProfile.trim() } : {}),
      // Explicitly send booleans so toggling off persists instead of inheriting the previous value.
      lastResort: target.lastResort === true,
      ...(target.metered === true ? { metered: true } : {}),
    })),
    strategy: item.strategy,
    defaultEffort: item.defaultEffort,
    imageInput: item.imageInput,
    reasoningEffortMode: item.reasoningEffortMode,
    ...(item.strategy === "round-robin" ? { stickyLimit: item.stickyLimit } : {}),
    ...(item.cooldownMs !== undefined ? { cooldownMs: item.cooldownMs } : {}),
    // Explicitly send 0 / null so clearing these fields persists instead of inheriting prior values.
    waitForCooldownMs: typeof item.waitForCooldownMs === "number" && Number.isFinite(item.waitForCooldownMs)
      ? Math.max(0, Math.min(600_000, Math.round(item.waitForCooldownMs)))
      : 0,
    cooldownWaitPolicy: item.cooldownWaitPolicy === "before-last-resort" ? "before-last-resort" : null,
    ...(item.allowMeteredTargets === true ? { allowMeteredTargets: true } : {}),
    ...(item.alias ? { alias: item.alias } : {}),
    ...(item.nativeAlias ? { nativeAlias: true } : {}),
    ...(item.displayName ? { displayName: item.displayName } : {}),
    ...(item.description !== undefined ? { description: item.description } : {}),
    ...(item.defaultEffortMode ? { defaultEffortMode: item.defaultEffortMode } : {}),
    ...(item.strategy === "jev"
      ? (() => {
          const normalizedDecisionProvider = str(item.decisionProvider);
          const decisionModel = str(item.decisionModel) || null;
          return {
            decisionProvider: decisionModel
              ? null
              : (normalizedDecisionProvider && normalizedDecisionProvider !== "jev" ? normalizedDecisionProvider : null),
            decisionModel,
            decisionTimeoutMs: item.decisionTimeoutMs ?? null,
            ...(item.sessionPin !== undefined ? { sessionPin: item.sessionPin } : {}),
          };
        })()
      : {}),
  };
  try {
    const res = await fetch(`${apiBase}/api/combos`, {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        id: item.id.trim(),
        ...(options?.createOnly ? { createOnly: true } : {}),
        combo: comboPayload,
      }),
    });
    const data = await res.json().catch(() => null) as unknown;
    const err = str(rec(data)?.error);
    const conflict = res.status === 409 || str(rec(data)?.code) === "combo_exists";
    if (!res.ok || err || rec(data)?.success !== true) {
      return { ok: false, error: err || `HTTP ${res.status}`, ...(conflict ? { conflict: true } : {}) };
    }
    return { ok: true };
  } catch (error) {
    return { ok: false, error: error instanceof Error ? error.message : "Network error" };
  }
}

export async function removeRouteCombo(
  apiBase: string,
  id: string,
): Promise<{ ok: true } | { ok: false; error: string }> {
  try {
    const res = await fetch(`${apiBase}/api/combos?id=${encodeURIComponent(id)}`, { method: "DELETE" });
    const data = await res.json().catch(() => null) as unknown;
    const err = str(rec(data)?.error);
    if (!res.ok || err || rec(data)?.success !== true) {
      return { ok: false, error: err || `HTTP ${res.status}` };
    }
    return { ok: true };
  } catch (error) {
    return { ok: false, error: error instanceof Error ? error.message : "Network error" };
  }
}

export async function setRouteComboEnabled(
  apiBase: string,
  comboId: string,
  enabled: boolean,
): Promise<{ ok: true } | { ok: false; error: string }> {
  try {
    const res = await fetch(`${apiBase}/api/model-visibility`, {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        scope: "models",
        provider: "combo",
        enabled,
        targets: [{ id: comboId, native: false }],
      }),
    });
    if (!res.ok) {
      const data = await res.json().catch(() => null) as unknown;
      return { ok: false, error: str(rec(data)?.error) || `HTTP ${res.status}` };
    }
    return { ok: true };
  } catch (error) {
    return { ok: false, error: error instanceof Error ? error.message : "Network error" };
  }
}

function parseAttempt(raw: unknown): RouteRequestAttempt | null {
  const r = rec(raw);
  if (!r) return null;
  const u = rec(r.usage);
  return {
    provider: str(r.provider) || undefined,
    model: str(r.model) || undefined,
    status: num(r.status),
    errorCode: str(r.errorCode) || undefined,
    durationMs: num(r.durationMs),
    firstOutputMs: num(r.firstOutputMs),
    usage: u ? {
      inputTokens: num(u.inputTokens),
      outputTokens: num(u.outputTokens),
      cacheReadInputTokens: num(u.cacheReadInputTokens),
      cachedInputTokens: num(u.cachedInputTokens),
      cacheCreationInputTokens: num(u.cacheCreationInputTokens),
    } : undefined,
  };
}

function parseRequestRow(raw: unknown, hasHistoryId: boolean): RouteRequestRow | null {
  const r = rec(raw);
  if (!r) return null;
  const id = str(r.requestId) || str(r.id) || `${str(r.timestamp)}-${str(r.model)}`;
  const usage = rec(r.usage);
  const tsRaw = r.timestamp;
  const timestamp = typeof tsRaw === "number"
    ? tsRaw
    : typeof tsRaw === "string"
      ? Date.parse(tsRaw)
      : 0;
  const attempts = Array.isArray(r.attempts)
    ? r.attempts.map(parseAttempt).filter((a): a is RouteRequestAttempt => a !== null)
    : [];
  const cacheRead = num(usage?.cacheReadInputTokens) ?? num(usage?.cachedInputTokens) ?? num(r.cacheReadInputTokens);
  return {
    id,
    timestamp: Number.isFinite(timestamp) ? timestamp : 0,
    requestedModel: str(r.requestedAlias) || str(r.requestedModel) || str(r.model) || "—",
    provider: str(r.provider),
    model: str(r.servedModel) || str(r.model),
    resolvedModel: str(r.resolvedModel) || undefined,
    surface: str(r.surface) || undefined,
    apiKeyId: str(r.apiKeyId) || undefined,
    status: num(r.status),
    terminalStatus: str(r.terminalStatus) || undefined,
    closeReason: str(r.closeReason) || undefined,
    errorCode: str(r.errorCode) || undefined,
    durationMs: num(r.durationMs),
    firstOutputMs: num(r.firstOutputMs),
    inputTokens: num(usage?.inputTokens) ?? num(r.inputTokens),
    outputTokens: num(usage?.outputTokens) ?? num(r.outputTokens),
    cacheReadInputTokens: cacheRead,
    cacheCreationInputTokens: num(usage?.cacheCreationInputTokens) ?? num(r.cacheCreationInputTokens),
    protocolTrace: r.protocolTrace,
    attempts,
    hasRouteDecision: hasHistoryId && Boolean(str(r.requestId) || str(r.id)),
  };
}

export async function fetchRecentRequests(
  apiBase: string,
  limit = 40,
  signal?: AbortSignal,
): Promise<RouteRequestFeed> {
  const historyPayload = await fetchJsonOptional(
    `${apiBase}/api/request-history?limit=${encodeURIComponent(String(limit))}`,
    signal,
  );
  const historyObj = rec(historyPayload);
  const historyRows = Array.isArray(historyObj?.entries) ? historyObj!.entries : [];
  if (historyRows.length > 0) {
    return {
      source: "history",
      entries: historyRows.map(r => parseRequestRow(r, true)).filter((r): r is RouteRequestRow => r !== null),
      indexedRows: num(rec(historyObj?.index)?.indexedRows),
      generatedAt: Date.now(),
    };
  }
  const logsPayload = await fetchJsonOptional(
    `${apiBase}/api/logs?limit=${encodeURIComponent(String(limit))}`,
    signal,
  );
  const logsObj = rec(logsPayload);
  const logsRows = Array.isArray(logsObj?.logs) ? logsObj!.logs : [];
  return {
    source: "logs",
    entries: logsRows.map(r => parseRequestRow(r, false)).filter((r): r is RouteRequestRow => r !== null),
    generatedAt: Date.now(),
  };
}

export async function fetchRouteDecision(
  apiBase: string,
  requestId: string,
  signal?: AbortSignal,
): Promise<RouteDecisionDetail | null> {
  const payload = await fetchJsonOptional(
    `${apiBase}/api/request-history/${encodeURIComponent(requestId)}/route-decision`,
    signal,
  );
  const r = rec(payload);
  if (!r) return null;
  const trace = rec(r.routeDecision);
  const summary = rec(r.summary);
  const outcome = rec(r.outcome);
  const affinity = rec(r.affinity);
  const candidatesRaw = Array.isArray(trace?.candidates) ? trace!.candidates : [];
  const attemptsRaw = Array.isArray(r.attemptSequence) ? r.attemptSequence : [];
  return {
    requestId: str(r.requestId) || requestId,
    routeKind: str(summary?.routeKind) || str(trace?.routeKind) || null,
    selected: rec(summary?.selected)
      ? { provider: str(rec(summary?.selected)?.provider), model: str(rec(summary?.selected)?.model) }
      : null,
    finalProvider: str(summary?.finalProvider),
    finalModel: str(summary?.finalModel),
    candidates: candidatesRaw.map(raw => {
      const c = rec(raw) ?? {};
      const exclusions = Array.isArray(c.exclusions)
        ? c.exclusions.map(ex => {
            const er = rec(ex);
            return er && str(er.code) ? { code: str(er.code), detail: str(er.detail) || undefined } : null;
          }).filter((ex): ex is NonNullable<typeof ex> => ex !== null)
        : [];
      const health = rec(c.health);
      const quota = rec(c.quota);
      return {
        provider: str(c.provider) || undefined,
        model: str(c.model) || undefined,
        selected: c.selected === true,
        exclusions,
        health: health ? {
          cooldownUntilMs: num(health.cooldownUntilMs),
          successRate: num(health.successRate),
          failures: num(health.failures),
          recentLatencyMs: num(health.recentLatencyMs),
        } : undefined,
        quota: quota ? {
          known: quota.known === true,
          headroom: num(quota.headroom),
          exhausted: quota.exhausted === true,
          resetAtMs: num(quota.resetAtMs),
        } : undefined,
      };
    }),
    affinity: affinity && str(affinity.move)
      ? { move: str(affinity.move), reason: str(affinity.reason) || null }
      : null,
    attempts: attemptsRaw.map(parseAttempt).filter((a): a is RouteRequestAttempt => a !== null),
    outcome: {
      status: num(outcome?.status),
      terminalStatus: str(outcome?.terminalStatus) || undefined,
      closeReason: str(outcome?.closeReason) || undefined,
      errorCode: str(outcome?.errorCode) || undefined,
      durationMs: num(outcome?.durationMs),
    },
  };
}
