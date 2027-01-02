import type { Database } from "bun:sqlite";
import { getConfigDir } from "../../config";
import { isPassiveRead } from "../../lib/passive-read";
import type { RequestHistoryIndexMeta } from "../../routing/history/indexer";
import type { HistoryRowLocation } from "../../routing/history/query-sql";
import { openUsageLedger } from "../ledger-file";
import { readUsageLedgerLines, usageLedgerLineHash, UsageLedgerSpanError, type UsageLedgerSource } from "../ledger-lines";
import {
  persistedUsageLogIdentityMatches,
  reconcilePersistedUsageLogRevision,
  usageLogPath,
  usageLogRevisionKey,
  type PersistedUsageEntry,
  type UsageLogRevision,
} from "../log";
import {
  classifyUsageIndexDatabase,
  openUsageIndexForRead,
  readLedgerPathRevision,
  readUsageIndexMeta,
  usageIndexPath,
  usageIndexSchemaIsCurrent,
  type UsageIndexMeta,
} from "./open";
import { rebuildUsageIndex, refreshUsageIndex } from "./rebuild";
import { openUsageIndexStrictlyReadOnly, verifyUsageIndexDriftedBoundary } from "./unified-health";

interface ResolvedAdapterContext {
  configDir: string;
  dbPath: string;
  ledgerPath: string;
  passive: boolean;
}

interface OpenedUnifiedSnapshot {
  db: Database;
  meta: UsageIndexMeta;
  liveRevision: UsageLogRevision | null;
  effectiveRevision: UsageLogRevision | null;
  close(): void;
}

export function resolveAdapterContext(options: {
  configDir?: string;
  dbPath?: string;
  ledgerPath?: string;
  passive?: boolean;
}): ResolvedAdapterContext {
  const configDir = options.configDir ?? getConfigDir();
  return {
    configDir,
    dbPath: options.dbPath ?? usageIndexPath(configDir),
    ledgerPath: options.ledgerPath ?? usageLogPath(configDir),
    passive: options.passive ?? isPassiveRead(),
  };
}

export function toRequestHistoryMeta(meta: UsageIndexMeta, dbPath: string): RequestHistoryIndexMeta {
  return {
    schemaVersion: meta.schemaVersion,
    dbPath,
    sourceSize: meta.revision?.size ?? 0,
    sourceMtimeMs: meta.revision?.mtimeMs ?? 0,
    indexedOffset: meta.indexedOffset,
    indexedRows: meta.historyIndexedRows,
    builtAtMs: meta.builtAtMs,
    lastError: meta.lastError || null,
  };
}

function openSnapshotHandle(dbPath: string, passive: boolean): Database | null {
  const strict = openUsageIndexStrictlyReadOnly(dbPath);
  if (strict.kind === "open") return strict.db;
  if (passive || strict.kind !== "wal_without_shm") return null;
  try {
    return openUsageIndexForRead(dbPath);
  } catch {
    return null;
  }
}

