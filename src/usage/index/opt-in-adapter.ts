import { ANALYTICS_MAX_ROWS } from "../../routing/analytics";
import { decodeHistoryCursor, encodeHistoryCursor, InvalidCursorError } from "../../routing/history/cursor";
import {
  REQUEST_HISTORY_DEFAULT_PAGE_SIZE,
  REQUEST_HISTORY_MAX_PAGE_SIZE,
  RequestHistoryRowsUnavailableError,
  type RequestHistoryPage,
} from "../../routing/history/indexer";
import type { RequestHistoryFilters } from "../../routing/history/query-sql";
import type { UsageFilterIndexQuery } from "../filter-index-contract";
import { UsageLedgerSpanError } from "../ledger-lines";
import {
  readUsageLedgerRowsAtOffsets,
  scanUsageLedgerCooperatively,
  UsageLedgerRebuildRequiredError,
  validateUsageLedgerBoundary,
} from "../ledger-scanner";
import {
  normalizePersistedUsageRow,
  normalizeUsageEntryForTest,
  usageLogIdentityKey,
  usageLogPath,
  usageLogRevisionKey,
  type PersistedUsageEntry,
} from "../log";
import { createSourceFacetAccumulator } from "../source-facets";
import { snapshotConfiguredKeyIds, type UsageSourceFields, type UsageSourceFilter } from "../source-filter";
import {
  createUsageSummaryAccumulator,
  rangeWindow,
  type UsageRange,
  type UsageSummary,
  type UsageSummaryAccumulator,
  type UsageSummaryFilterInput,
  type UsageSurface,
} from "../summary";
import type { UsageTimeWindow } from "../time-range";
import {
  hydrateHistoryLocations,
  ledgerSourceFrom,
  openUnifiedSnapshot,
  resolveAdapterContext,
  toRequestHistoryMeta,
} from "./adapter-snapshot";
import {
  classifyAnalyticsRow,
  computeAnalyticsSuccessCostUsd,
  foldUnifiedRoutingAnalytics,
  hasCooldownTriggeringRecovery,
  type UnifiedRoutingAnalyticsResult,
} from "./analytics-fold";
import type { UsageIndexMeta } from "./open";
import {
  queryUsageAnalyticsRows,
  queryUsageFilterCandidates,
  queryUsageHistoryPage,
  queryUsageHistoryRowById,
  queryUsageSourceGroups,
  type UsageIndexAnalyticsRow,
} from "./query";

export const UNIFIED_USAGE_INDEX_READER_ENV = "OPENCODEX_UNIFIED_USAGE_INDEX_READER";

export interface UnifiedIndexAdapterOptions {
  enabled?: boolean;
  env?: Record<string, string | undefined>;
  configDir?: string;
  dbPath?: string;
  ledgerPath?: string;
  passive?: boolean;
}

export interface UnifiedUsageSummaryResult {
  summary: UsageSummary;
  accumulator: UsageSummaryAccumulator;
  usageIncomplete: boolean;
  usageInvalidRows: boolean;
  meta: UsageIndexMeta;
  candidateRows: number;
}

export type UnifiedSourceFacetsResult = ReturnType<ReturnType<typeof createSourceFacetAccumulator>["snapshot"]> & {
  sourceFilter: UsageSourceFilter;
  window: { since: number; until: number; timeZone: string };
  usageIncomplete: boolean;
};

export function isUnifiedUsageIndexReaderEnabled(
  options?: Pick<UnifiedIndexAdapterOptions, "enabled" | "env">,
): boolean {
  if (typeof options?.enabled === "boolean") return options.enabled;
  const raw = (options?.env ?? process.env)[UNIFIED_USAGE_INDEX_READER_ENV]?.trim().toLowerCase();
  return raw === "1" || raw === "true" || raw === "yes" || raw === "on";
}

function normalizeFilterValue(value: string | null | undefined): string | null {
  const normalized = typeof value === "string" ? value.trim().toLowerCase() : "";
  return normalized || null;
}

function normalizeExactFilterValue(value: string | null | undefined): string | null {
  const normalized = typeof value === "string" ? value.trim() : "";
  return normalized || null;
}

