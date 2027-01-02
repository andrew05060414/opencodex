import { Database } from "bun:sqlite";
import { chmodSync, existsSync, lstatSync, realpathSync } from "node:fs";
import { join, resolve } from "node:path";
import {
  assertPrivateSqliteEntryOrMissing,
  assertPrivateSqliteSidecars,
  preparePrivateSqliteDatabase,
  SQLITE_SIDECAR_SUFFIXES,
} from "../lib/private-sqlite-path";
import { acquireSpendLedgerOwner } from "../lib/spend-ledger-owner";
import { assertNotRealHomeUnderTest } from "../lib/test-home-guard";
import { listCredentialRecords, type CredentialRecordRead } from "../oauth/credential-protocol/wal";
import { acquireHomeLease, recordLockPaths } from "../runtime/home-lease";
import type { EngineId } from "./journal.mjs";

const CREDENTIAL_ENGINE_FILENAME = "credential-engine.sqlite";

interface CredentialEngineOwnerRow {
  ownerEngine: EngineId;
  writerEpoch: number;
  attempt: string;
  updatedAt: number;
}

interface OwnershipHandoffResult {
  ok: boolean;
  idempotent: boolean;
  rollbackRequired: boolean;
  code: string | null;
  message: string | null;
  ownerEngine: EngineId | null;
  previousEngine: EngineId | null;
  writerEpoch: number | null;
  pendingWalCount: number;
  rotatedWalCount: number;
}

interface OwnershipHandoffOptions {
  home: string;
  targetEngine: EngineId;
  attempt: string;
  direction?: "forward" | "rollback";
  now?: () => number;
  recoverWal?: (home: string, records: Exclude<CredentialRecordRead, { kind: "absent" }>[]) => void | Promise<void>;
  onAfterEpochBump?: (epoch: number) => void | Promise<void>;
}

function canonicalHomeDir(home: string): string {
  const requested = resolve(home);
  assertNotRealHomeUnderTest(requested);
  try { return realpathSync.native(requested); } catch { return requested; }
}

function openCredentialEngineDb(home: string, create: boolean): Database {
  const path = join(home, CREDENTIAL_ENGINE_FILENAME);
  assertPrivateSqliteEntryOrMissing(path);
  assertPrivateSqliteSidecars(path);
  if (create) {
    recordLockPaths(home, [path, ...SQLITE_SIDECAR_SUFFIXES.map(suffix => path + suffix)]);
    preparePrivateSqliteDatabase(path);
    if (process.platform !== "win32" && (lstatSync(path).mode & 0o777) !== 0o600) {
      chmodSync(path, 0o600);
    }
  }
  const db = new Database(path, create ? { create: true } : { readwrite: true, create: false });
  db.exec("PRAGMA busy_timeout = 1000");
  if (create) {
    db.exec("PRAGMA journal_mode = DELETE");
    db.exec(
      "CREATE TABLE IF NOT EXISTS credential_engine_owner ("
      + "singleton INTEGER PRIMARY KEY CHECK (singleton = 1), "
      + "owner_engine TEXT NOT NULL CHECK (owner_engine IN ('ts', 'rust')), "
      + "writer_epoch INTEGER NOT NULL, "
      + "attempt TEXT NOT NULL, "
      + "updated_at INTEGER NOT NULL)",
    );
  }
  return db;
}

function readOwnerRow(db: Database): CredentialEngineOwnerRow | null {
  const exists = db.query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'credential_engine_owner'").get();
  if (!exists) return null;
  const row = db.query(
    "SELECT owner_engine, writer_epoch, attempt, updated_at FROM credential_engine_owner WHERE singleton = 1",
  ).get() as { owner_engine: unknown; writer_epoch: unknown; attempt: unknown; updated_at: unknown } | null;
  if (!row) return null;
  if ((row.owner_engine !== "ts" && row.owner_engine !== "rust")
      || !Number.isSafeInteger(row.writer_epoch)
      || typeof row.attempt !== "string"
      || !Number.isSafeInteger(row.updated_at)) {
    return null;
  }
  return {
    ownerEngine: row.owner_engine,
    writerEpoch: row.writer_epoch as number,
    attempt: row.attempt,
    updatedAt: row.updated_at as number,
  };
}

