import { Database } from "bun:sqlite";
import { createHash, randomUUID } from "node:crypto";
import { existsSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";

export type EngineId = "ts" | "rust";

export interface OAuthCredentialRecord {
  access: string;
  refresh: string;
  expires: number;
  email?: string;
  accountId?: string;
  githubCopilotHost?: string;
  [extra: string]: unknown;
}

export interface AuthAccountRow {
  id: string;
  loginId?: string;
  credential: OAuthCredentialRecord;
  needsReauth?: boolean;
  needsReauthReason?: string;
  paused?: boolean;
  [extra: string]: unknown;
}

export interface AuthProviderSet {
  activeAccountId: string;
  accounts: AuthAccountRow[];
  [extra: string]: unknown;
}

export interface AuthStoreDoc {
  [providerOrExtra: string]: AuthProviderSet | unknown;
}

export interface CodexPoolCredential {
  accessToken: string;
  refreshToken: string;
  expiresAt: number;
  chatgptAccountId: string;
  [extra: string]: unknown;
}

export interface CodexPoolAccountRecord {
  generation: number;
  credential?: CodexPoolCredential;
  deletedAt?: number;
  [extra: string]: unknown;
}

export interface CodexAccountsDoc {
  [accountOrExtra: string]: CodexPoolAccountRecord | unknown;
}

export interface WalTarget {
  store: "auth" | "codex";
  provider: string;
  account: string;
  baseGen: string | number;
}

export interface WalNext {
  refresh: string;
  access: string;
  expires: number;
  partial: boolean;
  githubIntermediateToken?: string;
}

export interface CredentialWalRecord {
  v: 1;
  state: "dispatched" | "rotated" | "unknown";
  attempt: string;
  engine: EngineId;
  epoch: number;
  issuer: string;
  baseGrant: string;
  startedAt: number;
  targets: WalTarget[];
  next: WalNext | null;
}

export interface CooldownRow {
  cooldownUntil: number;
  status?: number;
  quotaExhausted?: true;
}

export interface OwnedProcessEntry {
  pid: number;
  role: "engine" | "acp-child";
  engine: EngineId;
  epoch: number;
  startedAt: number;
}

export interface SpendLedgerRow {
  operationId: string;
  provider: string;
  accountId: string;
  costUnits: number;
  engine: EngineId;
  epoch: number;
  at: number;
}

export interface UnresolvedPaidOp {
  ledger: "codex-reset-credit" | "anthropic-reset-grant" | "grok-reset-coupon";
  operationId: string;
  status: string;
}

const SAFE_CHILD_ENV_KEYS = ["PATH", "SYSTEMROOT", "COMSPEC", "TEMP", "TMP"] as const;

export function minimalChildEnv(extra: Record<string, string>): Record<string, string> {
  const out: Record<string, string> = {};
  for (const key of SAFE_CHILD_ENV_KEYS) {
    const val = process.env[key];
    if (typeof val === "string" && val.length > 0) out[key] = val;
  }
  return { ...out, ...extra };
}

export function credentialGrantHash(issuer: string, refreshToken: string): string {
  return createHash("sha256").update(`ocx-grant-v1\0${issuer}\0${refreshToken}`).digest("hex");
}

export function atomicWriteJson(filePath: string, value: unknown): void {
  mkdirSync(dirname(filePath), { recursive: true, mode: 0o700 });
  const temp = `${filePath}.${process.pid}.${randomUUID()}.tmp`;
  writeFileSync(temp, JSON.stringify(value, null, 2) + "\n", { mode: 0o600 });
  renameSync(temp, filePath);
}

export function readJsonOrDefault<T>(filePath: string, fallback: T): T {
  if (!existsSync(filePath)) return fallback;
  return JSON.parse(readFileSync(filePath, "utf8")) as T;
}

export function readWriterEpochFence(home: string): number {
  const path = join(home, "config-mutation.sqlite");
  if (!existsSync(path)) return 0;
  const db = new Database(path, { readwrite: true, create: false });
  try {
    const exists = db.query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'home_writer_epoch'").get();
    if (!exists) return 0;
    const row = db.query("SELECT value FROM home_writer_epoch WHERE singleton = 1").get() as { value: number } | null;
    return typeof row?.value === "number" ? row.value : 0;
  } finally {
    db.close();
  }
}

export function bumpWriterEpochFence(home: string, engine: EngineId, pid: number): number {
  mkdirSync(home, { recursive: true, mode: 0o700 });
  const fencePath = join(home, "config-mutation.sqlite");
  const db = new Database(fencePath, { readwrite: true, create: true });
  let nextEpoch = 1;
  try {
    db.exec("PRAGMA busy_timeout = 2000; PRAGMA journal_mode = DELETE;");
    db.exec("BEGIN IMMEDIATE;");
    db.exec("CREATE TABLE IF NOT EXISTS home_writer_epoch (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), value INTEGER NOT NULL)");
    const row = db.query("SELECT value FROM home_writer_epoch WHERE singleton = 1").get() as { value: number } | null;
    nextEpoch = (typeof row?.value === "number" ? row.value : 0) + 1;
    db.query("INSERT INTO home_writer_epoch (singleton, value) VALUES (1, ?) ON CONFLICT (singleton) DO UPDATE SET value = excluded.value").run(nextEpoch);
    db.exec("COMMIT;");
  } finally {
    db.close();
  }

  const leasePath = join(home, "home-lease.sqlite");
  const leaseDb = new Database(leasePath, { readwrite: true, create: true });
  try {
    leaseDb.exec("PRAGMA busy_timeout = 2000; PRAGMA journal_mode = DELETE;");
    leaseDb.exec("BEGIN IMMEDIATE;");
    leaseDb.exec("CREATE TABLE IF NOT EXISTS home_lease (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), home_id TEXT NOT NULL, writer_epoch INTEGER NOT NULL, holder TEXT)");
    leaseDb.query(
      "INSERT INTO home_lease (singleton, home_id, writer_epoch, holder) VALUES (1, ?, ?, ?) ON CONFLICT (singleton) DO UPDATE SET writer_epoch = excluded.writer_epoch, holder = excluded.holder",
    ).run("p15-switch-drill", nextEpoch, `${engine}:${pid}`);
    leaseDb.exec("COMMIT;");
  } finally {
    leaseDb.close();
  }

  atomicWriteJson(join(home, "home-lease.json"), {
    schema: 1,
    homeId: "p15-switch-drill",
    role: "server",
    engine,
    pid,
    writerEpoch: nextEpoch,
    released: false,
  });

  return nextEpoch;
}

export function releaseHomeLease(home: string, engine: EngineId, epoch: number): void {
  const leasePath = join(home, "home-lease.sqlite");
  if (existsSync(leasePath)) {
    const leaseDb = new Database(leasePath, { readwrite: true, create: false });
    try {
      leaseDb.exec("PRAGMA busy_timeout = 2000; BEGIN IMMEDIATE;");
      leaseDb.query("UPDATE home_lease SET holder = NULL WHERE singleton = 1 AND writer_epoch = ?").run(epoch);
      leaseDb.exec("COMMIT;");
    } finally {
      leaseDb.close();
    }
  }
  const descPath = join(home, "home-lease.json");
  if (existsSync(descPath)) {
    const current = readJsonOrDefault<Record<string, unknown>>(descPath, {});
    if (current.writerEpoch === epoch) {
      atomicWriteJson(descPath, { ...current, engine, released: true });
    }
  }
}

export function assertWriterEpochCurrent(home: string, expectedEpoch: number): void {
  const current = readWriterEpochFence(home);
  if (current !== expectedEpoch) {
    throw new Error(`HOME_LEASE_STALE_EPOCH: writer epoch ${expectedEpoch} superseded by ${current}`);
  }
}

export function retireGrant(home: string, grant: string, successor: string | null): void {
  const dbPath = join(home, "credential-retired.sqlite");
  const db = new Database(dbPath, { readwrite: true, create: true });
  try {
    db.exec("PRAGMA busy_timeout = 2000; PRAGMA journal_mode = DELETE; PRAGMA synchronous = EXTRA; PRAGMA user_version = 1;");
    db.exec("CREATE TABLE IF NOT EXISTS retired (hash TEXT PRIMARY KEY, successor TEXT, at INTEGER NOT NULL) WITHOUT ROWID;");
    db.query(
      "INSERT INTO retired (hash, successor, at) VALUES (?, ?, ?) ON CONFLICT (hash) DO UPDATE SET successor = COALESCE(retired.successor, excluded.successor)",
    ).run(grant, successor, Date.now());
  } finally {
    db.close();
  }
}

export function isGrantRetired(home: string, grant: string): boolean {
  const dbPath = join(home, "credential-retired.sqlite");
  if (!existsSync(dbPath)) return false;
  const db = new Database(dbPath, { readwrite: true, create: false });
  try {
    const table = db.query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'retired'").get();
    if (!table) return false;
    return db.query("SELECT 1 FROM retired WHERE hash = ?").get(grant) !== null;
  } finally {
    db.close();
  }
}

export function walPath(home: string, grant: string): string {
  return join(home, "credential-wal", `${grant}.json`);
}

export function writeWalRecord(home: string, record: CredentialWalRecord): void {
  atomicWriteJson(walPath(home, record.baseGrant), record);
}

export function listWalRecords(home: string): CredentialWalRecord[] {
  const dir = join(home, "credential-wal");
  if (!existsSync(dir)) return [];
  return readdirSync(dir)
    .filter(name => name.endsWith(".json"))
    .sort()
    .map(name => JSON.parse(readFileSync(join(dir, name), "utf8")) as CredentialWalRecord);
}

export function deleteWalRecord(home: string, grant: string): void {
  rmSync(walPath(home, grant), { force: true });
}

export function saveThreadAffinity(home: string, threadKey: string, scope: string, accountId: string): void {
  const dbPath = join(home, "codex-affinity.sqlite");
  const db = new Database(dbPath, { readwrite: true, create: true });
  try {
    db.exec("PRAGMA busy_timeout = 2000; PRAGMA journal_mode = DELETE;");
    db.exec(
      "CREATE TABLE IF NOT EXISTS threads (thread_key TEXT NOT NULL, scope TEXT NOT NULL, account_id TEXT NOT NULL, created_at INTEGER NOT NULL, last_used_at INTEGER NOT NULL, PRIMARY KEY (thread_key, scope)) WITHOUT ROWID;",
    );
    const now = Date.now();
    db.query(
      "INSERT INTO threads (thread_key, scope, account_id, created_at, last_used_at) VALUES (?, ?, ?, ?, ?) ON CONFLICT (thread_key, scope) DO UPDATE SET account_id = excluded.account_id, last_used_at = excluded.last_used_at",
    ).run(threadKey, scope, accountId, now, now);
  } finally {
    db.close();
  }
}

export function readThreadAffinity(home: string, threadKey: string, scope: string): string | null {
  const dbPath = join(home, "codex-affinity.sqlite");
  if (!existsSync(dbPath)) return null;
  const db = new Database(dbPath, { readwrite: true, create: false });
  try {
    const table = db.query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'threads'").get();
    if (!table) return null;
    const row = db.query("SELECT account_id FROM threads WHERE thread_key = ? AND scope = ?").get(threadKey, scope) as {
      account_id: string;
    } | null;
    return row?.account_id ?? null;
  } finally {
    db.close();
  }
}

export function readCooldowns(home: string): Record<string, CooldownRow> {
  return readJsonOrDefault<Record<string, CooldownRow>>(join(home, "combo-cooldowns.json"), {});
}

export function writeCooldowns(home: string, rows: Record<string, CooldownRow>): void {
  atomicWriteJson(join(home, "combo-cooldowns.json"), rows);
}

export function recordOwnedProcess(home: string, entry: OwnedProcessEntry): void {
  const path = join(home, "owned-processes.json");
  const list = readJsonOrDefault<OwnedProcessEntry[]>(path, []);
  const filtered = list.filter(item => item.pid !== entry.pid);
  filtered.push(entry);
  atomicWriteJson(path, filtered);
}

export function readOwnedProcesses(home: string): OwnedProcessEntry[] {
  return readJsonOrDefault<OwnedProcessEntry[]>(join(home, "owned-processes.json"), []);
}

export function clearOwnedProcesses(home: string): void {
  atomicWriteJson(join(home, "owned-processes.json"), []);
}

export function appendSpendLedger(home: string, row: SpendLedgerRow): void {
  const path = join(home, "spend-ledger.jsonl");
  const existing = existsSync(path) ? readFileSync(path, "utf8") : "";
  const temp = `${path}.${process.pid}.${randomUUID()}.tmp`;
  writeFileSync(temp, existing + JSON.stringify(row) + "\n", { mode: 0o600 });
  renameSync(temp, path);
}

export function readSpendLedger(home: string): SpendLedgerRow[] {
  const path = join(home, "spend-ledger.jsonl");
  if (!existsSync(path)) return [];
  return readFileSync(path, "utf8")
    .split("\n")
    .filter(line => line.trim().length > 0)
    .map(line => JSON.parse(line) as SpendLedgerRow);
}

function safeReadLedgerJson(filePath: string): { ok: true; value: unknown } | { ok: false } {
  try {
    return { ok: true, value: JSON.parse(readFileSync(filePath, "utf8")) };
  } catch {
    return { ok: false };
  }
}

export function findUnresolvedPaidOperations(home: string): UnresolvedPaidOp[] {
  const unresolved: UnresolvedPaidOp[] = [];
  if (!existsSync(home)) return unresolved;

  const codexPath = join(home, "reset-credit-auto-redeem.json");
  if (existsSync(codexPath)) {
    const parsed = safeReadLedgerJson(codexPath);
    const doc = parsed.ok && parsed.value && typeof parsed.value === "object"
      ? (parsed.value as { entries?: unknown })
      : null;
    if (!doc || (doc.entries !== undefined && !Array.isArray(doc.entries))) {
      unresolved.push({ ledger: "codex-reset-credit", operationId: "<corrupt>", status: "unreadable" });
    } else {
      for (const raw of (doc.entries ?? []) as Array<{ redeemRequestId?: unknown; state?: unknown }>) {
        const state = typeof raw?.state === "string" ? raw.state : "missing";
        if (state !== "settled") {
          unresolved.push({
            ledger: "codex-reset-credit",
            operationId: typeof raw?.redeemRequestId === "string" ? raw.redeemRequestId : "unknown",
            status: state,
          });
        }
      }
    }
  }

  for (const name of readdirSync(home).filter(f => f.endsWith("-reset-grant-ledger.json")).sort()) {
    const parsed = safeReadLedgerJson(join(home, name));
    const doc = parsed.ok && parsed.value && typeof parsed.value === "object"
      ? (parsed.value as { operations?: unknown })
      : null;
    if (!doc || !doc.operations || typeof doc.operations !== "object" || Array.isArray(doc.operations)) {
      unresolved.push({ ledger: "anthropic-reset-grant", operationId: `<corrupt:${name}>`, status: "unreadable" });
      continue;
    }
    for (const [opId, raw] of Object.entries(doc.operations as Record<string, { status?: unknown }>)) {
      const status = typeof raw?.status === "string" ? raw.status : "missing";
      if (status !== "settled") {
        unresolved.push({ ledger: "anthropic-reset-grant", operationId: opId, status });
      }
    }
  }

  const grokPath = join(home, "grok-reset-coupon-ledger.json");
  if (existsSync(grokPath)) {
    const parsed = safeReadLedgerJson(grokPath);
    const doc = parsed.ok && parsed.value && typeof parsed.value === "object"
      ? (parsed.value as { version?: unknown; operations?: unknown })
      : null;
    if (!doc || !doc.operations || typeof doc.operations !== "object" || Array.isArray(doc.operations)) {
      unresolved.push({ ledger: "grok-reset-coupon", operationId: "<corrupt>", status: "unreadable" });
    } else {
      const isV1 = doc.version === 1;
      for (const [opId, raw] of Object.entries(doc.operations as Record<string, { status?: unknown; code?: unknown }>)) {
        const status = typeof raw?.status === "string" ? raw.status : "missing";
        const v1AmbiguousFail = isV1 && status === "failed" && raw?.code === "redeem_failed";
        if (v1AmbiguousFail || (status !== "settled" && status !== "failed")) {
          unresolved.push({ ledger: "grok-reset-coupon", operationId: opId, status: v1AmbiguousFail ? "attempted" : status });
        }
      }
    }
  }

  return unresolved;
}

export function isProcessAlive(pid: number): boolean {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === "EPERM";
  }
}
