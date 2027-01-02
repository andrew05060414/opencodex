import { constants as sqliteConstants, Database } from "bun:sqlite";
import { lstatSync } from "node:fs";
import { getConfigDir } from "../../config";
import {
  assertPrivateSqliteEntryOrMissing,
  assertPrivateSqliteSidecars,
  SQLITE_SIDECAR_SUFFIXES,
  UnsafeSqlitePathError,
} from "../../lib/private-sqlite-path";
import { historyIndexPath } from "../../routing/history/schema";
import { sqliteFileUri } from "../../state/sqlite-version-probe";
import { usageFilterIndexPath } from "../filter-index-contract";
import { openUsageLedger, type UsageLedgerFile } from "../ledger-file";
import { usageLedgerBoundaryMatchesSync } from "../ledger-scanner";
import {
  persistedUsageLogIdentityMatches,
  reconcilePersistedUsageLogRevision,
  usageLogIdentityKey,
  usageLogPath,
  usageLogRevisionKey,
  type UsageLogRevision,
} from "../log";
import {
  classifyUsageIndexCompatibility,
  classifyUsageIndexDatabase,
  isUsageIndexBusyError,
  isUsageIndexCorruptError,
  readLedgerPathRevision,
  readUsageIndexMeta,
  USAGE_INDEX_DB_FILENAME,
  USAGE_INDEX_SCHEMA_VERSION,
  usageIndexPath,
  type UsageIndexCompatibilityStatus,
  type UsageIndexMeta,
} from "./open";

const READ_ONLY_URI_FLAGS = sqliteConstants.SQLITE_OPEN_READONLY | sqliteConstants.SQLITE_OPEN_URI;

export type UnifiedUsageIndexState = "current" | "missing" | "stale" | "foreign" | "busy";
export type UnifiedUsageIndexReason =
  | "schema"
  | "ledger_replaced"
  | "diagnostics"
  | "rows_missing"
  | "unreadable"
  | "unsafe_path";

export type UnifiedUsageIndexCompatibility =
  | UsageIndexCompatibilityStatus
  | "missing"
  | "foreign"
  | "corrupt"
  | "unreadable"
  | "unsafe_path"
  | "unknown";

export interface UnifiedUsageIndexFiles {
  databaseBytes: number;
  walBytes: number;
  shmBytes: number;
  journalBytes: number;
}

export interface UnifiedUsageIndexLegacyFiles {
  filterIndexPresent: boolean;
  filterIndexBytes: number;
  routingHistoryPresent: boolean;
  routingHistoryBytes: number;
}

export interface UnifiedUsageIndexHealth {
  store: typeof USAGE_INDEX_DB_FILENAME;
  readOnly: true;
  state: UnifiedUsageIndexState;
  reason: UnifiedUsageIndexReason | null;
  compatibility: UnifiedUsageIndexCompatibility;
  sizeBytes: number;
  files: UnifiedUsageIndexFiles;
  lagBytes: number | null;
  lastError: string | null;
  schemaVersion: number | null;
  minReaderVersion: number | null;
  readerVersion: number;
  rowCount: number;
  rows: {
    filter: number;
    history: number;
  };
  indexedOffset: number | null;
  builtAtMs: number | null;
  generation: string | null;
  legacyFiles: UnifiedUsageIndexLegacyFiles;
}

export interface UnifiedUsageIndexHealthOptions {
  configDir?: string;
  dbPath?: string;
  ledgerPath?: string;
}

export type StrictlyReadOnlyOpenResult =
  | { kind: "open"; db: Database; immutable: boolean; files: UnifiedUsageIndexFiles }
  | { kind: "missing"; files: UnifiedUsageIndexFiles }
  | { kind: "unsafe_path"; files: UnifiedUsageIndexFiles }
  | { kind: "empty"; files: UnifiedUsageIndexFiles }
  | { kind: "hot_journal"; files: UnifiedUsageIndexFiles }
  | { kind: "wal_without_shm"; files: UnifiedUsageIndexFiles }
  | { kind: "shm_without_wal"; files: UnifiedUsageIndexFiles }
  | { kind: "busy"; files: UnifiedUsageIndexFiles }
  | { kind: "corrupt"; files: UnifiedUsageIndexFiles }
  | { kind: "unreadable"; files: UnifiedUsageIndexFiles; detail: string };

