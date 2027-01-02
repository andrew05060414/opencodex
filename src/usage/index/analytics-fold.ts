import type { PersistedUsageEntry } from "../log";
import { computeEntryCost } from "../summary";
import type { UsageIndexAnalyticsRow } from "./query";

export type UnifiedAnalyticsConfidence = "high" | "medium" | "low";

export interface UnifiedAnalyticsBreakdownRow {
  provider: string;
  model: string;
  accountRef?: string;
  profileId?: string;
  requests: number;
  successes: number;
  failures: number;
  cancelled: number;
  successRate: number | null;
  p50DurationMs?: number;
  estimatedCostUsdPerSuccessfulRequest?: number | null;
}

export interface UnifiedAnalyticsProfileRow {
  profileId: string;
  profileRevision?: string;
  requests: number;
  successes: number;
  failures: number;
  fallbacks: number;
  successRate: number | null;
}

export interface UnifiedRoutingAnalyticsResult {
  generatedAt: number;
  totalRequests: number;
  scannedRows: number;
  historyTruncated: boolean;
  confidence: UnifiedAnalyticsConfidence | null;
  successRate: number | null;
  failureRate: number | null;
  cancelledRate: number | null;
  fallbackRate: number | null;
  totalAttempts: number;
  averageAttemptsPerRequest: number | null;
  incompleteStreamRate: number | null;
  cooldownTriggeringFailures: number;
  durationMs: {
    p50?: number;
    p95?: number;
    p99?: number;
    sampleCount: number;
  };
  firstOutputMs: {
    p50?: number;
    p95?: number;
    p99?: number;
    sampleCount: number;
    coverage: number | null;
  };
  estimatedCostUsdPerSuccessfulRequest: number | null;
  estimatedCostUsdTotalSuccessful: number | null;
  usageCoverage: number | null;
  priceCoverage: number | null;
  breakdown: UnifiedAnalyticsBreakdownRow[];
  profileBreakdown: UnifiedAnalyticsProfileRow[];
}

interface Bucket extends UnifiedAnalyticsBreakdownRow {
  durations: number[];
  costUsdSum: number;
  costRows: number;
}

const COOLDOWN_RECOVERY_KINDS = new Set([
  "rate-limit-429",
  "key-401",
  "key-429",
  "oauth-401",
  "oauth-account-403",
  "anthropic-oauth-429",
  "oauth-account-429",
  "oauth-account-402",
]);

function percentile(sorted: number[], p: number): number | undefined {
  if (sorted.length === 0) return undefined;
  const index = Math.max(0, Math.ceil((p / 100) * sorted.length) - 1);
  return sorted[Math.min(index, sorted.length - 1)];
}

export function classifyAnalyticsRow(row: UsageIndexAnalyticsRow): "success" | "failure" | "cancelled" {
  if (row.closeReason === "client_cancel" || row.status === 499) return "cancelled";
  if (row.terminalStatus === "incomplete") return "failure";
  if (row.terminalStatus && row.terminalStatus !== "completed") return "failure";
  if (row.status >= 400) return "failure";
  return "success";
}

export function hasCooldownTriggeringRecovery(entry: PersistedUsageEntry): boolean {
  if (!Array.isArray(entry.attempts)) return false;
  return entry.attempts.some((attempt: unknown) => {
    if (!attempt || typeof attempt !== "object") return false;
    const recoveryKinds = (attempt as { recoveryKinds?: unknown }).recoveryKinds;
    return Array.isArray(recoveryKinds)
      && recoveryKinds.some(kind => typeof kind === "string" && COOLDOWN_RECOVERY_KINDS.has(kind));
  });
}

export function computeAnalyticsSuccessCostUsd(entry: PersistedUsageEntry): number | null {
  const { isPriced, costTotal } = computeEntryCost(entry);
  return isPriced ? costTotal : null;
}

function finalizeBreakdown(byKey: Map<string, Bucket>): UnifiedAnalyticsBreakdownRow[] {
  return [...byKey.values()].map(bucket => {
    const sorted = bucket.durations.sort((a, b) => a - b);
    const p50DurationMs = percentile(sorted, 50);
    return {
      provider: bucket.provider,
      model: bucket.model,
      ...(bucket.accountRef ? { accountRef: bucket.accountRef } : {}),
      ...(bucket.profileId ? { profileId: bucket.profileId } : {}),
      requests: bucket.requests,
      successes: bucket.successes,
      failures: bucket.failures,
      cancelled: bucket.cancelled,
      successRate: bucket.requests > 0 ? bucket.successes / bucket.requests : null,
      ...(p50DurationMs !== undefined ? { p50DurationMs } : {}),
      ...(bucket.requests > 0
        ? {
            estimatedCostUsdPerSuccessfulRequest: bucket.costRows > 0
              ? bucket.costUsdSum / bucket.costRows
              : null,
          }
        : {}),
    };
  }).sort((a, b) => b.requests - a.requests);
}

function finalizeProfileBreakdown(byProfile: Map<string, UnifiedAnalyticsProfileRow>): UnifiedAnalyticsProfileRow[] {
  return [...byProfile.values()].map(profile => ({
    ...profile,
    successRate: profile.requests > 0 ? profile.successes / profile.requests : null,
  })).sort((a, b) => b.requests - a.requests);
}