function normalizeSummaryFilter(filter: UsageSummaryFilterInput, window?: UsageTimeWindow) {
  const normalizedFilter = {
    provider: normalizeFilterValue(filter.provider),
    model: normalizeFilterValue(filter.model),
    apiKeyId: normalizeExactFilterValue(filter.apiKeyId),
    ...(filter.classifierStage !== undefined ? { classifierStage: filter.classifierStage } : {}),
    ...(filter.sourceFilter ? { sourceFilter: { client: filter.sourceFilter.client, device: { ...filter.sourceFilter.device } } } : {}),
    ...(filter.configuredApiKeyIds ? { configuredApiKeyIds: snapshotConfiguredKeyIds(filter.configuredApiKeyIds) } : {}),
  };
  const query: UsageFilterIndexQuery = {
    provider: normalizedFilter.provider,
    model: normalizedFilter.model,
    apiKeyId: normalizedFilter.apiKeyId,
    ...(normalizedFilter.sourceFilter ? { sourceFilter: normalizedFilter.sourceFilter } : {}),
    ...(normalizedFilter.configuredApiKeyIds ? { configuredApiKeyIds: normalizedFilter.configuredApiKeyIds } : {}),
    ...(window ? { window } : {}),
  };
  return { normalizedFilter, query };
}

async function foldSuffixAndDiagnostics(input: {
  meta: UsageIndexMeta;
  liveRevision: Parameters<typeof usageLogRevisionKey>[0];
  identityKey: string;
  validateWhenCaughtUp: boolean;
  onEntry: (entry: PersistedUsageEntry) => void;
}): Promise<{ usageIncomplete: boolean; usageInvalidRows: boolean }> {
  const provisional = input.meta.tornSuffix;
  let committedInvalid = Math.max(0, input.meta.invalidRows - (provisional === "invalid" ? 1 : 0));
  let committedOversized = Math.max(0, input.meta.oversizedRows - (provisional === "oversized" ? 1 : 0));
  let finalTorn = provisional;
  if ((input.liveRevision?.size ?? 0) > input.meta.indexedOffset) {
    const scan = await scanUsageLedgerCooperatively({
      startAtBytes: input.meta.indexedOffset,
      expectedIdentityKey: input.identityKey,
      expectedProcessedThroughDigest: input.meta.boundaryDigest,
      onEntry: input.onEntry,
    });
    finalTorn = scan.tornSuffix;
    committedInvalid += scan.invalidRows - (scan.tornSuffix === "invalid" ? 1 : 0);
    committedOversized += scan.oversizedRows - (scan.tornSuffix === "oversized" ? 1 : 0);
  } else if (input.validateWhenCaughtUp) {
    await validateUsageLedgerBoundary({
      expectedIdentityKey: input.identityKey,
      expectedRevisionKey: usageLogRevisionKey(input.liveRevision),
      expectedProcessedThroughBytes: input.meta.indexedOffset,
      expectedProcessedThroughDigest: input.meta.boundaryDigest,
      expectedFileSize: input.liveRevision?.size,
    });
  }
  return {
    usageIncomplete: committedOversized > 0 || finalTorn === "oversized",
    usageInvalidRows: committedInvalid > 0 || finalTorn === "invalid",
  };
}

export async function readUnifiedUsageSummary(
  filter: UsageSummaryFilterInput,
  options: UnifiedIndexAdapterOptions & {
    range?: UsageRange;
    surface?: UsageSurface;
    now?: number;
    window?: UsageTimeWindow;
  } = {},
): Promise<UnifiedUsageSummaryResult | null> {
  if (!isUnifiedUsageIndexReaderEnabled(options)) return null;
  const ctx = resolveAdapterContext(options);
  if (ctx.ledgerPath !== usageLogPath()) return null;
  const { normalizedFilter, query } = normalizeSummaryFilter(filter, options.window);
  for (let attempt = 0; attempt < 2; attempt += 1) {
    const snapshot = await openUnifiedSnapshot(ctx, { forceRebuild: attempt > 0, allowLag: true });
    if (!snapshot) return null;
    try {
      const reader = queryUsageFilterCandidates(snapshot.db, query, snapshot.meta);
      const accumulator = createUsageSummaryAccumulator({
        filter: normalizedFilter,
        mode: "row-unique",
        ...(options.window ? { window: options.window } : {}),
      });
      const identityKey = usageLogIdentityKey(snapshot.effectiveRevision);
      const revisionKey = usageLogRevisionKey(snapshot.effectiveRevision);
      let first = true;
      let unreadable = false;
      for (;;) {
        if (!first) await new Promise<void>(resolve => setTimeout(resolve, 0));
        const offsets = reader.nextPage();
        if (!first && offsets.length === 0) break;
        first = false;
        const rows = await readUsageLedgerRowsAtOffsets({
          offsets,
          onEntry: entry => accumulator.add(entry),
          expectedIdentityKey: identityKey,
          expectedRevisionKey: revisionKey,
          expectedProcessedThroughBytes: snapshot.meta.indexedOffset,
          expectedProcessedThroughDigest: snapshot.meta.boundaryDigest,
          expectedFileSize: snapshot.effectiveRevision?.size,
        });
        if (rows.unreadableOffsets.length > 0) {
          unreadable = true;
          break;
        }
        if (offsets.length === 0) break;
      }
      if (unreadable) {
        if (ctx.passive || attempt > 0) return null;
        continue;
      }
      if (!normalizedFilter.sourceFilter) {
        accumulator.noteLedgerSpan(snapshot.meta.minTimestamp, snapshot.meta.maxTimestamp);
      }
      const diagnostics = await foldSuffixAndDiagnostics({
        meta: snapshot.meta,
        liveRevision: snapshot.liveRevision,
        identityKey,
        validateWhenCaughtUp: reader.candidateRows === 0 || ctx.passive,
        onEntry: entry => accumulator.add(entry),
      });
      const now = options.now ?? Date.now();
      const range = options.range ?? "30d";
      const surface = options.surface ?? "all";
      return {
        summary: accumulator.summarize(range, now, surface),
        accumulator,
        usageIncomplete: diagnostics.usageIncomplete,
        usageInvalidRows: diagnostics.usageInvalidRows,
        meta: snapshot.meta,
        candidateRows: reader.candidateRows,
      };
    } catch (error) {
      if (!(error instanceof UsageLedgerRebuildRequiredError)) throw error;
      if (ctx.passive || attempt > 0) return null;
    } finally {
      snapshot.close();
    }
  }
  return null;
}

