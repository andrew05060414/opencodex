/**
 * Pure formatting and view-model helpers for the Routes cockpit page.
 */
import { COMBO_ID_RE } from "../../combo-workspace-data";
import { parseProtocolTraceV1 } from "../../../../src/protocols/dto";
import type { TKey } from "../../i18n/shared";
import type {
  RouteComboItem,
  RouteComboStrategy,
  RouteComboTarget,
  RouteModelRow,
  RouteProviderInfo,
  RouteProviderQuota,
  RouteQuotaWindow,
  RouteRequestAttempt,
  RouteRequestRow,
  SameNameCandidate,
} from "./routes-types";

let targetSeq = 0;

export function nextRouteTargetKey(): string {
  targetSeq += 1;
  return `rt-t-${targetSeq}`;
}

export function withTargetKeys(targets: readonly RouteComboTarget[]): RouteComboTarget[] {
  return targets.map(target => ({
    ...target,
    clientKey: target.clientKey ?? nextRouteTargetKey(),
  }));
}

export const ROUTE_STRATEGY_LABEL_KEYS: Record<RouteComboStrategy, TKey> = {
  failover: "routes.strategy.failover",
  "round-robin": "routes.strategy.roundRobin",
  random: "routes.strategy.random",
  "least-used": "routes.strategy.leastUsed",
  "reset-window": "routes.strategy.resetWindow",
  jev: "routes.strategy.jev",
};

export const ROUTE_STRATEGY_HINT_KEYS: Record<RouteComboStrategy, TKey> = {
  failover: "routes.strategy.failoverHint",
  "round-robin": "routes.strategy.roundRobinHint",
  random: "routes.strategy.randomHint",
  "least-used": "routes.strategy.leastUsedHint",
  "reset-window": "routes.strategy.resetWindowHint",
  jev: "routes.strategy.jevHint",
};

const COMPACT_FMT = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 });
const CONTEXT_FMT = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 });

export function formatContextTokens(tokens: number | undefined): string {
  if (typeof tokens !== "number" || !Number.isFinite(tokens) || tokens <= 0) return "—";
  if (tokens >= 1_000_000) return CONTEXT_FMT.format(tokens).replace(/\.0(?=[A-Z]$)/, "");
  if (tokens >= 1_000) return CONTEXT_FMT.format(Math.round(tokens / 1_000) * 1_000);
  return String(Math.round(tokens));
}

export function formatCompactTokens(tokens: number | undefined): string {
  if (typeof tokens !== "number" || !Number.isFinite(tokens) || tokens < 0) return "—";
  if (tokens >= 1_000) return COMPACT_FMT.format(tokens).replace(/\.0(?=[A-Z]$)/, "");
  return String(Math.round(tokens));
}

export function formatLatencyMs(ms: number | undefined): string {
  if (typeof ms !== "number" || !Number.isFinite(ms) || ms < 0) return "—";
  if (ms >= 1_000) {
    return new Intl.NumberFormat("en", { style: "unit", unit: "second", unitDisplay: "narrow", minimumFractionDigits: 1, maximumFractionDigits: 1 }).format(ms / 1_000);
  }
  return `${Math.round(ms)}ms`;
}

export function formatClockTime(ts: number): string {
  if (!Number.isFinite(ts) || ts <= 0) return "—";
  const d = new Date(ts);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  const ss = String(d.getSeconds()).padStart(2, "0");
  return `${hh}:${mm}:${ss}`;
}

export function resolveTargetContextWindow(
  provider: string,
  model: string,
  models: readonly RouteModelRow[],
  providers: ReadonlyMap<string, RouteProviderInfo>,
): number | undefined {
  const exact = models.find(m => m.provider === provider && m.id === model);
  if (typeof exact?.contextWindow === "number" && exact.contextWindow > 0) return exact.contextWindow;
  const info = providers.get(provider);
  const perModel = info?.modelContextWindows?.[model];
  if (typeof perModel === "number" && perModel > 0) return perModel;
  if (typeof info?.contextWindow === "number" && info.contextWindow > 0) return info.contextWindow;
  return undefined;
}