export function readCredentialEngineOwner(home: string): CredentialEngineOwnerRow | null {
  const canonical = canonicalHomeDir(home);
  const path = join(canonical, CREDENTIAL_ENGINE_FILENAME);
  if (!existsSync(path)) return null;
  let db: Database | undefined;
  try {
    db = openCredentialEngineDb(canonical, false);
    return readOwnerRow(db);
  } catch {
    return null;
  } finally {
    try { db?.close(); } catch { /* close on read error */ }
  }
}

function inspectCredentialWal(home: string): {
  entries: Exclude<CredentialRecordRead, { kind: "absent" }>[];
  blocked: number;
  rotated: number;
  unsettled: number;
} {
  const entries = listCredentialRecords(home);
  let blocked = 0;
  let rotated = 0;
  let unsettled = 0;
  for (const entry of entries) {
    if (entry.kind === "blocked") blocked += 1;
    else if (entry.record.state === "rotated") rotated += 1;
    else unsettled += 1;
  }
  return { entries, blocked, rotated, unsettled };
}

function failHandoff(
  code: string,
  message: string,
  previousEngine: EngineId | null,
  counts: { pendingWalCount: number; rotatedWalCount: number },
): OwnershipHandoffResult {
  return {
    ok: false,
    idempotent: false,
    rollbackRequired: true,
    code,
    message,
    ownerEngine: previousEngine,
    previousEngine,
    writerEpoch: null,
    pendingWalCount: counts.pendingWalCount,
    rotatedWalCount: counts.rotatedWalCount,
  };
}

function walGateFailure(
  wal: { entries: unknown[]; blocked: number; rotated: number; unsettled: number },
  previousEngine: EngineId | null,
): OwnershipHandoffResult | null {
  const counts = { pendingWalCount: wal.entries.length, rotatedWalCount: wal.rotated };
  if (wal.blocked > 0) {
    return failHandoff("credential_wal_blocked", "Unreadable or newer credential WAL record blocks engine ownership handoff.", previousEngine, counts);
  }
  if (wal.rotated > 0) {
    return failHandoff("credential_wal_rotated_pending", "Rotated credential WAL record remains unsettled; aborting handoff and rolling back.", previousEngine, counts);
  }
  if (wal.unsettled > 0) {
    return failHandoff("credential_wal_unsettled", "Pending credential WAL record remains unsettled; aborting handoff.", previousEngine, counts);
  }
  return null;
}

function writeOwnerRow(db: Database, targetEngine: EngineId, nextEpoch: number, attempt: string, updatedAt: number): void {
  db.exec("BEGIN IMMEDIATE");
  try {
    db.query(
      "INSERT INTO credential_engine_owner (singleton, owner_engine, writer_epoch, attempt, updated_at) "
      + "VALUES (1, ?, ?, ?, ?) "
      + "ON CONFLICT (singleton) DO UPDATE SET "
      + "owner_engine = excluded.owner_engine, writer_epoch = excluded.writer_epoch, "
      + "attempt = excluded.attempt, updated_at = excluded.updated_at",
    ).run(targetEngine, nextEpoch, attempt, updatedAt);
    db.exec("COMMIT");
  } catch (error) {
    try { db.exec("ROLLBACK"); } catch { /* ignore rollback error */ }
    throw error;
  }
}