function regularFileSize(path: string): number {
  try {
    const stat = lstatSync(path);
    if (!stat.isFile() || stat.isSymbolicLink()) return 0;
    return stat.size;
  } catch {
    return 0;
  }
}

function regularFilePresent(path: string): boolean {
  try {
    const stat = lstatSync(path);
    return stat.isFile() && !stat.isSymbolicLink();
  } catch {
    return false;
  }
}

function measureSqliteFamilyBytes(dbPath: string): number {
  let total = regularFileSize(dbPath);
  for (const suffix of SQLITE_SIDECAR_SUFFIXES) total += regularFileSize(`${dbPath}${suffix}`);
  return total;
}

function measureFiles(dbPath: string): UnifiedUsageIndexFiles {
  return {
    databaseBytes: regularFileSize(dbPath),
    walBytes: regularFileSize(`${dbPath}-wal`),
    shmBytes: regularFileSize(`${dbPath}-shm`),
    journalBytes: regularFileSize(`${dbPath}-journal`),
  };
}

function totalFileBytes(files: UnifiedUsageIndexFiles): number {
  return files.databaseBytes + files.walBytes + files.shmBytes + files.journalBytes;
}

function measureLegacyFiles(configDir: string): UnifiedUsageIndexLegacyFiles {
  const filterPath = usageFilterIndexPath(configDir);
  const historyPath = historyIndexPath(configDir);
  return {
    filterIndexPresent: regularFilePresent(filterPath),
    filterIndexBytes: measureSqliteFamilyBytes(filterPath),
    routingHistoryPresent: regularFilePresent(historyPath),
    routingHistoryBytes: measureSqliteFamilyBytes(historyPath),
  };
}

function measureLedgerBytes(ledgerPath: string): { ok: true; bytes: number } | { ok: false } {
  let ledger: UsageLedgerFile;
  try {
    ledger = openUsageLedger(ledgerPath);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return { ok: true, bytes: 0 };
    return { ok: false };
  }
  try {
    return { ok: true, bytes: ledger.storedBytes(0, ledger.revision().size) };
  } catch {
    return { ok: false };
  } finally {
    ledger.close();
  }
}

export function verifyUsageIndexDriftedBoundary(
  ledger: UsageLedgerFile,
  meta: UsageIndexMeta,
  revision: UsageLogRevision,
  recordedSize: number,
): number | null {
  const liveIdentity = usageLogIdentityKey(revision);
  let checked = revision;
  const sameLive = (candidate: UsageLogRevision | null): candidate is UsageLogRevision =>
    candidate !== null
    && candidate.path === revision.path
    && usageLogIdentityKey(candidate) === liveIdentity
    && candidate.size >= meta.indexedOffset
    && candidate.size >= recordedSize;

  for (let attempt = 0; attempt < 2; attempt += 1) {
    if (!usageLedgerBoundaryMatchesSync(ledger, meta.indexedOffset, meta.boundaryDigest)) return null;
    const afterOpened = ledger.revision();
    const afterPath = readLedgerPathRevision(revision.path);
    if (!sameLive(afterOpened) || !sameLive(afterPath)) return null;
    const checkedKey = usageLogRevisionKey(checked);
    const openedKey = usageLogRevisionKey(afterOpened);
    const pathKey = usageLogRevisionKey(afterPath);
    if (openedKey === checkedKey && pathKey === checkedKey) return afterOpened.size;
    if (openedKey !== pathKey) return null;
    checked = afterOpened;
  }
  return null;
}