export function resolveComboContextSummary(
  combo: RouteComboItem,
  catalogEntry: { contextWindow?: number } | undefined,
  models: readonly RouteModelRow[],
  providers: ReadonlyMap<string, RouteProviderInfo>,
): { reported?: number; derivedMin?: number; estimated: boolean; perTarget: Array<number | undefined> } {
  const perTarget = combo.targets.map(target => resolveTargetContextWindow(target.provider, target.model, models, providers));
  const known = perTarget.filter((v): v is number => typeof v === "number" && v > 0);
  const derivedMin = known.length > 0 ? Math.min(...known) : undefined;
  const reported = typeof catalogEntry?.contextWindow === "number" && catalogEntry.contextWindow > 0
    ? catalogEntry.contextWindow
    : undefined;
  return {
    reported: reported ?? derivedMin,
    derivedMin,
    estimated: reported === undefined && derivedMin !== undefined,
    perTarget,
  };
}

export function quotaTone(remainingPercent: number | undefined, exhausted?: boolean): "ok" | "warn" | "bad" | "unknown" {
  if (exhausted === true) return "bad";
  if (typeof remainingPercent !== "number" || !Number.isFinite(remainingPercent)) return "unknown";
  if (remainingPercent > 50) return "ok";
  if (remainingPercent >= 20) return "warn";
  return "bad";
}

export function pickDisplayQuotaWindows(quota: RouteProviderQuota | undefined): RouteQuotaWindow[] {
  if (!quota || quota.windows.length === 0) return [];
  const order = new Map<RouteQuotaWindow["kind"], number>([
    ["weekly", 0],
    ["burst_5h", 1],
    ["daily", 2],
    ["monthly", 3],
    ["credits", 4],
    ["custom", 5],
  ]);
  return [...quota.windows]
    .filter(w => !w.scopeModel)
    .toSorted((a, b) => (order.get(a.kind) ?? 9) - (order.get(b.kind) ?? 9))
    .slice(0, 2);
}

export function cacheHitRate(row: Pick<RouteRequestRow, "inputTokens" | "cacheReadInputTokens" | "cacheCreationInputTokens">): number | null {
  const read = row.cacheReadInputTokens;
  if (typeof read !== "number" || !Number.isFinite(read) || read < 0) return null;
  const input = typeof row.inputTokens === "number" && Number.isFinite(row.inputTokens) ? row.inputTokens : 0;
  const write = typeof row.cacheCreationInputTokens === "number" && Number.isFinite(row.cacheCreationInputTokens)
    ? row.cacheCreationInputTokens
    : 0;
  const total = input + read + write;
  if (total <= 0) return null;
  return Math.max(0, Math.min(100, Math.round((read / total) * 100)));
}

export function isRequestFailed(row: Pick<RouteRequestRow, "status" | "terminalStatus" | "errorCode">): boolean {
  if (typeof row.status === "number" && row.status >= 400) return true;
  if (row.terminalStatus && row.terminalStatus !== "completed" && row.terminalStatus !== "ok") return true;
  return false;
}

export function extractAttemptTransitions(row: RouteRequestRow): {
  failedAttempts: RouteRequestAttempt[];
  switched: boolean;
  finalLabel: string;
} {
  const attempts = row.attempts ?? [];
  const failedAttempts = attempts.filter((attempt, idx) => {
    const isLast = idx === attempts.length - 1;
    if (typeof attempt.status === "number" && attempt.status >= 400) return true;
    if (attempt.errorCode && !isLast) return true;
    return !isLast && attempts.length > 1;
  });
  const switched = attempts.length > 1;
  const finalLabel = row.provider ? (row.model ? `${row.provider} · ${row.model}` : row.provider) : row.model || "—";
  return { failedAttempts, switched, finalLabel };
}

export function summarizeRequestBatch(entries: readonly RouteRequestRow[]): {
  total: number;
  switched: number;
  errors: number;
} {
  let switched = 0;
  let errors = 0;
  for (const entry of entries) {
    if ((entry.attempts?.length ?? 0) > 1) switched += 1;
    if (isRequestFailed(entry)) errors += 1;
  }
  return { total: entries.length, switched, errors };
}

export function protocolModeFromTrace(trace: unknown): "native" | "translated" | "legacy-bridge" | "blocked" | null {
  return parseProtocolTraceV1(trace)?.mode ?? null;
}