export async function handoffEngineOwnership(options: OwnershipHandoffOptions): Promise<OwnershipHandoffResult> {
  const { targetEngine, attempt, direction = "forward", now = Date.now, recoverWal, onAfterEpochBump } = options;
  if (targetEngine !== "ts" && targetEngine !== "rust") {
    return failHandoff("invalid_target_engine", `Unsupported target engine: ${String(targetEngine)}`, null, { pendingWalCount: 0, rotatedWalCount: 0 });
  }
  const canonical = canonicalHomeDir(options.home);
  let homeLease: ReturnType<typeof acquireHomeLease> | undefined;
  let spendLease: ReturnType<typeof acquireSpendLedgerOwner> | undefined;
  let db: Database | undefined;
  try {
    homeLease = acquireHomeLease({ configDir: canonical, role: "cli", waitMs: 0 });
    if (homeLease.lockUnsupported) {
      return failHandoff("home_lock_unsupported", "Filesystem cannot lock this OpenCodex home; engine handoff refused.", null, { pendingWalCount: 0, rotatedWalCount: 0 });
    }
    spendLease = acquireSpendLedgerOwner(canonical);

    const existingOwner = readCredentialEngineOwner(canonical);
    const previousEngine = existingOwner?.ownerEngine ?? null;

    const initialWal = inspectCredentialWal(canonical);
    if (initialWal.entries.length > 0 && recoverWal) {
      await recoverWal(canonical, initialWal.entries);
    }
    const wal = inspectCredentialWal(canonical);
    const counts = { pendingWalCount: wal.entries.length, rotatedWalCount: wal.rotated };

    if (direction === "rollback" && (existingOwner === null || existingOwner.ownerEngine === targetEngine)) {
      return {
        ok: true,
        idempotent: true,
        rollbackRequired: false,
        code: null,
        message: null,
        ownerEngine: targetEngine,
        previousEngine,
        writerEpoch: existingOwner?.writerEpoch ?? homeLease.writerEpoch,
        pendingWalCount: counts.pendingWalCount,
        rotatedWalCount: counts.rotatedWalCount,
      };
    }

    const walFailure = walGateFailure(wal, previousEngine);
    if (walFailure) return walFailure;

    db = openCredentialEngineDb(canonical, true);
    const current = readOwnerRow(db);
    if (current && current.ownerEngine === targetEngine && current.attempt === attempt) {
      return {
        ok: true,
        idempotent: true,
        rollbackRequired: false,
        code: null,
        message: null,
        ownerEngine: current.ownerEngine,
        previousEngine: current.ownerEngine,
        writerEpoch: current.writerEpoch,
        pendingWalCount: 0,
        rotatedWalCount: 0,
      };
    }

    const nextEpoch = homeLease.writerEpoch;
    if (current && nextEpoch <= current.writerEpoch) {
      return failHandoff("writer_epoch_regression", "Home lease writerEpoch did not advance past credential-engine owner epoch.", previousEngine, counts);
    }
    if (onAfterEpochBump) {
      try {
        await onAfterEpochBump(nextEpoch);
      } catch (hookError) {
        Object.assign(hookError as object, { __ocxPropagateCrash: true });
        throw hookError;
      }
    }

    writeOwnerRow(db, targetEngine, nextEpoch, attempt, now());

    return {
      ok: true,
      idempotent: false,
      rollbackRequired: false,
      code: null,
      message: null,
      ownerEngine: targetEngine,
      previousEngine: current?.ownerEngine ?? null,
      writerEpoch: nextEpoch,
      pendingWalCount: 0,
      rotatedWalCount: 0,
    };
  } catch (error) {
    if (error && typeof error === "object" && "__ocxPropagateCrash" in error) throw error;
    const code = error && typeof error === "object" && "code" in error ? String(error.code) : "ownership_handoff_failed";
    const message = error instanceof Error ? error.message : String(error);
    return failHandoff(code, message, null, { pendingWalCount: 0, rotatedWalCount: 0 });
  } finally {
    try { db?.close(); } catch { /* close db before locks */ }
    try { spendLease?.release(); } catch { /* release spend lock before home lease */ }
    try { homeLease?.release(); } catch { /* release home lease last */ }
  }
}