function recordBreakdownRow(
  byKey: Map<string, Bucket>,
  row: UsageIndexAnalyticsRow,
  kind: "success" | "failure" | "cancelled",
  rowCostUsd: number | null,
): void {
  const key = `${row.provider}\0${row.model}\0${row.apiKeyId ?? ""}\0${row.profileId ?? ""}`;
  let bucket = byKey.get(key);
  if (!bucket) {
    bucket = {
      provider: row.provider,
      model: row.model,
      ...(row.apiKeyId ? { accountRef: row.apiKeyId } : {}),
      ...(row.profileId ? { profileId: row.profileId } : {}),
      requests: 0,
      successes: 0,
      failures: 0,
      cancelled: 0,
      successRate: null,
      durations: [],
      costUsdSum: 0,
      costRows: 0,
    };
    byKey.set(key, bucket);
  }
  bucket.requests += 1;
  if (kind === "success") bucket.successes += 1;
  else if (kind === "failure") bucket.failures += 1;
  else bucket.cancelled += 1;
  bucket.durations.push(row.durationMs);
  if (rowCostUsd !== null) {
    bucket.costUsdSum += rowCostUsd;
    bucket.costRows += 1;
  }
}

function recordProfileRow(
  byProfile: Map<string, UnifiedAnalyticsProfileRow>,
  row: UsageIndexAnalyticsRow,
  kind: "success" | "failure" | "cancelled",
  fallback: boolean,
): void {
  if (!row.profileId) return;
  let profile = byProfile.get(row.profileId);
  if (!profile) {
    profile = {
      profileId: row.profileId,
      ...(row.profileRevision ? { profileRevision: row.profileRevision } : {}),
      requests: 0,
      successes: 0,
      failures: 0,
      fallbacks: 0,
      successRate: null,
    };
    byProfile.set(row.profileId, profile);
  }
  profile.requests += 1;
  if (kind === "success") profile.successes += 1;
  else if (kind === "failure") profile.failures += 1;
  if (fallback) profile.fallbacks += 1;
}

export function foldUnifiedRoutingAnalytics(input: {
  rows: readonly UsageIndexAnalyticsRow[];
  historyTruncated: boolean;
  costs: ReadonlyMap<UsageIndexAnalyticsRow, number>;
  cooldowns: ReadonlySet<UsageIndexAnalyticsRow>;
  generatedAt?: number;
}): UnifiedRoutingAnalyticsResult {
  let successes = 0;
  let failures = 0;
  let cancelled = 0;
  let fallbacks = 0;
  let totalAttempts = 0;
  let incompleteStreams = 0;
  let cooldownFailures = 0;
  let usageReported = 0;
  let costTotalUsd = 0;
  let costCount = 0;
  const durations: number[] = [];
  const firstOutputs: number[] = [];
  const byKey = new Map<string, Bucket>();
  const byProfile = new Map<string, UnifiedAnalyticsProfileRow>();

  for (const row of input.rows) {
    const kind = classifyAnalyticsRow(row);
    const fallback = row.attemptCount > 1;
    if (kind === "success") successes += 1;
    else if (kind === "failure") failures += 1;
    else cancelled += 1;
    if (fallback) fallbacks += 1;
    totalAttempts += row.attemptCount;
    if (row.terminalStatus === "incomplete") incompleteStreams += 1;
    durations.push(row.durationMs);
    if (row.firstOutputMs !== null && row.firstOutputMs >= 0) firstOutputs.push(row.firstOutputMs);
    if (row.usageStatus !== "unreported") usageReported += 1;

    const rowCostUsd = input.costs.get(row) ?? null;
    if (rowCostUsd !== null) {
      costTotalUsd += rowCostUsd;
      costCount += 1;
    }
    if (kind === "failure" && (row.status === 429 || input.cooldowns.has(row))) cooldownFailures += 1;
    recordBreakdownRow(byKey, row, kind, rowCostUsd);
    recordProfileRow(byProfile, row, kind, fallback);
  }

  durations.sort((a, b) => a - b);
  firstOutputs.sort((a, b) => a - b);
  const total = input.rows.length;
  const rate = (count: number): number | null => (total > 0 ? count / total : null);
  const p50 = percentile(durations, 50);
  const p95 = percentile(durations, 95);
  const p99 = percentile(durations, 99);
  const fp50 = percentile(firstOutputs, 50);
  const fp95 = percentile(firstOutputs, 95);
  const fp99 = percentile(firstOutputs, 99);
  const confidence: UnifiedAnalyticsConfidence | null = total === 0
    ? null
    : total >= 100 ? "high" : total >= 20 ? "medium" : "low";

  return {
    generatedAt: input.generatedAt ?? Date.now(),
    totalRequests: total,
    scannedRows: total,
    historyTruncated: input.historyTruncated,
    confidence,
    successRate: rate(successes),
    failureRate: rate(failures),
    cancelledRate: rate(cancelled),
    fallbackRate: rate(fallbacks),
    totalAttempts,
    averageAttemptsPerRequest: total > 0 ? totalAttempts / total : null,
    incompleteStreamRate: rate(incompleteStreams),
    cooldownTriggeringFailures: cooldownFailures,
    durationMs: {
      ...(p50 !== undefined ? { p50 } : {}),
      ...(p95 !== undefined ? { p95 } : {}),
      ...(p99 !== undefined ? { p99 } : {}),
      sampleCount: durations.length,
    },
    firstOutputMs: {
      ...(fp50 !== undefined ? { p50: fp50 } : {}),
      ...(fp95 !== undefined ? { p95: fp95 } : {}),
      ...(fp99 !== undefined ? { p99: fp99 } : {}),
      sampleCount: firstOutputs.length,
      coverage: total > 0 ? firstOutputs.length / total : null,
    },
    estimatedCostUsdPerSuccessfulRequest: costCount > 0 ? costTotalUsd / costCount : null,
    estimatedCostUsdTotalSuccessful: costCount > 0 ? costTotalUsd : null,
    usageCoverage: total > 0 ? usageReported / total : null,
    priceCoverage: successes > 0 ? costCount / successes : null,
    breakdown: finalizeBreakdown(byKey),
    profileBreakdown: finalizeProfileBreakdown(byProfile),
  };
}