export function formatComboDisplayName(combo: RouteComboItem, catalogDisplayName?: string): string {
  if (combo.displayName?.trim()) return combo.displayName.trim();
  if (catalogDisplayName?.trim()) return catalogDisplayName.trim();
  return combo.id;
}

/**
 * Append the raw provider id when two distinct providers share the same display label
 * (e.g. `anthropic` and `anthropic2` both mapping to "Anthropic Claude").
 */
export function buildProviderDisplayLabels(
  providerIds: readonly string[],
  labelFor: (providerId: string) => string,
): Record<string, string> {
  const uniqueIds = [...new Set(providerIds)];
  const baseLabels = new Map<string, string>();
  const labelCounts = new Map<string, number>();
  for (const id of uniqueIds) {
    const label = labelFor(id);
    baseLabels.set(id, label);
    labelCounts.set(label, (labelCounts.get(label) ?? 0) + 1);
  }
  const out: Record<string, string> = {};
  for (const id of uniqueIds) {
    const label = baseLabels.get(id)!;
    out[id] = (labelCounts.get(label) ?? 0) > 1 ? `${label} (${id})` : label;
  }
  return out;
}

export function routeTargetsEqual(a: readonly RouteComboTarget[], b: readonly RouteComboTarget[]): boolean {
  if (a.length !== b.length) return false;
  return a.every((t, i) => {
    const o = b[i]!;
    return t.provider === o.provider
      && t.model === o.model
      && (t.weight ?? 1) === (o.weight ?? 1)
      && Boolean(t.lastResort) === Boolean(o.lastResort)
      && Boolean(t.metered) === Boolean(o.metered);
  });
}

export function comboDraftDirty(a: RouteComboItem, b: RouteComboItem): boolean {
  return a.strategy !== b.strategy
    || a.stickyLimit !== b.stickyLimit
    || (a.cooldownMs ?? undefined) !== (b.cooldownMs ?? undefined)
    || (a.waitForCooldownMs ?? undefined) !== (b.waitForCooldownMs ?? undefined)
    || (a.cooldownWaitPolicy ?? undefined) !== (b.cooldownWaitPolicy ?? undefined)
    || (a.defaultEffort ?? null) !== (b.defaultEffort ?? null)
    || !routeTargetsEqual(a.targets, b.targets);
}

export function sanitizeComboIdFromModel(modelId: string): string {
  const cleaned = modelId
    .trim()
    .replaceAll("/", "-")
    .replace(/[^a-zA-Z0-9._-]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 64);
  if (cleaned && COMBO_ID_RE.test(cleaned)) return cleaned;
  return "combo-route";
}

function normalizeBareModelKey(modelId: string): string {
  const trimmed = modelId.trim();
  const slash = trimmed.lastIndexOf("/");
  const bare = slash >= 0 ? trimmed.slice(slash + 1) : trimmed;
  return bare.toLowerCase();
}