export function openUsageIndexStrictlyReadOnly(dbPath: string): StrictlyReadOnlyOpenResult {
  const files = measureFiles(dbPath);
  let exists: boolean;
  try {
    exists = assertPrivateSqliteEntryOrMissing(dbPath);
    if (exists) assertPrivateSqliteSidecars(dbPath);
  } catch (error) {
    if (error instanceof UnsafeSqlitePathError) return { kind: "unsafe_path", files };
    return { kind: "unreadable", files, detail: error instanceof Error ? error.message : String(error) };
  }
  if (!exists) return { kind: "missing", files };
  if (files.databaseBytes === 0) return { kind: "empty", files };
  // Never ignore a hot rollback journal with immutable=1 or recover it from a read-only probe.
  if (files.journalBytes > 0) return { kind: "hot_journal", files };
  const walPresent = regularFilePresent(`${dbPath}-wal`);
  const shmPresent = regularFilePresent(`${dbPath}-shm`);
  // Never open mode=ro when a non-empty WAL lacks -shm: Linux materializes -shm on disk.
  if (files.walBytes > 0 && !shmPresent) return { kind: "wal_without_shm", files };
  if (!walPresent && shmPresent) return { kind: "shm_without_wal", files };

  // When both -wal and -shm exist (including PERSIST_WAL 0-byte WAL), readonly_shm preserves locks and WAL visibility with 0 writes.
  const immutable = !shmPresent;
  const uri = `${sqliteFileUri(dbPath)}?${immutable ? "immutable=1" : "readonly_shm=1"}`;
  let db: Database | undefined;
  try {
    db = new Database(uri, READ_ONLY_URI_FLAGS);
    if (!immutable) db.exec("PRAGMA busy_timeout = 0");
    db.query("SELECT 1 FROM sqlite_master LIMIT 1").get();
    return { kind: "open", db, immutable, files };
  } catch (error) {
    try { db?.close(); } catch { /* already closed */ }
    if (isUsageIndexBusyError(error)) return { kind: "busy", files };
    if (isUsageIndexCorruptError(error)) return { kind: "corrupt", files };
    return { kind: "unreadable", files, detail: error instanceof Error ? error.message : String(error) };
  }
}

function emptyHealth(
  files: UnifiedUsageIndexFiles,
  legacyFiles: UnifiedUsageIndexLegacyFiles,
  overrides: Partial<UnifiedUsageIndexHealth>,
): UnifiedUsageIndexHealth {
  return {
    store: USAGE_INDEX_DB_FILENAME,
    readOnly: true,
    state: "stale",
    reason: "unreadable",
    compatibility: "unreadable",
    sizeBytes: totalFileBytes(files),
    files,
    lagBytes: null,
    lastError: null,
    schemaVersion: null,
    minReaderVersion: null,
    readerVersion: USAGE_INDEX_SCHEMA_VERSION,
    rowCount: 0,
    rows: { filter: 0, history: 0 },
    indexedOffset: null,
    builtAtMs: null,
    generation: null,
    legacyFiles,
    ...overrides,
  };
}

function healthFromMeta(
  files: UnifiedUsageIndexFiles,
  legacyFiles: UnifiedUsageIndexLegacyFiles,
  meta: UsageIndexMeta,
  overrides: Partial<UnifiedUsageIndexHealth>,
): UnifiedUsageIndexHealth {
  return emptyHealth(files, legacyFiles, {
    schemaVersion: meta.schemaVersion > 0 ? meta.schemaVersion : null,
    minReaderVersion: meta.minReaderVersion > 0 ? meta.minReaderVersion : null,
    rowCount: Math.max(meta.filterIndexedRows, meta.historyIndexedRows),
    rows: { filter: meta.filterIndexedRows, history: meta.historyIndexedRows },
    indexedOffset: meta.indexedOffset,
    builtAtMs: meta.builtAtMs > 0 ? meta.builtAtMs : null,
    generation: meta.generation || null,
    lastError: meta.lastError || null,
    ...overrides,
  });
}

