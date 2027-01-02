import type { Database } from "bun:sqlite";
import { getConfigDir } from "../../config";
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
  classifyUsageIndexDatabase,
  isUsageIndexBusyError,
  readLedgerPathRevision,
  readUsageIndexMeta,
  usageIndexPath,
  usageIndexSchemaIsCurrent,
  type UsageIndexMeta,
} from "./open";
import { openUsageIndexStrictlyReadOnly } from "./unified-health";

export type UsageIndexHealth =
  | { state: "missing"; ledgerBytes: number }
  | { state: "foreign" }
  | { state: "busy" }
  | { state: "stale"; reason: "schema" | "ledger_replaced" | "diagnostics" | "rows_missing" | "unreadable" }
  | { state: "current"; lagBytes: number; meta: UsageIndexMeta };

export interface UsageIndexIntegrityReport {
  ok: boolean;
  detail: string;
}

export function listUsageIndexIndexes(db: Database): string[] {
  const rows = db.query(
    "SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%' ORDER BY name",
  ).all() as Array<{ name: string }>;
  return rows.map(row => row.name);
}

export function verifyUsageIndexIntegrity(dbPath = usageIndexPath()): UsageIndexIntegrityReport {
  const opened = openUsageIndexStrictlyReadOnly(dbPath);
  if (opened.kind === "missing") return { ok: false, detail: "missing" };
  if (opened.kind !== "open") return { ok: false, detail: opened.kind };
  try {
    const row = opened.db.query("PRAGMA quick_check").get() as { quick_check?: string } | null;
    const detail = row?.quick_check ?? "unknown";
    return { ok: detail === "ok", detail };
  } catch (error) {
    return { ok: false, detail: error instanceof Error ? error.message : String(error) };
  } finally {
    opened.db.close();
  }
}

function verifyHealthDriftedBoundary(
  ledger: UsageLedgerFile,
  meta: UsageIndexMeta,
  revision: UsageLogRevision,
  recordedSize: number,
): number | null {
  const liveIdentity = usageLogIdentityKey(revision);
  let checkedRevision = revision;
  const sameLive = (candidate: UsageLogRevision | null): candidate is UsageLogRevision =>
    candidate !== null && candidate.path === revision.path && usageLogIdentityKey(candidate) === liveIdentity
    && candidate.size >= meta.indexedOffset && candidate.size >= recordedSize;

  for (let attempt = 0; attempt < 2; attempt += 1) {
    if (!usageLedgerBoundaryMatchesSync(ledger, meta.indexedOffset, meta.boundaryDigest)) return null;
    const afterOpened = ledger.revision();
    const afterPath = readLedgerPathRevision(revision.path);
    if (!sameLive(afterOpened) || !sameLive(afterPath)) return null;
    const checkedKey = usageLogRevisionKey(checkedRevision);
    const afterOpenedKey = usageLogRevisionKey(afterOpened);
    const afterPathKey = usageLogRevisionKey(afterPath);
    if (afterOpenedKey === checkedKey && afterPathKey === checkedKey) return afterOpened.size;
    if (afterOpenedKey !== afterPathKey) return null;
    checkedRevision = afterOpened;
  }
  return null;
}

function ledgerBytesForPath(ledgerPath: string): number | null {
  let ledger: UsageLedgerFile;
  try {
    ledger = openUsageLedger(ledgerPath);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return 0;
    return null;
  }
  try {
    return ledger.storedBytes(0, ledger.revision().size);
  } catch {
    return null;
  } finally {
    ledger.close();
  }
}

function inspectOpenedUsageIndex(db: Database, ledgerPath: string): UsageIndexHealth {
  let ledger: UsageLedgerFile | undefined;
  try {
    const classification = classifyUsageIndexDatabase(db);
    if (classification === "foreign") return { state: "foreign" };
    if (classification === "corrupt") return { state: "stale", reason: "unreadable" };
    if (classification === "fresh" || !usageIndexSchemaIsCurrent(db)) return { state: "stale", reason: "schema" };
    const meta = readUsageIndexMeta(db);
    try {
      ledger = openUsageLedger(ledgerPath);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
    }
    const revision = ledger?.revision() ?? null;
    if (!ledger || !revision) {
      return meta.revision ? { state: "stale", reason: "ledger_replaced" } : { state: "current", lagBytes: 0, meta };
    }
    const reconciled = reconcilePersistedUsageLogRevision(meta.revision, revision);
    const devDrifted = meta.revision !== null && reconciled !== null && meta.revision.dev !== reconciled.dev;
    const recordedSize = meta.revision?.size ?? 0;
    if (!persistedUsageLogIdentityMatches(meta.revision, revision)
      || revision.size < meta.indexedOffset
      || revision.size < recordedSize
      || (revision.size === recordedSize && usageLogRevisionKey(reconciled) !== usageLogRevisionKey(revision))) {
      return { state: "stale", reason: "ledger_replaced" };
    }
    const verifiedSize = devDrifted
      ? verifyHealthDriftedBoundary(ledger, meta, revision, recordedSize)
      : revision.size;
    if (verifiedSize === null) return { state: "stale", reason: "ledger_replaced" };
    if (meta.tornSuffix === "unknown" && (meta.invalidRows > 0 || meta.oversizedRows > 0)) {
      return { state: "stale", reason: "diagnostics" };
    }
    if ((meta.filterIndexedRows > 0 || meta.historyIndexedRows > 0)
      && db.query("SELECT 1 AS present FROM usage_rows LIMIT 1").get() === null) {
      return { state: "stale", reason: "rows_missing" };
    }
    return { state: "current", lagBytes: ledger.storedBytes(meta.indexedOffset, verifiedSize), meta };
  } finally {
    ledger?.close();
  }
}

export function inspectUsageIndexHealth(options: {
  configDir?: string;
  dbPath?: string;
  ledgerPath?: string;
} = {}): UsageIndexHealth {
  const configDir = options.configDir ?? getConfigDir();
  const dbPath = options.dbPath ?? usageIndexPath(configDir);
  const ledgerPath = options.ledgerPath ?? usageLogPath(configDir);
  const opened = openUsageIndexStrictlyReadOnly(dbPath);
  if (opened.kind === "missing") {
    const ledgerBytes = ledgerBytesForPath(ledgerPath);
    return ledgerBytes === null
      ? { state: "stale", reason: "unreadable" }
      : { state: "missing", ledgerBytes };
  }
  if (opened.kind === "busy") return { state: "busy" };
  if (opened.kind !== "open") return { state: "stale", reason: "unreadable" };
  const { db, immutable } = opened;
  let txStarted = false;
  try {
    if (!immutable) {
      db.exec("BEGIN");
      txStarted = true;
    }
    return inspectOpenedUsageIndex(db, ledgerPath);
  } catch (error) {
    return isUsageIndexBusyError(error) ? { state: "busy" } : { state: "stale", reason: "unreadable" };
  } finally {
    if (txStarted) {
      try { db.exec("ROLLBACK"); } catch { /* no active transaction */ }
    }
    db.close();
  }
}