export function findSameNameCandidates(
  models: readonly RouteModelRow[],
  providers: readonly RouteProviderInfo[],
  existingCombos: readonly RouteComboItem[],
): SameNameCandidate[] {
  const enabledProviders = new Map<string, RouteProviderInfo>();
  for (const p of providers) {
    if (!p.disabled) enabledProviders.set(p.name, p);
  }
  const existingIds = new Set(existingCombos.map(c => c.id.toLowerCase()));
  const existingAliases = new Set(
    existingCombos.flatMap(c => (c.alias ? [c.alias.toLowerCase()] : [])),
  );

  const buckets = new Map<string, { displayId: string; entries: Map<string, SameNameCandidate["providers"][number]> }>();
  for (const m of models) {
    if (m.provider === "combo" || m.disabled) continue;
    const providerInfo = enabledProviders.get(m.provider);
    if (!providerInfo) continue;
    const key = normalizeBareModelKey(m.id);
    if (!key) continue;
    let bucket = buckets.get(key);
    if (!bucket) {
      const slash = m.id.lastIndexOf("/");
      bucket = { displayId: slash >= 0 ? m.id.slice(slash + 1) : m.id, entries: new Map() };
      buckets.set(key, bucket);
    }
    if (!bucket.entries.has(m.provider)) {
      const ctx = typeof m.contextWindow === "number" && m.contextWindow > 0
        ? m.contextWindow
        : providerInfo.modelContextWindows?.[m.id] ?? providerInfo.contextWindow;
      bucket.entries.set(m.provider, {
        provider: m.provider,
        model: m.id,
        contextWindow: typeof ctx === "number" && ctx > 0 ? ctx : undefined,
        adapter: providerInfo.adapter,
      });
    }
  }

  const out: SameNameCandidate[] = [];
  for (const [, bucket] of buckets) {
    if (bucket.entries.size < 2) continue;
    const providerList = [...bucket.entries.values()].toSorted((a, b) => a.provider.localeCompare(b.provider));
    const windows = providerList
      .map(p => p.contextWindow)
      .filter((v): v is number => typeof v === "number" && v > 0);
    const suggestedComboId = sanitizeComboIdFromModel(bucket.displayId);
    const alreadyExists = existingIds.has(suggestedComboId.toLowerCase())
      || existingAliases.has(bucket.displayId.toLowerCase());
    out.push({
      modelId: bucket.displayId,
      suggestedComboId,
      providers: providerList,
      minContextWindow: windows.length > 0 ? Math.min(...windows) : undefined,
      alreadyExists,
    });
  }
  return out.toSorted((a, b) => {
    if (a.alreadyExists !== b.alreadyExists) return a.alreadyExists ? 1 : -1;
    if (b.providers.length !== a.providers.length) return b.providers.length - a.providers.length;
    return a.modelId.localeCompare(b.modelId);
  });
}

const EXCLUSION_REASON_KEYS: Record<string, TKey> = {
  cooldown: "routes.reason.cooldown",
  "soft-avoid": "routes.reason.softAvoid",
  disabled: "routes.reason.disabled",
  "provider-disabled": "routes.reason.disabled",
  exhausted: "routes.reason.exhausted",
  "quota-exhausted": "routes.reason.exhausted",
  "no-credit": "routes.reason.noCredit",
  reauth: "routes.reason.reauth",
  "cost-limit": "routes.reason.costLimit",
  "min-context-window": "routes.reason.contextWindow",
  "context-window": "routes.reason.contextWindow",
  "image-input": "routes.reason.imageInput",
  tools: "routes.reason.tools",
  "structured-output": "routes.reason.structuredOutput",
  "last-resort-deferred": "routes.reason.lastResortDeferred",
  metered: "routes.reason.metered",
};

export function exclusionReasonKey(code: string): TKey | null {
  return Object.hasOwn(EXCLUSION_REASON_KEYS, code) ? EXCLUSION_REASON_KEYS[code]! : null;
}

export function formatResetRelative(iso: string | undefined, now = Date.now()): string | null {
  if (!iso) return null;
  const ms = Date.parse(iso);
  if (!Number.isFinite(ms)) return null;
  const diff = ms - now;
  if (diff <= 0) return null;
  const fmtUnit = (value: number, unit: "minute" | "hour" | "day") => (
    new Intl.NumberFormat("en", { style: "unit", unit, unitDisplay: "narrow", maximumFractionDigits: 0 }).format(value)
  );
  const totalMin = Math.round(diff / 60_000);
  if (totalMin < 60) return fmtUnit(Math.max(1, totalMin), "minute");
  const hours = Math.floor(totalMin / 60);
  const mins = totalMin % 60;
  if (hours < 24) return mins > 0 ? `${fmtUnit(hours, "hour")} ${fmtUnit(mins, "minute")}` : fmtUnit(hours, "hour");
  const days = Math.floor(hours / 24);
  const remH = hours % 24;
  return remH > 0 ? `${fmtUnit(days, "day")} ${fmtUnit(remH, "hour")}` : fmtUnit(days, "day");
}

export function moveArrayItem<T>(items: readonly T[], from: number, to: number): T[] {
  if (from === to || from < 0 || to < 0 || from >= items.length || to >= items.length) return [...items];
  const next = [...items];
  const [moved] = next.splice(from, 1);
  next.splice(to, 0, moved!);
  return next;
}