function inspectOpenedDatabase(
  db: Database,
  immutable: boolean,
  files: UnifiedUsageIndexFiles,
  legacyFiles: UnifiedUsageIndexLegacyFiles,
  ledgerPath: string,
): UnifiedUsageIndexHealth {
  let ledger: UsageLedgerFile | undefined;
  let txStarted = false;
  try {
    if (!immutable) {
      db.exec("BEGIN");
      txStarted = true;
    }
    const classification = classifyUsageIndexDatabase(db);
    if (classification === "foreign") {
      return emptyHealth(files, legacyFiles, {
        state: "foreign",
        reason: null,
        compatibility: "foreign",
        lastError: "foreign_database",
      });
    }
    if (classification === "corrupt") {
      return emptyHealth(files, legacyFiles, {
        state: "stale",
        reason: "unreadable",
        compatibility: "corrupt",
        lastError: "corrupt_database",
      });
    }
    if (classification === "fresh") {
      return emptyHealth(files, legacyFiles, {
        state: "stale",
        reason: "schema",
        compatibility: "incompatible_schema",
      });
    }

    const compatibility = classifyUsageIndexCompatibility(db);
    let meta: UsageIndexMeta | null = null;
    try { meta = readUsageIndexMeta(db); } catch { meta = null; }
    if (compatibility !== "compatible" && compatibility !== "compatible_upgrade") {
      return meta
        ? healthFromMeta(files, legacyFiles, meta, { state: "stale", reason: "schema", compatibility })
        : emptyHealth(files, legacyFiles, { state: "stale", reason: "schema", compatibility });
    }
    if (!meta) {
      return emptyHealth(files, legacyFiles, { state: "stale", reason: "unreadable", compatibility: "unreadable" });
    }

    const unreadableLedger = () => healthFromMeta(files, legacyFiles, meta, {
      state: "stale",
      reason: "unreadable",
      compatibility,
      lagBytes: null,
      lastError: "unreadable_ledger",
    });

    let revision: UsageLogRevision | null = null;
    try {
      ledger = openUsageLedger(ledgerPath);
      revision = ledger.revision();
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") return unreadableLedger();
    }
    if (!ledger || !revision) {
      return meta.revision
        ? healthFromMeta(files, legacyFiles, meta, { state: "stale", reason: "ledger_replaced", compatibility })
        : healthFromMeta(files, legacyFiles, meta, { state: "current", reason: null, compatibility, lagBytes: 0 });
    }

    const reconciled = reconcilePersistedUsageLogRevision(meta.revision, revision);
    const devDrifted = meta.revision !== null && reconciled !== null && meta.revision.dev !== reconciled.dev;
    const recordedSize = meta.revision?.size ?? 0;
    if (
      !persistedUsageLogIdentityMatches(meta.revision, revision)
      || revision.size < meta.indexedOffset
      || revision.size < recordedSize
      || (revision.size === recordedSize && usageLogRevisionKey(reconciled) !== usageLogRevisionKey(revision))
    ) {
      return healthFromMeta(files, legacyFiles, meta, { state: "stale", reason: "ledger_replaced", compatibility });
    }

    let verifiedSize: number | null;
    try {
      verifiedSize = devDrifted
        ? verifyUsageIndexDriftedBoundary(ledger, meta, revision, recordedSize)
        : revision.size;
    } catch {
      return unreadableLedger();
    }
    if (verifiedSize === null) {
      return healthFromMeta(files, legacyFiles, meta, { state: "stale", reason: "ledger_replaced", compatibility });
    }
    if (meta.tornSuffix === "unknown" && (meta.invalidRows > 0 || meta.oversizedRows > 0)) {
      return healthFromMeta(files, legacyFiles, meta, { state: "stale", reason: "diagnostics", compatibility });
    }
    if (
      (meta.filterIndexedRows > 0 || meta.historyIndexedRows > 0)
      && db.query("SELECT 1 AS present FROM usage_rows LIMIT 1").get() === null
    ) {
      return healthFromMeta(files, legacyFiles, meta, { state: "stale", reason: "rows_missing", compatibility });
    }
    let lagBytes: number;
    try {
      lagBytes = ledger.storedBytes(meta.indexedOffset, verifiedSize);
    } catch {
      return unreadableLedger();
    }
    return healthFromMeta(files, legacyFiles, meta, {
      state: "current",
      reason: null,
      compatibility,
      lagBytes,
    });
  } catch (error) {
    if (isUsageIndexBusyError(error)) {
      return emptyHealth(files, legacyFiles, {
        state: "busy",
        reason: null,
        compatibility: "unknown",
        lastError: "database_busy",
      });
    }
    return emptyHealth(files, legacyFiles, {
      state: "stale",
      reason: "unreadable",
      compatibility: isUsageIndexCorruptError(error) ? "corrupt" : "unreadable",
      lastError: isUsageIndexCorruptError(error) ? "corrupt_database" : "unreadable_database",
    });
  } finally {
    ledger?.close();
    if (txStarted) {
      try { db.exec("ROLLBACK"); } catch { /* no active transaction */ }
    }
  }
}