export async function readUnifiedSourceFacets(
  filter: UsageSourceFilter,
  configuredIds: readonly string[],
  options: UnifiedIndexAdapterOptions & { now?: number } = {},
): Promise<UnifiedSourceFacetsResult | null> {
  if (!isUnifiedUsageIndexReaderEnabled(options)) return null;
  const ctx = resolveAdapterContext(options);
  if (ctx.ledgerPath !== usageLogPath()) return null;
  const ids = snapshotConfiguredKeyIds(configuredIds);
  const captured: UsageSourceFilter = { client: filter.client, device: { ...filter.device } };
  const timeZone = Intl.DateTimeFormat().resolvedOptions().timeZone;
  for (let attempt = 0; attempt < 2; attempt += 1) {
    const snapshot = await openUnifiedSnapshot(ctx, { forceRebuild: attempt > 0, allowLag: true });
    if (!snapshot) return null;
    try {
      const until = options.now ?? Date.now();
      const since = rangeWindow("30d", until).since!;
      const groups = queryUsageSourceGroups(snapshot.db, { since, until }, snapshot.meta);
      if (!groups) return null;
      const accumulator = createSourceFacetAccumulator(captured, ids, { since, until });
      for (const group of groups) {
        accumulator.addGroup({
          client: (group.client ?? undefined) as UsageSourceFields["client"],
          surface: (group.surface ?? undefined) as UsageSourceFields["surface"],
          apiKeyId: group.apiKeyId ?? undefined,
          admissionKind: (group.admissionKind ?? undefined) as UsageSourceFields["admissionKind"],
        }, group.requests);
      }
      const diagnostics = await foldSuffixAndDiagnostics({
        meta: snapshot.meta,
        liveRevision: snapshot.liveRevision,
        identityKey: usageLogIdentityKey(snapshot.effectiveRevision),
        validateWhenCaughtUp: true,
        onEntry: row => accumulator.add(row),
      });
      return {
        ...accumulator.snapshot(),
        sourceFilter: captured,
        window: { since, until, timeZone },
        usageIncomplete: diagnostics.usageIncomplete || diagnostics.usageInvalidRows,
      };
    } catch (error) {
      if (!(error instanceof UsageLedgerRebuildRequiredError)) throw error;
      if (ctx.passive || attempt > 0) return null;
    } finally {
      snapshot.close();
    }
  }
  return null;
}