function validateSnapshotFreshness(
  db: Database,
  meta: UsageIndexMeta,
  liveRevision: UsageLogRevision | null,
  ledgerPath: string,
  options: { passive: boolean; allowLag: boolean },
): { valid: boolean; effectiveRevision: UsageLogRevision | null } {
  if (!persistedUsageLogIdentityMatches(meta.revision, liveRevision)) {
    return { valid: false, effectiveRevision: null };
  }
  if (meta.tornSuffix === "unknown" && (meta.invalidRows > 0 || meta.oversizedRows > 0)) {
    return { valid: false, effectiveRevision: null };
  }
  if (
    (meta.filterIndexedRows > 0 || meta.historyIndexedRows > 0)
    && db.query("SELECT 1 AS present FROM usage_rows LIMIT 1").get() === null
  ) {
    return { valid: false, effectiveRevision: null };
  }
  if (!liveRevision) {
    return meta.revision
      ? { valid: false, effectiveRevision: null }
      : { valid: true, effectiveRevision: null };
  }
  const reconciled = reconcilePersistedUsageLogRevision(meta.revision, liveRevision);
  const recordedSize = meta.revision?.size ?? 0;
  if (
    liveRevision.size < meta.indexedOffset
    || liveRevision.size < recordedSize
    || (liveRevision.size === recordedSize && usageLogRevisionKey(reconciled) !== usageLogRevisionKey(liveRevision))
  ) {
    return { valid: false, effectiveRevision: null };
  }
  if (options.passive && !options.allowLag && liveRevision.size > meta.indexedOffset) {
    return { valid: false, effectiveRevision: null };
  }
  const devDrifted = meta.revision !== null && reconciled !== null && meta.revision.dev !== reconciled.dev;
  if (devDrifted) {
    let ledger;
    try { ledger = openUsageLedger(ledgerPath); } catch { return { valid: false, effectiveRevision: null }; }
    try {
      if (verifyUsageIndexDriftedBoundary(ledger, meta, liveRevision, recordedSize) === null) {
        return { valid: false, effectiveRevision: null };
      }
    } finally {
      ledger.close();
    }
  }
  return { valid: true, effectiveRevision: reconciled ?? meta.revision };
}

export async function openUnifiedSnapshot(
  ctx: ResolvedAdapterContext,
  options: { forceRebuild?: boolean; allowLag?: boolean } = {},
): Promise<OpenedUnifiedSnapshot | null> {
  if (!ctx.passive) {
    if (options.forceRebuild) {
      await rebuildUsageIndex({ configDir: ctx.configDir, dbPath: ctx.dbPath, ledgerPath: ctx.ledgerPath });
    } else {
      await refreshUsageIndex({ configDir: ctx.configDir, dbPath: ctx.dbPath, ledgerPath: ctx.ledgerPath });
    }
  }
  const db = openSnapshotHandle(ctx.dbPath, ctx.passive);
  if (!db) return null;
  try {
    if (classifyUsageIndexDatabase(db) !== "ours" || !usageIndexSchemaIsCurrent(db)) {
      db.close();
      return null;
    }
    const meta = readUsageIndexMeta(db);
    const liveRevision = readLedgerPathRevision(ctx.ledgerPath);
    const freshness = validateSnapshotFreshness(db, meta, liveRevision, ctx.ledgerPath, {
      passive: ctx.passive,
      allowLag: options.allowLag ?? false,
    });
    if (!freshness.valid) {
      db.close();
      return null;
    }
    return {
      db,
      meta,
      liveRevision,
      effectiveRevision: freshness.effectiveRevision,
      close: () => db.close(),
    };
  } catch {
    try { db.close(); } catch { /* already closed */ }
    return null;
  }
}

export function ledgerSourceFrom(revision: UsageLogRevision | null, ledgerPath: string): UsageLedgerSource | null {
  if (!revision) return null;
  return {
    path: ledgerPath,
    dev: revision.dev,
    ino: revision.ino,
    birthtimeMs: revision.birthtimeMs,
  };
}

export async function hydrateHistoryLocations(
  source: UsageLedgerSource | null,
  locations: readonly HistoryRowLocation[],
  onEntry: (entry: PersistedUsageEntry, index: number) => void,
): Promise<void> {
  if (locations.length === 0) return;
  if (!source) throw new UsageLedgerSpanError("usage log is missing");
  await readUsageLedgerLines(
    source,
    locations.map(row => ({ offset: row.byte_offset, length: row.byte_length })),
    (line, index) => {
      const row = locations[index]!;
      if (usageLedgerLineHash(line) !== row.line_hash) {
        throw new UsageLedgerSpanError("a recorded row was rewritten");
      }
      let entry: PersistedUsageEntry | null = null;
      try { entry = JSON.parse(line.toString("utf-8")) as PersistedUsageEntry; } catch { /* checked below */ }
      if (entry?.requestId !== row.request_id) {
        throw new UsageLedgerSpanError("a recorded row holds another request");
      }
      onEntry(entry, index);
    },
  );
}