export function readUnifiedUsageIndexHealth(options: UnifiedUsageIndexHealthOptions = {}): UnifiedUsageIndexHealth {
  const configDir = options.configDir ?? getConfigDir();
  const dbPath = options.dbPath ?? usageIndexPath(configDir);
  const ledgerPath = options.ledgerPath ?? usageLogPath(configDir);
  const legacyFiles = measureLegacyFiles(configDir);
  const opened = openUsageIndexStrictlyReadOnly(dbPath);
  switch (opened.kind) {
    case "missing": {
      const measured = measureLedgerBytes(ledgerPath);
      return emptyHealth(opened.files, legacyFiles, {
        state: "missing",
        reason: null,
        compatibility: "missing",
        lagBytes: measured.ok ? measured.bytes : null,
        lastError: measured.ok ? null : "unreadable_ledger",
      });
    }
    case "unsafe_path":
      return emptyHealth(opened.files, legacyFiles, {
        state: "stale",
        reason: "unsafe_path",
        compatibility: "unsafe_path",
        lastError: "unsafe_path",
      });
    case "empty":
      return emptyHealth(opened.files, legacyFiles, {
        state: "stale",
        reason: "unreadable",
        compatibility: "unreadable",
        lastError: "empty_database",
      });
    case "hot_journal":
      return emptyHealth(opened.files, legacyFiles, {
        state: "stale",
        reason: "unreadable",
        compatibility: "unreadable",
        lastError: "hot_journal",
      });
    case "wal_without_shm":
      return emptyHealth(opened.files, legacyFiles, {
        state: "stale",
        reason: "unreadable",
        compatibility: "unreadable",
        lastError: "wal_without_shm",
      });
    case "shm_without_wal":
      return emptyHealth(opened.files, legacyFiles, {
        state: "stale",
        reason: "unreadable",
        compatibility: "unreadable",
        lastError: "shm_without_wal",
      });
    case "busy":
      return emptyHealth(opened.files, legacyFiles, {
        state: "busy",
        reason: null,
        compatibility: "unknown",
        lastError: "database_busy",
      });
    case "corrupt":
      return emptyHealth(opened.files, legacyFiles, {
        state: "stale",
        reason: "unreadable",
        compatibility: "corrupt",
        lastError: "corrupt_database",
      });
    case "unreadable":
      return emptyHealth(opened.files, legacyFiles, {
        state: "stale",
        reason: "unreadable",
        compatibility: "unreadable",
        lastError: "unreadable_database",
      });
    case "open":
      try {
        return inspectOpenedDatabase(opened.db, opened.immutable, opened.files, legacyFiles, ledgerPath);
      } finally {
        opened.db.close();
      }
  }
}

export function formatUnifiedUsageIndexHealthLines(health: UnifiedUsageIndexHealth): string[] {
  return [
    `Unified usage index (${health.store}, read-only)`,
    `  state:          ${health.state}${health.reason ? ` (${health.reason})` : ""}`,
    `  compatibility:  ${health.compatibility}`,
    `  schema version: ${health.schemaVersion ?? "none"} (reader v${health.readerVersion})`,
    `  row count:      ${health.rowCount} (filter=${health.rows.filter}, history=${health.rows.history})`,
    `  size bytes:     ${health.sizeBytes}`,
    `  lag bytes:      ${health.lagBytes ?? "unknown"}`,
    `  last error:     ${health.lastError ?? "none"}`,
  ];
}