export async function queryUnifiedRequestHistory(
  filters: RequestHistoryFilters,
  rawCursor: string | null | undefined,
  pageSize: number | undefined,
  options: UnifiedIndexAdapterOptions = {},
): Promise<RequestHistoryPage | null> {
  if (!isUnifiedUsageIndexReaderEnabled(options)) return null;
  const cursor = decodeHistoryCursor(rawCursor);
  if (rawCursor !== null && rawCursor !== undefined && cursor === null) throw new InvalidCursorError();
  const limit = Math.min(
    Math.max(1, Math.trunc(pageSize ?? REQUEST_HISTORY_DEFAULT_PAGE_SIZE)),
    REQUEST_HISTORY_MAX_PAGE_SIZE,
  );
  const ctx = resolveAdapterContext(options);
  for (let attempt = 0; ; attempt += 1) {
    const snapshot = await openUnifiedSnapshot(ctx, { forceRebuild: attempt > 0, allowLag: false });
    if (!snapshot) return null;
    try {
      const selected = queryUsageHistoryPage(snapshot.db, filters, cursor, limit + 1, snapshot.meta);
      const hasMore = selected.length > limit;
      const rows = selected.slice(0, limit);
      const entries: PersistedUsageEntry[] = [];
      const source = ledgerSourceFrom(snapshot.effectiveRevision, ctx.ledgerPath);
      await hydrateHistoryLocations(source, rows, (entry, index) => {
        entries[index] = normalizeUsageEntryForTest(entry);
      });
      const last = rows.at(-1);
      return {
        rows: entries,
        ...(hasMore && last ? { nextCursor: encodeHistoryCursor({ t: last.timestamp, i: last.request_id }) } : {}),
        hasMore,
        meta: toRequestHistoryMeta(snapshot.meta, ctx.dbPath),
      };
    } catch (error) {
      if (!(error instanceof UsageLedgerSpanError)) throw error;
      if (ctx.passive || attempt > 0) throw new RequestHistoryRowsUnavailableError();
    } finally {
      snapshot.close();
    }
  }
}

export async function readUnifiedRequestHistoryRowById(
  requestId: string,
  options: UnifiedIndexAdapterOptions = {},
): Promise<PersistedUsageEntry | null | undefined> {
  if (!isUnifiedUsageIndexReaderEnabled(options)) return undefined;
  const ctx = resolveAdapterContext(options);
  for (let attempt = 0; ; attempt += 1) {
    const snapshot = await openUnifiedSnapshot(ctx, { forceRebuild: attempt > 0, allowLag: false });
    if (!snapshot) return undefined;
    try {
      const row = queryUsageHistoryRowById(snapshot.db, requestId, snapshot.meta);
      if (!row) return null;
      let found: PersistedUsageEntry | null = null;
      const source = ledgerSourceFrom(snapshot.effectiveRevision, ctx.ledgerPath);
      await hydrateHistoryLocations(source, [row], entry => {
        found = normalizeUsageEntryForTest(entry);
      });
      return found;
    } catch (error) {
      if (!(error instanceof UsageLedgerSpanError)) throw error;
      if (ctx.passive || attempt > 0) throw new RequestHistoryRowsUnavailableError();
    } finally {
      snapshot.close();
    }
  }
}

export async function computeUnifiedRoutingAnalytics(
  filters: Pick<RequestHistoryFilters, "provider" | "model" | "profileId" | "surface" | "from" | "to">,
  options: UnifiedIndexAdapterOptions & { maxRows?: number; now?: number } = {},
): Promise<UnifiedRoutingAnalyticsResult | null> {
  if (!isUnifiedUsageIndexReaderEnabled(options)) return null;
  const maxRows = Math.min(Math.max(1, Math.trunc(options.maxRows ?? ANALYTICS_MAX_ROWS)), ANALYTICS_MAX_ROWS);
  const ctx = resolveAdapterContext(options);
  for (let attempt = 0; ; attempt += 1) {
    const snapshot = await openUnifiedSnapshot(ctx, { forceRebuild: attempt > 0, allowLag: false });
    if (!snapshot) return null;
    try {
      const { rows, historyTruncated } = queryUsageAnalyticsRows(snapshot.db, filters, maxRows, snapshot.meta);
      const needed = rows.filter(row => {
        const kind = classifyAnalyticsRow(row);
        return kind === "success" || (kind === "failure" && row.status !== 429);
      });
      const costs = new Map<UsageIndexAnalyticsRow, number>();
      const cooldowns = new Set<UsageIndexAnalyticsRow>();
      const source = ledgerSourceFrom(snapshot.effectiveRevision, ctx.ledgerPath);
      await hydrateHistoryLocations(source, needed.map(row => row.location), (raw, index) => {
        const row = needed[index]!;
        const entry = normalizePersistedUsageRow(raw);
        if (!entry) return;
        if (classifyAnalyticsRow(row) === "failure") {
          if (hasCooldownTriggeringRecovery(entry)) cooldowns.add(row);
          return;
        }
        const cost = computeAnalyticsSuccessCostUsd(entry);
        if (cost !== null) costs.set(row, cost);
      });
      return foldUnifiedRoutingAnalytics({
        rows,
        historyTruncated,
        costs,
        cooldowns,
        generatedAt: options.now,
      });
    } catch (error) {
      if (!(error instanceof UsageLedgerSpanError)) throw error;
      if (ctx.passive || attempt > 0) throw new RequestHistoryRowsUnavailableError();
    } finally {
      snapshot.close();
    }
  }
}
