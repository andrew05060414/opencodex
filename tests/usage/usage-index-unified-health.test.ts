import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { Database } from "bun:sqlite";
import { createHash } from "node:crypto";
import {
  appendFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  statSync,
  symlinkSync,
  unlinkSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { handleObserveCommand } from "../../src/cli/observe";
import { flushConfigDirHardeningForTests } from "../../src/config/paths";
import { flushWindowsSecretAclReapsBeforeRemoval } from "../../src/lib/windows-secret-acl";
import { computeRoutingAnalytics } from "../../src/routing/analytics";
import { InvalidCursorError } from "../../src/routing/history/cursor";
import {
  closeRequestHistoryIndex,
  openRequestHistoryIndex,
  queryRequestHistory,
  requestHistoryRowById,
} from "../../src/routing/history/indexer";
import { handleManagementAPI } from "../../src/server/management-api";
import {
  getFilteredUsageAggregate,
  resetUsageAggregateCacheForTests,
} from "../../src/server/management/usage-aggregate-cache";
import { getUsageSourceFacets } from "../../src/server/management/usage-source-facets";
import type { OcxConfig } from "../../src/types";
import { resetUsageFilterIndexForTests } from "../../src/usage/filter-index";
import {
  UNIFIED_USAGE_INDEX_READER_ENV,
  computeUnifiedRoutingAnalytics,
  isUnifiedUsageIndexReaderEnabled,
  queryUnifiedRequestHistory,
  readUnifiedRequestHistoryRowById,
  readUnifiedSourceFacets,
  readUnifiedUsageSummary,
} from "../../src/usage/index/opt-in-adapter";
import { inspectUsageIndexHealth } from "../../src/usage/index/health";
import { USAGE_INDEX_SCHEMA_VERSION, usageIndexPath } from "../../src/usage/index/open";
import { rebuildUsageIndex, refreshUsageIndex } from "../../src/usage/index/rebuild";
import { readUnifiedUsageIndexHealth, type UnifiedUsageIndexHealth } from "../../src/usage/index/unified-health";
import { resetUsageReadCacheForTests, type PersistedUsageEntry } from "../../src/usage/log";
import { ManagementRequest } from "../helpers/management-auth";
import { removeTreeWithRetry } from "../helpers/remove-tree";

const NOW = Date.parse("2026-11-15T12:00:00.000Z");
const PROVIDERS = ["openai", "anthropic", "google", "deepseek"] as const;
const MODELS = ["gpt-5", "claude-sonnet-4-5", "gemini-2.5-pro", "deepseek-r1"] as const;
const CLIENTS = ["codex_cli", "codex_desktop", "claude_code", "unknown", undefined] as const;
const SURFACES = ["codex", "claude", "claude-desktop", "grok", undefined] as const;
const CONVERSATIONS = [
  "11111111-1111-4111-8111-111111111111",
  "22222222-2222-4222-8222-222222222222",
] as const;

let testDir = "";
let previousHome: string | undefined;
let previousOptInEnv: string | undefined;

function ledgerFile(): string {
  return join(testDir, "usage.jsonl");
}

function testConfig(): OcxConfig {
  return { port: 0, defaultProvider: "openai", providers: {} } as OcxConfig;
}

function sha256File(path: string): string {
  return createHash("sha256").update(readFileSync(path)).digest("hex");
}

function directorySnapshot(dir: string): Array<{ name: string; size: number }> {
  return readdirSync(dir)
    .sort()
    .map(name => ({ name, size: lstatSync(join(dir, name)).size }));
}

function makeEntry(index: number, overrides: Partial<PersistedUsageEntry> = {}): PersistedUsageEntry {
  const provider = PROVIDERS[index % PROVIDERS.length]!;
  const model = MODELS[index % MODELS.length]!;
  const altProvider = PROVIDERS[(index + 1) % PROVIDERS.length]!;
  const altModel = MODELS[(index + 1) % MODELS.length]!;
  const client = CLIENTS[index % CLIENTS.length];
  const surface = SURFACES[index % SURFACES.length];
  const apiKeyId = index % 4 === 0 ? "key-a" : index % 4 === 1 ? "key-b" : index % 4 === 2 ? "key-legacy" : undefined;
  const status = index % 9 === 0 ? 500 : index % 7 === 0 ? 429 : index % 11 === 0 ? 499 : 200;
  const multiAttempt = index % 5 === 0;
  return {
    requestId: `req-u-${String(index).padStart(4, "0")}`,
    timestamp: NOW - (60 - index) * 60_000,
    provider,
    model,
    requestedModel: index % 3 === 0 ? `alias/${model}` : model,
    status,
    durationMs: 100 + (index % 17) * 55,
    ...(index % 2 === 0 ? { firstOutputMs: 30 + (index % 11) * 15 } : {}),
    usageStatus: status === 200 ? "reported" : "unreported",
    ...(status === 200 ? { usage: { inputTokens: 120 + index, outputTokens: 40 + (index % 20) }, totalTokens: 160 + index + (index % 20) } : {}),
    ...(client !== undefined ? { client } : {}),
    ...(surface !== undefined ? { surface } : {}),
    ...(apiKeyId ? { apiKeyId, admissionKind: "configured" as const } : {}),
    ...(index % 2 === 0 ? { conversationId: CONVERSATIONS[index % CONVERSATIONS.length]! } : {}),
    ...(index % 3 === 0 ? { inboundProtocol: index % 2 === 0 ? "responses" : "messages" } : {}),
    ...(index % 4 === 0 ? { classifierStage: index % 8 === 0 ? "stage1" as const : "stage2" as const } : {}),
    ...(index % 3 === 0 ? { routeDecision: { profile: { id: index % 2 === 0 ? "prof-fast" : "prof-safe", revision: "rev-1" } } as PersistedUsageEntry["routeDecision"] } : {}),
    ...(status === 499 ? { closeReason: "client_cancel" } : {}),
    ...(status === 500 ? { terminalStatus: "incomplete" } : { terminalStatus: "completed" }),
    ...(multiAttempt
      ? {
          attempts: [
            {
              provider: altProvider,
              model: altModel,
              status: 429,
              durationMs: 90,
              usageStatus: "unreported",
              ...(status === 500 ? { recoveryKinds: ["rate-limit-429"] } : {}),
            },
            {
              provider,
              model,
              status,
              durationMs: 210,
              usageStatus: status === 200 ? "reported" : "unreported",
              ...(status === 200 ? { usage: { inputTokens: 120 + index, outputTokens: 40 + (index % 20) }, totalTokens: 160 + index + (index % 20) } : {}),
            },
          ],
        }
      : {}),
    ...overrides,
  };
}

function seedLedger(count: number, startIndex = 0): string {
  const lines = Array.from({ length: count }, (_, offset) => JSON.stringify(makeEntry(startIndex + offset)));
  const content = `${lines.join("\n")}\n`;
  if (startIndex === 0) writeFileSync(ledgerFile(), content, "utf8");
  else appendFileSync(ledgerFile(), content, "utf8");
  return content;
}

async function runCliReadOnlyHealthJson(): Promise<{ exit: number; payload: UnifiedUsageIndexHealth; raw: string }> {
  const lines: string[] = [];
  const originalLog = console.log;
  console.log = (...args: unknown[]) => { lines.push(args.map(String).join(" ")); };
  try {
    const exit = await handleObserveCommand(["logs", "index-status", "--read-only", "--json"]);
    const raw = lines.join("\n");
    return { exit, payload: JSON.parse(raw) as UnifiedUsageIndexHealth, raw };
  } finally {
    console.log = originalLog;
  }
}

async function runManagementHealthJson(): Promise<{ status: number; payload: UnifiedUsageIndexHealth; raw: string }> {
  const req = new ManagementRequest("http://localhost/api/storage/usage-index", { method: "GET" });
  const res = await handleManagementAPI(req, new URL(req.url), testConfig(), { refreshCodexCatalog: async () => {} });
  expect(res).not.toBeNull();
  const raw = await res!.text();
  return { status: res!.status, payload: JSON.parse(raw) as UnifiedUsageIndexHealth, raw };
}

beforeEach(() => {
  previousHome = process.env.OPENCODEX_HOME;
  previousOptInEnv = process.env[UNIFIED_USAGE_INDEX_READER_ENV];
  delete process.env[UNIFIED_USAGE_INDEX_READER_ENV];
  testDir = mkdtempSync(join(tmpdir(), "ocx-unified-health-"));
  process.env.OPENCODEX_HOME = testDir;
  resetUsageReadCacheForTests();
  resetUsageFilterIndexForTests();
  resetUsageAggregateCacheForTests({ restart: true });
  closeRequestHistoryIndex();
});

afterEach(async () => {
  closeRequestHistoryIndex();
  resetUsageAggregateCacheForTests({ restart: true });
  resetUsageFilterIndexForTests();
  resetUsageReadCacheForTests();
  await flushConfigDirHardeningForTests();
  await flushWindowsSecretAclReapsBeforeRemoval(testDir);
  if (previousHome === undefined) delete process.env.OPENCODEX_HOME;
  else process.env.OPENCODEX_HOME = previousHome;
  if (previousOptInEnv === undefined) delete process.env[UNIFIED_USAGE_INDEX_READER_ENV];
  else process.env[UNIFIED_USAGE_INDEX_READER_ENV] = previousOptInEnv;
  removeTreeWithRetry(testDir);
});

describe("unified usage-index read-only health surface (P10-34)", () => {
  test("guarantees zero SQLite writes, zero sidecars, and zero rebuilds across missing, DELETE, WAL, orphan-WAL, corrupt, foreign, and symlink states", async () => {
    const seeded = seedLedger(12);
    const dbPath = usageIndexPath(testDir);

    const beforeMissing = directorySnapshot(testDir);
    const missing = readUnifiedUsageIndexHealth({ configDir: testDir });
    expect(missing).toMatchObject({
      store: "usage-index.sqlite",
      readOnly: true,
      state: "missing",
      reason: null,
      compatibility: "missing",
      sizeBytes: 0,
      lagBytes: Buffer.byteLength(seeded),
      lastError: null,
      schemaVersion: null,
      rowCount: 0,
      rows: { filter: 0, history: 0 },
    });
    expect(directorySnapshot(testDir)).toEqual(beforeMissing);
    expect(existsSync(dbPath)).toBe(false);

    await rebuildUsageIndex({ configDir: testDir });
    expect(existsSync(`${dbPath}-wal`)).toBe(false);
    expect(existsSync(`${dbPath}-shm`)).toBe(false);
    const beforeDeleteDigest = sha256File(dbPath);
    const beforeDeleteTree = directorySnapshot(testDir);
    const healthy = readUnifiedUsageIndexHealth({ configDir: testDir });
    expect(healthy).toMatchObject({
      state: "current",
      reason: null,
      compatibility: "compatible",
      sizeBytes: statSync(dbPath).size,
      lagBytes: 0,
      lastError: null,
      schemaVersion: 1,
      minReaderVersion: 1,
      rowCount: 12,
      rows: { filter: 12, history: 12 },
    });
    expect(sha256File(dbPath)).toBe(beforeDeleteDigest);
    expect(directorySnapshot(testDir)).toEqual(beforeDeleteTree);
    expect(existsSync(`${dbPath}-wal`)).toBe(false);
    expect(existsSync(`${dbPath}-shm`)).toBe(false);

    // WAL header without -wal/-shm sidecars: immutable read must still create zero sidecars on disk.
    const walSetup = new Database(dbPath, { readwrite: true });
    walSetup.exec("PRAGMA journal_mode = WAL");
    walSetup.exec("PRAGMA wal_checkpoint(TRUNCATE)");
    walSetup.close();
    for (const suffix of ["-wal", "-shm"] as const) {
      if (existsSync(`${dbPath}${suffix}`)) unlinkSync(`${dbPath}${suffix}`);
    }
    const walNoSidecarsTree = directorySnapshot(testDir);
    const walNoSidecarsHealth = readUnifiedUsageIndexHealth({ configDir: testDir });
    expect(walNoSidecarsHealth.state).toBe("current");
    expect(walNoSidecarsHealth.lagBytes).toBe(0);
    expect(walNoSidecarsHealth.rowCount).toBe(12);
    expect(directorySnapshot(testDir)).toEqual(walNoSidecarsTree);
    expect(existsSync(`${dbPath}-wal`)).toBe(false);
    expect(existsSync(`${dbPath}-shm`)).toBe(false);

    // Active WAL + SHM held by writer: readonly_shm reads live uncheckpointed metadata without writing.
    const activeWriter = new Database(dbPath, { readwrite: true });
    try {
      activeWriter.exec("PRAGMA journal_mode = WAL");
      activeWriter.query("INSERT INTO schema_meta (key, value) VALUES ('last_error', 'wal_live_err') ON CONFLICT(key) DO UPDATE SET value = excluded.value").run();
      expect(existsSync(`${dbPath}-wal`)).toBe(true);
      expect(existsSync(`${dbPath}-shm`)).toBe(true);
      const expectedTotal = statSync(dbPath).size + statSync(`${dbPath}-wal`).size + statSync(`${dbPath}-shm`).size;
      const liveWalHealth = readUnifiedUsageIndexHealth({ configDir: testDir });
      expect(liveWalHealth.state).toBe("current");
      expect(liveWalHealth.lastError).toBe("wal_live_err");
      expect(liveWalHealth.sizeBytes).toBe(expectedTotal);
      expect(liveWalHealth.files.walBytes).toBeGreaterThan(0);
      expect(liveWalHealth.files.shmBytes).toBeGreaterThan(0);
    } finally {
      activeWriter.close();
    }

    // Non-empty WAL without -shm, hot rollback journal, and orphan -shm without -wal must never mutate or bypass recovery.
    const orphanWalPath = join(testDir, "orphan-wal.sqlite");
    await rebuildUsageIndex({ configDir: testDir, dbPath: orphanWalPath });
    writeFileSync(`${orphanWalPath}-wal`, Buffer.alloc(4096, 1));
    if (existsSync(`${orphanWalPath}-shm`)) unlinkSync(`${orphanWalPath}-shm`);
    const orphanWalHealth = readUnifiedUsageIndexHealth({ configDir: testDir, dbPath: orphanWalPath });
    expect(orphanWalHealth.state).toBe("stale");
    expect(orphanWalHealth.reason).toBe("unreadable");
    expect(orphanWalHealth.lastError).toBe("wal_without_shm");
    expect(orphanWalHealth.lagBytes).toBeNull();
    expect(orphanWalHealth.sizeBytes).toBe(statSync(orphanWalPath).size + 4096);
    expect(existsSync(`${orphanWalPath}-shm`)).toBe(false);

    const hotJournalPath = join(testDir, "hot-journal.sqlite");
    await rebuildUsageIndex({ configDir: testDir, dbPath: hotJournalPath });
    writeFileSync(`${hotJournalPath}-journal`, Buffer.alloc(512, 0xaa));
    const hotJournalHealth = readUnifiedUsageIndexHealth({ configDir: testDir, dbPath: hotJournalPath });
    expect(hotJournalHealth).toMatchObject({
      state: "stale",
      reason: "unreadable",
      compatibility: "unreadable",
      lastError: "hot_journal",
      lagBytes: null,
    });
    expect(hotJournalHealth.sizeBytes).toBe(statSync(hotJournalPath).size + 512);
    expect(existsSync(`${hotJournalPath}-journal`)).toBe(true);

    const orphanShmPath = join(testDir, "orphan-shm.sqlite");
    await rebuildUsageIndex({ configDir: testDir, dbPath: orphanShmPath });
    writeFileSync(`${orphanShmPath}-shm`, Buffer.alloc(4096, 0));
    expect(readUnifiedUsageIndexHealth({ configDir: testDir, dbPath: orphanShmPath })).toMatchObject({
      state: "stale",
      reason: "unreadable",
      lastError: "shm_without_wal",
      lagBytes: null,
    });

    // PERSIST_WAL (0-byte -wal + existing -shm): readonly_shm respects EXCLUSIVE locks instead of bypassing them.
    const persistWalPath = join(testDir, "persist-wal.sqlite");
    await rebuildUsageIndex({ configDir: testDir, dbPath: persistWalPath });
    await refreshUsageIndex({ configDir: testDir, dbPath: persistWalPath });
    const locker = new Database(persistWalPath, { readwrite: true });
    try {
      locker.exec("PRAGMA journal_mode = WAL");
      locker.exec("PRAGMA wal_checkpoint(TRUNCATE)");
      locker.exec("PRAGMA locking_mode = EXCLUSIVE");
      locker.exec("BEGIN EXCLUSIVE");
      locker.query("UPDATE schema_meta SET value = value WHERE key = 'schema_version'").run();
      const busyHealth = readUnifiedUsageIndexHealth({ configDir: testDir, dbPath: persistWalPath });
      expect(busyHealth).toMatchObject({
        state: "busy",
        compatibility: "unknown",
        lastError: "database_busy",
        lagBytes: null,
      });
    } finally {
      try { locker.exec("ROLLBACK"); } catch { /* released */ }
      locker.close();
    }

    // Foreign, empty, corrupt, and symlinked targets never get modified.
    const foreignPath = join(testDir, "foreign.sqlite");
    const foreignDb = new Database(foreignPath, { create: true });
    foreignDb.exec("CREATE TABLE other (id INTEGER PRIMARY KEY)");
    foreignDb.close();
    expect(readUnifiedUsageIndexHealth({ configDir: testDir, dbPath: foreignPath })).toMatchObject({
      state: "foreign",
      compatibility: "foreign",
      lastError: "foreign_database",
      lagBytes: null,
    });

    const emptyPath = join(testDir, "empty.sqlite");
    writeFileSync(emptyPath, "");
    expect(readUnifiedUsageIndexHealth({ configDir: testDir, dbPath: emptyPath })).toMatchObject({
      state: "stale",
      reason: "unreadable",
      lastError: "empty_database",
      sizeBytes: 0,
      lagBytes: null,
    });

    const corruptPath = join(testDir, "corrupt.sqlite");
    writeFileSync(corruptPath, Buffer.alloc(512, 0xff));
    expect(readUnifiedUsageIndexHealth({ configDir: testDir, dbPath: corruptPath })).toMatchObject({
      state: "stale",
      reason: "unreadable",
      compatibility: "corrupt",
      lastError: "corrupt_database",
      sizeBytes: 512,
      lagBytes: null,
    });

    if (process.platform !== "win32") {
      const symDir = join(testDir, "sym-home");
      mkdirSync(symDir, { recursive: true });
      symlinkSync(dbPath, usageIndexPath(symDir));
      expect(readUnifiedUsageIndexHealth({ configDir: symDir })).toMatchObject({
        state: "stale",
        reason: "unsafe_path",
        compatibility: "unsafe_path",
        lastError: "unsafe_path",
        lagBytes: null,
      });
    }
  });

  test("returns identical sizeBytes, lagBytes, lastError, schemaVersion, rowCount, and compatibility across CLI and management API without leaking paths", async () => {
    seedLedger(10);
    // Also populate legacy routing-history.sqlite to prove legacy files remain untouched and accounted.
    await openRequestHistoryIndex();
    closeRequestHistoryIndex();

    const missingCli = await runCliReadOnlyHealthJson();
    const missingApi = await runManagementHealthJson();
    expect(missingCli.exit).toBe(0);
    expect(missingApi.status).toBe(200);
    expect(missingCli.payload).toEqual(missingApi.payload);
    expect(missingCli.payload.state).toBe("missing");
    expect(missingCli.payload.legacyFiles.routingHistoryPresent).toBe(true);
    expect(missingCli.payload.legacyFiles.routingHistoryBytes).toBeGreaterThan(0);
    expect(missingApi.raw).not.toContain(testDir);
    expect(missingCli.raw).not.toContain(testDir);

    await rebuildUsageIndex({ configDir: testDir });
    const currentCli = await runCliReadOnlyHealthJson();
    const currentApi = await runManagementHealthJson();
    expect(currentCli.payload).toEqual(currentApi.payload);
    expect(currentCli.payload.state).toBe("current");
    expect(currentCli.payload.lagBytes).toBe(0);
    expect(currentCli.payload.lastError).toBeNull();
    expect(currentCli.payload.sizeBytes).toBeGreaterThan(0);

    const appended = seedLedger(4, 10);
    const laggingCli = await runCliReadOnlyHealthJson();
    const laggingApi = await runManagementHealthJson();
    expect(laggingCli.payload).toEqual(laggingApi.payload);
    expect(laggingCli.payload.state).toBe("current");
    expect(laggingCli.payload.lagBytes).toBe(Buffer.byteLength(appended));
    expect(laggingCli.payload.lastError).toBeNull();

    const db = new Database(usageIndexPath(testDir), { readwrite: true });
    db.query("INSERT INTO schema_meta (key, value) VALUES ('last_error', 'disk_quota_exceeded') ON CONFLICT(key) DO UPDATE SET value = excluded.value").run();
    db.close();
    const erroredCli = await runCliReadOnlyHealthJson();
    const erroredApi = await runManagementHealthJson();
    expect(erroredCli.payload).toEqual(erroredApi.payload);
    expect(erroredCli.payload.lastError).toBe("disk_quota_exceeded");
    expect(erroredCli.payload.sizeBytes).toBe(erroredApi.payload.sizeBytes);
    expect(erroredCli.payload.lagBytes).toBe(erroredApi.payload.lagBytes);

    // Human-readable CLI output prints the same fields without mutating disk.
    const beforeHuman = directorySnapshot(testDir);
    const printed: string[] = [];
    const origLog = console.log;
    console.log = (...args: unknown[]) => { printed.push(args.map(String).join(" ")); };
    try {
      const code = await handleObserveCommand(["logs", "index-status", "--read-only"]);
      expect(code).toBe(0);
    } finally {
      console.log = origLog;
    }
    const text = printed.join("\n");
    expect(text).toContain("read-only");
    expect(text).toContain("disk_quota_exceeded");
    expect(text).toContain(`size bytes:     ${erroredCli.payload.sizeBytes}`);
    expect(text).toContain(`lag bytes:      ${erroredCli.payload.lagBytes}`);
    expect(directorySnapshot(testDir)).toEqual(beforeHuman);
  });
});

describe("opt-in unified index query adapter (P10-32) and zero-rebuild upgrades", () => {
  test("stays off by default without touching or creating usage-index.sqlite", async () => {
    seedLedger(10);
    expect(isUnifiedUsageIndexReaderEnabled()).toBe(false);
    expect(isUnifiedUsageIndexReaderEnabled({ env: { [UNIFIED_USAGE_INDEX_READER_ENV]: "1" } })).toBe(true);
    expect(isUnifiedUsageIndexReaderEnabled({ env: { [UNIFIED_USAGE_INDEX_READER_ENV]: "0" } })).toBe(false);

    expect(await readUnifiedUsageSummary({ provider: "openai" })).toBeNull();
    expect(await readUnifiedSourceFacets({ client: "all", device: { kind: "all" } }, ["key-a"])).toBeNull();
    expect(await queryUnifiedRequestHistory({}, null, 10)).toBeNull();
    expect(await readUnifiedRequestHistoryRowById("req-u-0000")).toBeUndefined();
    expect(await computeUnifiedRoutingAnalytics({})).toBeNull();
    expect(existsSync(usageIndexPath(testDir))).toBe(false);
  });

  test("achieves 1:1 golden parity with legacy filter-index and routing-history across summary, facets, history pagination, and routing analytics", async () => {
    seedLedger(36);
    const configuredKeys = ["key-a", "key-b"];
    const adapterOpts = { enabled: true as const };

    // 1. Filtered usage summary parity across provider, model, apiKeyId, sourceFilter, classifierStage, and window.
    const summaryCases: Array<{
      filter: Parameters<typeof getFilteredUsageAggregate>[0];
      window?: { since: number; until: number };
    }> = [
      { filter: { provider: "openai" } },
      { filter: { model: "claude-sonnet-4-5" } },
      { filter: { apiKeyId: "key-a" } },
      { filter: { classifierStage: "stage1" } },
      { filter: { sourceFilter: { client: "codex", device: { kind: "unconfigured" } }, configuredApiKeyIds: configuredKeys } },
      { filter: { provider: "google" }, window: { since: NOW - 45 * 60_000, until: NOW - 15 * 60_000 } },
    ];
    for (const item of summaryCases) {
      const legacy = await getFilteredUsageAggregate(item.filter, item.window);
      const unified = await readUnifiedUsageSummary(item.filter, {
        ...adapterOpts,
        range: "30d",
        surface: "all",
        now: NOW,
        ...(item.window ? { window: item.window } : {}),
      });
      expect(unified).not.toBeNull();
      expect(unified!.summary).toEqual(legacy.accumulator.summarize("30d", NOW, "all"));
      expect(unified!.usageIncomplete).toBe(legacy.usageIncomplete);
      expect(unified!.usageInvalidRows).toBe(legacy.usageInvalidRows);
    }

    // 2. Source facets parity.
    const facetFilters = [
      { client: "all" as const, device: { kind: "all" as const } },
      { client: "codex" as const, device: { kind: "key" as const, id: "key-a" } },
      { client: "all" as const, device: { kind: "unconfigured" as const } },
    ];
    for (const filter of facetFilters) {
      const legacyFacets = await getUsageSourceFacets(filter, configuredKeys);
      const unifiedFacets = await readUnifiedSourceFacets(filter, configuredKeys, {
        ...adapterOpts,
        now: legacyFacets.window.until,
      });
      expect(unifiedFacets).toEqual(legacyFacets);
    }

    // 3. Request history pagination + single-row lookup parity.
    const historyFilters = [
      {},
      { provider: "openai", status: 200 },
      { requestedModel: "alias/gpt-5" },
      { conversationId: CONVERSATIONS[0]! },
      { fallback: true },
      { classifierStage: "all" as const },
      { from: NOW - 45 * 60_000, to: NOW - 20 * 60_000 },
    ];
    for (const filters of historyFilters) {
      let legacyCursor: string | null | undefined = null;
      let unifiedCursor: string | null | undefined = null;
      for (let pageIndex = 0; pageIndex < 10; pageIndex += 1) {
        const legacyPage = await queryRequestHistory(filters, legacyCursor, 7);
        const unifiedPage = await queryUnifiedRequestHistory(filters, unifiedCursor, 7, adapterOpts);
        expect(unifiedPage).not.toBeNull();
        expect(unifiedPage!.rows).toEqual(legacyPage.rows);
        expect(unifiedPage!.hasMore).toBe(legacyPage.hasMore);
        expect(unifiedPage!.nextCursor).toBe(legacyPage.nextCursor);
        expect(unifiedPage!.meta.indexedRows).toBe(legacyPage.meta.indexedRows);
        expect(unifiedPage!.meta.lastError).toBeNull();
        if (!legacyPage.hasMore) break;
        legacyCursor = legacyPage.nextCursor;
        unifiedCursor = unifiedPage!.nextCursor;
      }
    }
    expect(await readUnifiedRequestHistoryRowById("req-u-0005", adapterOpts))
      .toEqual(await requestHistoryRowById("req-u-0005"));
    expect(await readUnifiedRequestHistoryRowById("req-does-not-exist", adapterOpts)).toBeNull();
    await expect(queryUnifiedRequestHistory({}, "not-a-valid-cursor", 5, adapterOpts)).rejects.toThrow(InvalidCursorError);

    // 4. Routing analytics parity.
    const analyticsCases = [
      { filters: {}, maxRows: 500 },
      { filters: { provider: "openai" }, maxRows: 500 },
      { filters: { profileId: "prof-fast" }, maxRows: 500 },
      { filters: { from: NOW - 50 * 60_000, to: NOW - 10 * 60_000 }, maxRows: 10 },
    ];
    for (const { filters, maxRows } of analyticsCases) {
      const legacyAnalytics = await computeRoutingAnalytics(filters, { maxRows });
      const unifiedAnalytics = await computeUnifiedRoutingAnalytics(filters, {
        ...adapterOpts,
        maxRows,
        now: legacyAnalytics.generatedAt,
      });
      expect(unifiedAnalytics).toEqual(legacyAnalytics);
    }

    // 5. Passive lagged read: rebuild (no sidecars), append tail rows, verify passive mode folds suffix with 0 writes and 0 sidecars.
    await rebuildUsageIndex({ configDir: testDir });
    const dbPath = usageIndexPath(testDir);
    expect(existsSync(`${dbPath}-wal`)).toBe(false);
    expect(existsSync(`${dbPath}-shm`)).toBe(false);
    const beforePassiveDigest = sha256File(dbPath);
    seedLedger(5, 36);
    resetUsageAggregateCacheForTests();
    const legacyAfterAppend = await getFilteredUsageAggregate({ provider: "openai" });
    const passiveUnified = await readUnifiedUsageSummary({ provider: "openai" }, {
      ...adapterOpts,
      passive: true,
      range: "30d",
      surface: "all",
      now: NOW,
    });
    expect(passiveUnified).not.toBeNull();
    expect(passiveUnified!.summary).toEqual(legacyAfterAppend.accumulator.summarize("30d", NOW, "all"));
    expect(sha256File(dbPath)).toBe(beforePassiveDigest);
    expect(existsSync(`${dbPath}-wal`)).toBe(false);
    expect(existsSync(`${dbPath}-shm`)).toBe(false);
  });

  test("preserves index with zero rebuild on version-compatible schema bump and flags incompatible reader bumps", async () => {
    seedLedger(15);
    const initial = await rebuildUsageIndex({ configDir: testDir });
    const dbPath = usageIndexPath(testDir);
    const initialIno = statSync(dbPath).ino;
    expect(initial.generation.length).toBeGreaterThan(0);

    // Simulate a forward-compatible v2 schema with min_reader_version = 1 and an additive meta key.
    const bumpDb = new Database(dbPath, { readwrite: true });
    bumpDb.query("INSERT INTO schema_meta (key, value) VALUES ('schema_version', '2') ON CONFLICT(key) DO UPDATE SET value = excluded.value").run();
    bumpDb.query("INSERT INTO schema_meta (key, value) VALUES ('min_reader_version', '1') ON CONFLICT(key) DO UPDATE SET value = excluded.value").run();
    bumpDb.query("INSERT INTO schema_meta (key, value) VALUES ('additive_feature', 'v2_ready') ON CONFLICT(key) DO UPDATE SET value = excluded.value").run();
    bumpDb.close();

    const compatHealth = readUnifiedUsageIndexHealth({ configDir: testDir });
    expect(compatHealth).toMatchObject({
      state: "current",
      reason: null,
      compatibility: "compatible_upgrade",
      schemaVersion: 2,
      minReaderVersion: 1,
      lagBytes: 0,
      generation: initial.generation,
    });

    // Append new rows and refresh: compatible version bump must append incrementally with ZERO rebuild.
    seedLedger(5, 15);
    const refreshed = await refreshUsageIndex({ configDir: testDir });
    expect(refreshed.generation).toBe(initial.generation);
    expect(statSync(dbPath).ino).toBe(initialIno);
    expect(refreshed.schemaVersion).toBe(2);
    expect(refreshed.minReaderVersion).toBe(1);
    expect(refreshed.filterIndexedRows).toBe(20);
    expect(refreshed.historyIndexedRows).toBe(20);

    // Opt-in queries read all 20 rows seamlessly on the compatible upgraded DB without rebuilding.
    const page = await queryUnifiedRequestHistory({}, null, 25, { enabled: true });
    expect(page?.rows).toHaveLength(20);
    expect(page?.meta.schemaVersion).toBe(2);

    // Incompatible version bump (min_reader_version = 2 > reader v1): health reports incompatible, passive refuses, active rebuilds cleanly.
    const breakingDb = new Database(dbPath, { readwrite: true });
    breakingDb.query("INSERT INTO schema_meta (key, value) VALUES ('min_reader_version', '2') ON CONFLICT(key) DO UPDATE SET value = excluded.value").run();
    breakingDb.close();

    const breakingHealth = readUnifiedUsageIndexHealth({ configDir: testDir });
    expect(breakingHealth).toMatchObject({
      state: "stale",
      reason: "schema",
      compatibility: "incompatible_newer_reader_required",
      schemaVersion: 2,
      minReaderVersion: 2,
      lagBytes: null,
    });
    expect(await queryUnifiedRequestHistory({}, null, 10, { enabled: true, passive: true })).toBeNull();

    const rebuilt = await refreshUsageIndex({ configDir: testDir });
    expect(rebuilt.schemaVersion).toBe(1);
    expect(rebuilt.minReaderVersion).toBe(1);
    expect(rebuilt.generation).not.toBe(initial.generation);
    expect(rebuilt.historyIndexedRows).toBe(20);
  });

  test("fails closed on passive APFS drift mismatch, same-size rewrite, unknown torn diagnostics, rows_missing, and lagged history/analytics, and clears provisional torn suffix on facets", async () => {
    const row429 = JSON.stringify(makeEntry(0, { requestId: "req-429-fixed", status: 429, terminalStatus: "completed" }));
    writeFileSync(ledgerFile(), `${row429}\n`, "utf8");
    await rebuildUsageIndex({ configDir: testDir });
    const dbPath = usageIndexPath(testDir);

    // 1. Passive lagged history/rowById/analytics reject lagged snapshots rather than omitting newest rows.
    const tailRow = JSON.stringify(makeEntry(1, { requestId: "req-lag-tail", status: 200 }));
    appendFileSync(ledgerFile(), `${tailRow}\n`, "utf8");
    expect(await queryUnifiedRequestHistory({}, null, 10, { enabled: true, passive: true })).toBeNull();
    expect(await readUnifiedRequestHistoryRowById("req-lag-tail", { enabled: true, passive: true })).toBeUndefined();
    expect(await computeUnifiedRoutingAnalytics({}, { enabled: true, passive: true })).toBeNull();

    // 2. Passive source facets clear a provisional torn-invalid diagnostic once the trailing line completes.
    const splitLine = JSON.stringify(makeEntry(2, { requestId: "req-torn-complete", status: 200 }));
    const half = Math.floor(splitLine.length / 2);
    appendFileSync(ledgerFile(), splitLine.slice(0, half), "utf8");
    const tornMeta = await rebuildUsageIndex({ configDir: testDir });
    expect(tornMeta.tornSuffix).toBe("invalid");
    expect(tornMeta.invalidRows).toBe(1);
    appendFileSync(ledgerFile(), `${splitLine.slice(half)}\n`, "utf8");
    const passiveFacets = await readUnifiedSourceFacets(
      { client: "all", device: { kind: "all" } },
      ["key-a", "key-b"],
      { enabled: true, passive: true, now: NOW },
    );
    expect(passiveFacets).not.toBeNull();
    expect(passiveFacets!.usageIncomplete).toBe(false);

    // 3. Same-size in-place rewrite (429 -> 200, mtime bumped) is rejected by passive analytics.
    writeFileSync(ledgerFile(), `${row429}\n`, "utf8");
    await rebuildUsageIndex({ configDir: testDir });
    const rewritten200 = row429.replace('"status":429', '"status":200');
    expect(Buffer.byteLength(rewritten200)).toBe(Buffer.byteLength(row429));
    writeFileSync(ledgerFile(), `${rewritten200}\n`, "utf8");
    const bumped = new Date(Date.now() + 5_000);
    utimesSync(ledgerFile(), bumped, bumped);
    expect(await computeUnifiedRoutingAnalytics({}, { enabled: true, passive: true })).toBeNull();

    // 4. Unverified APFS st_dev drift with mismatched boundary_digest fails closed on passive reads.
    writeFileSync(ledgerFile(), `${row429}\n`, "utf8");
    await rebuildUsageIndex({ configDir: testDir });
    const origPlatform = process.platform;
    Object.defineProperty(process, "platform", { value: "darwin", configurable: true });
    try {
      const driftDb = new Database(dbPath, { readwrite: true });
      driftDb.query("UPDATE schema_meta SET value = '9999999' WHERE key = 'source_dev'").run();
      driftDb.query("UPDATE schema_meta SET value = 'deadbeef' WHERE key = 'boundary_digest'").run();
      driftDb.close();
      expect(await readUnifiedUsageSummary({}, { enabled: true, passive: true })).toBeNull();
      expect(await computeUnifiedRoutingAnalytics({}, { enabled: true, passive: true })).toBeNull();
    } finally {
      Object.defineProperty(process, "platform", { value: origPlatform, configurable: true });
    }

    // 5. Unknown torn diagnostics and missing usage_rows fail closed on passive reads.
    await rebuildUsageIndex({ configDir: testDir });
    const diagDb = new Database(dbPath, { readwrite: true });
    diagDb.query("UPDATE schema_meta SET value = 'unknown' WHERE key = 'torn_suffix'").run();
    diagDb.query("UPDATE schema_meta SET value = '1' WHERE key = 'invalid_rows'").run();
    diagDb.close();
    expect(await readUnifiedUsageSummary({}, { enabled: true, passive: true })).toBeNull();

    await rebuildUsageIndex({ configDir: testDir });
    const missingRowsDb = new Database(dbPath, { readwrite: true });
    missingRowsDb.exec("DELETE FROM usage_rows");
    missingRowsDb.close();
    expect(await readUnifiedUsageSummary({}, { enabled: true, passive: true })).toBeNull();
    // Active refresh and adapter calls self-heal rows_missing via rebuild instead of stalling at null.
    const healed = await readUnifiedUsageSummary({}, { enabled: true, now: NOW });
    expect(healed).not.toBeNull();
    expect(healed!.meta.filterIndexedRows).toBe(1);

    // 6. Passive summary/facets fall back cleanly to null on boundary mismatch (never uncaught UsageLedgerRebuildRequiredError).
    await rebuildUsageIndex({ configDir: testDir });
    const badDigestDb = new Database(dbPath, { readwrite: true });
    badDigestDb.query("UPDATE schema_meta SET value = '0000' WHERE key = 'boundary_digest'").run();
    badDigestDb.close();
    appendFileSync(ledgerFile(), `${tailRow}\n`, "utf8");
    expect(await readUnifiedUsageSummary({}, { enabled: true, passive: true })).toBeNull();
    expect(await readUnifiedSourceFacets({ client: "all", device: { kind: "all" } }, ["key-a"], { enabled: true, passive: true })).toBeNull();

    // 7. Unreadable ledger path (directory at usage.jsonl) returns structured health across missing and existing DB states without throwing.
    const badHome = join(testDir, "bad-ledger-home");
    mkdirSync(join(badHome, "usage.jsonl"), { recursive: true });
    expect(readUnifiedUsageIndexHealth({ configDir: badHome })).toMatchObject({
      state: "missing",
      compatibility: "missing",
      lagBytes: null,
      lastError: "unreadable_ledger",
    });
    expect(inspectUsageIndexHealth({ configDir: badHome })).toEqual({ state: "stale", reason: "unreadable" });

    const existingDbBadLedgerHome = join(testDir, "existing-db-bad-ledger");
    mkdirSync(existingDbBadLedgerHome, { recursive: true });
    writeFileSync(join(existingDbBadLedgerHome, "usage.jsonl"), `${tailRow}\n`, "utf8");
    await rebuildUsageIndex({ configDir: existingDbBadLedgerHome });
    unlinkSync(join(existingDbBadLedgerHome, "usage.jsonl"));
    mkdirSync(join(existingDbBadLedgerHome, "usage.jsonl"), { recursive: true });
    expect(readUnifiedUsageIndexHealth({ configDir: existingDbBadLedgerHome })).toMatchObject({
      state: "stale",
      reason: "unreadable",
      compatibility: "compatible",
      schemaVersion: USAGE_INDEX_SCHEMA_VERSION,
      rowCount: 1,
      lagBytes: null,
      lastError: "unreadable_ledger",
    });
    expect(inspectUsageIndexHealth({ configDir: existingDbBadLedgerHome })).toEqual({
      state: "stale",
      reason: "unreadable",
    });
  });
});
