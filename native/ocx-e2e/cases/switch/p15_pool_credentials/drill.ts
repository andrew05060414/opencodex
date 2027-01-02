import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { startFakeOAuthIdp, type FakeOAuthIdpHandle, type FakeOAuthIdpMetrics } from "./idp";
import {
  atomicWriteJson,
  bumpWriterEpochFence,
  clearOwnedProcesses,
  findUnresolvedPaidOperations,
  isProcessAlive,
  listWalRecords,
  minimalChildEnv,
  readCooldowns,
  readJsonOrDefault,
  readOwnedProcesses,
  readSpendLedger,
  readThreadAffinity,
  readWriterEpochFence,
  saveThreadAffinity,
  writeCooldowns,
  type AuthProviderSet,
  type AuthStoreDoc,
  type CodexAccountsDoc,
  type CodexPoolAccountRecord,
  type EngineId,
  type UnresolvedPaidOp,
} from "./stores";

export type CrashStep =
  | "none"
  | "step2-before-drain"
  | "step3-during-wal-recovery"
  | "step4a-after-rotated-wal"
  | "step4b-after-epoch-bump"
  | "step5-after-candidate-refresh";

export type UnresolvedPaidLedger =
  | "codex-reset-credit"
  | "anthropic-reset-grant"
  | "anthropic2-reset-grant"
  | "grok-reset-coupon"
  | "grok-v1-redeem-failed"
  | "corrupt-ledger";

export interface SwitchDrillOptions {
  crashStep?: CrashStep;
  unresolvedPaidLedger?: UnresolvedPaidLedger;
  preserveOmitRefresh?: boolean;
}

export interface Section13Criteria {
  zeroRelogins: boolean;
  zeroReusedRefreshTokens: boolean;
  zeroDuplicateUpstreamSends: boolean;
  affinityAndCooldownContinuity: boolean;
  zeroResidualChildProcesses: boolean;
  unknownFieldsPreserved: boolean;
  zeroDoubleRedemptionsAndSpendMatch: boolean;
  monotonicWriterEpoch: boolean;
}

export interface SwitchDrillReport {
  refused: boolean;
  refusedReason: string | null;
  unresolvedOps: UnresolvedPaidOp[];
  epochHistory: number[];
  staleWriterBlocked: boolean;
  orphanReaped: boolean;
  retiredGrantBlockedReplay: boolean;
  sharedCodexTokenMatchedAfterRollback: boolean;
  cooldownRespectedByRust: boolean;
  cooldownRespectedByTsAfterRollback: boolean;
  affinityPreservedByRust: boolean;
  affinityPreservedByTsAfterRollback: boolean;
  spawnedPids: number[];
  residualPids: number[];
  reloginAccounts: string[];
  unknownFieldsBefore: Record<string, unknown>;
  unknownFieldsAfter: Record<string, unknown>;
  spendLedgerTotal: number;
  idpMetrics: FakeOAuthIdpMetrics;
  criteria: Section13Criteria;
  passed: boolean;
  failures: string[];
}

const CASE_DIR = dirname(import.meta.path);
const ENGINE_WORKER_PATH = join(CASE_DIR, "engine-worker.ts");
const FAKE_CLI_PATH = join(CASE_DIR, "fake-cli.ts");

const SECRET_PREFIXES = [
  "anth-rt-",
  "anth-at-",
  "nous-rt-",
  "ghr_",
  "ghu_",
  "cop-sess-",
  "kimi-rt-",
  "codex-rt-",
  "eyJ",
] as const;

const UNKNOWN_AUTH_ROOT = { schemaHint: "future-v9", flags: ["keep-me", 42] };
const UNKNOWN_AUTH_SET = { futurePoolWeight: 0.75 };
const UNKNOWN_AUTH_ACCOUNT = { futureRegionPin: "eu-central-1" };
const UNKNOWN_AUTH_CRED = { futureIssuerClaim: { nested: true, items: [1, 2, 3] } };
const UNKNOWN_CODEX_ROOT = { futureCodexSection: { version: 7, enabled: true } };
const UNKNOWN_CODEX_RECORD = { futureRecordBadge: "tier-gold" };
const UNKNOWN_CODEX_TOKEN = { futureTokenMeta: ["a", "b"] };

interface WorkerHandle {
  readonly pid: number;
  readonly engine: EngineId;
  call(payload: Record<string, unknown>): Promise<Record<string, unknown>>;
  callOk(payload: Record<string, unknown>): Promise<Record<string, unknown>>;
  drainAndStop(): Promise<void>;
  callExpectCrash(payload: Record<string, unknown>): Promise<number | null>;
  killHard(): Promise<void>;
}

async function* readLines(stream: ReadableStream<Uint8Array>): AsyncGenerator<string> {
  const reader = stream.getReader();
  const decoder = new TextDecoder();
  let buf = "";
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      buf += decoder.decode(value, { stream: true });
      let idx = buf.indexOf("\n");
      while (idx !== -1) {
        const line = buf.slice(0, idx).trim();
        buf = buf.slice(idx + 1);
        idx = buf.indexOf("\n");
        if (line) yield line;
      }
    }
  } finally {
    reader.releaseLock();
  }
}

function spawnWorker(
  home: string,
  engine: EngineId,
  idpUrl: string,
  cliLedgerPath: string,
  spawnedPids: number[],
): WorkerHandle {
  const proc = Bun.spawn([process.execPath, ENGINE_WORKER_PATH], {
    env: minimalChildEnv({
      OPENCODEX_HOME: home,
      P15_ENGINE: engine,
      P15_IDP_URL: idpUrl,
      P15_FAKE_CLI_PATH: FAKE_CLI_PATH,
      P15_CLI_LEDGER_PATH: cliLedgerPath,
    }),
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
  });
  spawnedPids.push(proc.pid);
  const lines = readLines(proc.stdout);

  const call = async (payload: Record<string, unknown>): Promise<Record<string, unknown>> => {
    proc.stdin.write(JSON.stringify(payload) + "\n");
    const next = await lines.next();
    if (next.done) {
      const stderr = await new Response(proc.stderr).text();
      throw new Error(`${engine} worker exited unexpectedly during ${String(payload.cmd)}: ${stderr}`);
    }
    return JSON.parse(next.value) as Record<string, unknown>;
  };

  return {
    pid: proc.pid,
    engine,
    call,
    async callOk(payload: Record<string, unknown>): Promise<Record<string, unknown>> {
      const res = await call(payload);
      if (res.ok !== true) {
        throw new Error(`${engine} worker command ${String(payload.cmd)} failed: ${JSON.stringify(res)}`);
      }
      return res;
    },
    async drainAndStop(): Promise<void> {
      proc.stdin.write(JSON.stringify({ cmd: "drain_and_stop" }) + "\n");
      await lines.next();
      await proc.exited;
    },
    async callExpectCrash(payload: Record<string, unknown>): Promise<number | null> {
      proc.stdin.write(JSON.stringify(payload) + "\n");
      await proc.exited;
      return proc.exitCode;
    },
    async killHard(): Promise<void> {
      try {
        proc.kill("SIGKILL");
      } catch {
        // already exited
      }
      await proc.exited;
    },
  };
}

function reapOwnedChildren(home: string, spawnedPids: number[]): number {
  const owned = readOwnedProcesses(home);
  let reaped = 0;
  for (const entry of owned) {
    if (!spawnedPids.includes(entry.pid)) spawnedPids.push(entry.pid);
    if (isProcessAlive(entry.pid)) {
      reaped += 1;
      try {
        process.kill(entry.pid, "SIGTERM");
      } catch {
        // already gone
      }
      const deadline = Date.now() + 1_500;
      while (isProcessAlive(entry.pid) && Date.now() < deadline) {
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);
      }
      if (isProcessAlive(entry.pid)) {
        try {
          process.kill(entry.pid, "SIGKILL");
        } catch {
          // already gone
        }
      }
    }
  }
  clearOwnedProcesses(home);
  return reaped;
}

export function seedFullLoadHome(home: string): void {
  mkdirSync(home, { recursive: true, mode: 0o700 });
  const authDoc: AuthStoreDoc = {
    xFutureAuthRoot: structuredClone(UNKNOWN_AUTH_ROOT),
    anthropic: {
      activeAccountId: "acct-anthropic-1",
      xFutureSetField: structuredClone(UNKNOWN_AUTH_SET),
      accounts: [
        {
          id: "acct-anthropic-1",
          xFutureAccountField: structuredClone(UNKNOWN_AUTH_ACCOUNT),
          credential: {
            access: "anth-at-0",
            refresh: "anth-rt-0",
            expires: 1,
            accountId: "acct-anthropic-1",
            xFutureCredField: structuredClone(UNKNOWN_AUTH_CRED),
          },
        },
      ],
    },
    nous: {
      activeAccountId: "acct-nous-1",
      accounts: [
        {
          id: "acct-nous-1",
          credential: { access: "nous-at-0", refresh: "nous-rt-0", expires: 1, accountId: "acct-nous-1" },
        },
      ],
    },
    "github-copilot": {
      activeAccountId: "acct-gh-1",
      accounts: [
        {
          id: "acct-gh-1",
          credential: {
            access: "cop-sess-0",
            refresh: "ghr_0",
            expires: 1,
            accountId: "acct-gh-1",
            githubCopilotHost: "github.com",
          },
        },
      ],
    },
    kimi: {
      activeAccountId: "acct-kimi-1",
      accounts: [
        {
          id: "acct-kimi-1",
          credential: { access: "kimi-at-0", refresh: "kimi-rt-0", expires: 1, accountId: "acct-kimi-1" },
        },
      ],
    },
    chatgpt: {
      activeAccountId: "acct-codex-1",
      accounts: [
        {
          id: "acct-codex-1",
          credential: { access: "codex-at-0", refresh: "codex-rt-0", expires: 1, accountId: "org-codex-1" },
        },
      ],
    },
  };
  atomicWriteJson(join(home, "auth.json"), authDoc);

  const codexDoc: CodexAccountsDoc = {
    xFutureCodexRoot: structuredClone(UNKNOWN_CODEX_ROOT),
    "pool-1": {
      generation: 1,
      xFuturePoolRecord: structuredClone(UNKNOWN_CODEX_RECORD),
      credential: {
        accessToken: "codex-at-0",
        refreshToken: "codex-rt-0",
        expiresAt: 1,
        chatgptAccountId: "org-codex-1",
        xFuturePoolToken: structuredClone(UNKNOWN_CODEX_TOKEN),
      },
    },
    "pool-2": {
      generation: 1,
      credential: {
        accessToken: "codex-at-pool2",
        refreshToken: "codex-rt-pool2",
        expiresAt: Date.now() + 3_600_000,
        chatgptAccountId: "org-codex-2",
      },
    },
  };
  atomicWriteJson(join(home, "codex-accounts.json"), codexDoc);

  writeCooldowns(home, {
    "openai:gpt-5.4-cooled": {
      cooldownUntil: Date.now() + 600_000,
      status: 429,
      quotaExhausted: true,
    },
  });
  saveThreadAffinity(home, "thread-p15-affinity-1", "shared", "pool-1");
}

function seedUnresolvedPaidOp(home: string, ledger: UnresolvedPaidLedger): void {
  const now = Date.now();
  if (ledger === "codex-reset-credit") {
    atomicWriteJson(join(home, "reset-credit-auto-redeem.json"), {
      version: 1,
      entries: [
        {
          accountKey: "pool-1",
          grantedAt: new Date(now - 60_000).toISOString(),
          expiresAt: new Date(now + 300_000).toISOString(),
          redeemRequestId: "op-codex-unresolved-1",
          state: "dispatched",
          updatedAt: now,
        },
      ],
    });
  } else if (ledger === "anthropic-reset-grant" || ledger === "anthropic2-reset-grant") {
    const filename = ledger === "anthropic2-reset-grant"
      ? "anthropic2-reset-grant-ledger.json"
      : "anthropic-reset-grant-ledger.json";
    atomicWriteJson(join(home, filename), {
      version: 1,
      operations: {
        [`op-${ledger}-1`]: {
          accountId: "acct-anthropic-1",
          grantId: "grant-1",
          orgDigest: "synthetic-digest",
          status: "open",
          attempts: 1,
          leaseUntil: now + 90_000,
          createdAt: now,
          updatedAt: now,
        },
      },
    });
  } else if (ledger === "grok-reset-coupon") {
    atomicWriteJson(join(home, "grok-reset-coupon-ledger.json"), {
      version: 2,
      operations: {
        "op-grok-unresolved-1": {
          accountId: "acct-grok-1",
          status: "attempted",
          createdAt: now,
          updatedAt: now,
        },
      },
    });
  } else if (ledger === "grok-v1-redeem-failed") {
    atomicWriteJson(join(home, "grok-reset-coupon-ledger.json"), {
      version: 1,
      operations: {
        "op-grok-v1-ambiguous": {
          accountId: "acct-grok-1",
          status: "failed",
          code: "redeem_failed",
          createdAt: now,
          updatedAt: now,
        },
      },
    });
  } else {
    writeFileSync(join(home, "anthropic-reset-grant-ledger.json"), "{corrupt-json", { mode: 0o600 });
  }
}

export function extractUnknownFields(home: string): Record<string, unknown> {
  const auth = readJsonOrDefault<AuthStoreDoc>(join(home, "auth.json"), {});
  const anth = auth.anthropic as AuthProviderSet | undefined;
  const anthAcct = anth?.accounts?.[0];
  const codex = readJsonOrDefault<CodexAccountsDoc>(join(home, "codex-accounts.json"), {});
  const pool1 = codex["pool-1"] as CodexPoolAccountRecord | undefined;
  return {
    xFutureAuthRoot: auth.xFutureAuthRoot,
    xFutureSetField: anth?.xFutureSetField,
    xFutureAccountField: anthAcct?.xFutureAccountField,
    xFutureCredField: anthAcct?.credential?.xFutureCredField,
    xFutureCodexRoot: codex.xFutureCodexRoot,
    xFuturePoolRecord: pool1?.xFuturePoolRecord,
    xFuturePoolToken: pool1?.credential?.xFuturePoolToken,
  };
}

function readSharedCodexTokens(home: string): { chatgptRefresh: string; poolRefresh: string; poolGen: number } {
  const auth = readJsonOrDefault<AuthStoreDoc>(join(home, "auth.json"), {});
  const chatgpt = auth.chatgpt as AuthProviderSet;
  const codex = readJsonOrDefault<CodexAccountsDoc>(join(home, "codex-accounts.json"), {});
  const pool1 = codex["pool-1"] as CodexPoolAccountRecord;
  return {
    chatgptRefresh: chatgpt.accounts[0]!.credential.refresh,
    poolRefresh: pool1.credential!.refreshToken,
    poolGen: pool1.generation,
  };
}

function collectReloginAccounts(home: string): string[] {
  const auth = readJsonOrDefault<AuthStoreDoc>(join(home, "auth.json"), {});
  const relogins: string[] = [];
  for (const [provider, raw] of Object.entries(auth)) {
    if (!raw || typeof raw !== "object" || !Array.isArray((raw as AuthProviderSet).accounts)) continue;
    for (const acct of (raw as AuthProviderSet).accounts) {
      if (acct.needsReauth === true) relogins.push(`${provider}:${acct.id}`);
    }
  }
  return relogins;
}

function scanForSecretLeaks(paths: readonly string[]): string[] {
  const leaks: string[] = [];
  for (const filePath of paths) {
    if (!existsSync(filePath)) continue;
    const text = readFileSync(filePath, "utf8");
    for (const prefix of SECRET_PREFIXES) {
      if (text.includes(prefix)) leaks.push(`secret prefix "${prefix}" leaked into ${filePath}`);
    }
  }
  return leaks;
}

export function evaluateSection13Criteria(report: Omit<SwitchDrillReport, "criteria" | "passed" | "failures">): {
  criteria: Section13Criteria;
  passed: boolean;
  failures: string[];
} {
  const monotonic = report.epochHistory.length > 0
    && report.epochHistory.every((val, idx) => idx === 0 || val > report.epochHistory[idx - 1]!);
  const criteria: Section13Criteria = {
    zeroRelogins: report.reloginAccounts.length === 0,
    zeroReusedRefreshTokens:
      report.idpMetrics.reusedRefreshTokens.length === 0 && report.idpMetrics.revokedAccounts.length === 0,
    zeroDuplicateUpstreamSends: report.idpMetrics.duplicateUpstreamSends.length === 0,
    affinityAndCooldownContinuity:
      report.cooldownRespectedByRust
      && report.cooldownRespectedByTsAfterRollback
      && report.affinityPreservedByRust
      && report.affinityPreservedByTsAfterRollback,
    zeroResidualChildProcesses: report.residualPids.length === 0,
    unknownFieldsPreserved: isDeepStrictEqual(report.unknownFieldsBefore, report.unknownFieldsAfter),
    zeroDoubleRedemptionsAndSpendMatch:
      report.idpMetrics.duplicateRedemptions.length === 0
      && report.spendLedgerTotal === report.idpMetrics.totalRedemptionSpend,
    monotonicWriterEpoch: monotonic && report.staleWriterBlocked,
  };
  const failures = Object.entries(criteria)
    .filter(([, ok]) => !ok)
    .map(([name]) => `section-13 criterion failed: ${name}`);
  return { criteria, passed: failures.length === 0, failures };
}

export async function runSwitchDrill(options: SwitchDrillOptions = {}): Promise<SwitchDrillReport> {
  const crashStep = options.crashStep ?? "none";
  const scratch = mkdtempSync(join(tmpdir(), "ocx-p15-switch-drill-"));
  const home = join(scratch, "ocx-home");
  const cliLedgerPath = join(scratch, "acp-cli-ledger.jsonl");
  const spawnedPids: number[] = [];
  const activeWorkers: WorkerHandle[] = [];
  let idp: FakeOAuthIdpHandle | undefined;

  const spawnTracked = (engine: EngineId) => {
    const worker = spawnWorker(home, engine, idp!.url, cliLedgerPath, spawnedPids);
    activeWorkers.push(worker);
    return worker;
  };

  try {
    idp = startFakeOAuthIdp({ preserveOmitRefresh: options.preserveOmitRefresh ?? true });
    seedFullLoadHome(home);
    if (options.unresolvedPaidLedger) {
      seedUnresolvedPaidOp(home, options.unresolvedPaidLedger);
    }

    const unknownFieldsBefore = extractUnknownFields(home);
    const epochHistory: number[] = [];
    let staleWriterBlocked = true;
    let orphanReaped = false;
    let retiredGrantBlockedReplay = false;
    let sharedCodexTokenMatchedAfterRollback = true;

    const ts1 = spawnTracked("ts");
    const lease1 = await ts1.callOk({ cmd: "acquire_lease" });
    epochHistory.push(Number(lease1.writerEpoch));

    if (options.unresolvedPaidLedger) {
      const unresolvedOps = findUnresolvedPaidOperations(home);
      const beforeEpoch = readWriterEpochFence(home);
      await ts1.drainAndStop();
      const afterEpoch = readWriterEpochFence(home);
      const residualPids = spawnedPids.filter(pid => isProcessAlive(pid));
      const base = {
        refused: unresolvedOps.length > 0,
        refusedReason: unresolvedOps.length > 0 ? "unresolved_paid_operation" : null,
        unresolvedOps,
        epochHistory: beforeEpoch === afterEpoch ? epochHistory : [...epochHistory, afterEpoch],
        staleWriterBlocked: true,
        orphanReaped: false,
        retiredGrantBlockedReplay: false,
        sharedCodexTokenMatchedAfterRollback: true,
        cooldownRespectedByRust: true,
        cooldownRespectedByTsAfterRollback: true,
        affinityPreservedByRust: true,
        affinityPreservedByTsAfterRollback: true,
        spawnedPids,
        residualPids,
        reloginAccounts: collectReloginAccounts(home),
        unknownFieldsBefore,
        unknownFieldsAfter: extractUnknownFields(home),
        spendLedgerTotal: readSpendLedger(home).reduce((s, r) => s + r.costUnits, 0),
        idpMetrics: idp.metrics(),
      };
      return { ...base, ...evaluateSection13Criteria(base) };
    }

    await ts1.callOk({
      cmd: "redeem_paid",
      operationId: "op-paid-1",
      provider: "anthropic",
      accountId: "acct-anthropic-1",
      costUnits: 5,
    });
    if (findUnresolvedPaidOperations(home).length > 0) {
      throw new Error("unexpected unresolved paid ops after settled redemption");
    }

    await ts1.callOk({ cmd: "refresh_account", kind: "preserve-if-absent" });
    await ts1.callOk({ cmd: "refresh_account", kind: "mandatory-rotate" });

    if (crashStep === "step2-before-drain") {
      await ts1.callExpectCrash({ cmd: "start_acp_turn", callId: "acp-step2", crashBeforeDrain: true });
      const reapedCount = reapOwnedChildren(home, spawnedPids);
      orphanReaped = reapedCount >= 1;
    } else if (crashStep === "step3-during-wal-recovery") {
      await ts1.callExpectCrash({
        cmd: "refresh_account",
        kind: "shared-kimi",
        crashAt: "after-idp-before-rotated-wal",
      });
      if (listWalRecords(home).length !== 1) throw new Error("expected 1 dispatched WAL after step 3 crash");
      const recoveryCrasher = spawnTracked("rust");
      const rLease = await recoveryCrasher.callOk({ cmd: "acquire_lease" });
      epochHistory.push(Number(rLease.writerEpoch));
      await recoveryCrasher.callExpectCrash({ cmd: "recover_wal", crashDuringRecovery: true });
      if (listWalRecords(home).length !== 1) throw new Error("WAL disappeared during crashed recovery");
    } else if (crashStep === "step4a-after-rotated-wal") {
      await ts1.callExpectCrash({ cmd: "refresh_account", kind: "dual-call", crashAt: "after-rotated-wal" });
      if (listWalRecords(home).length !== 1) throw new Error("expected 1 rotated WAL after step 4a crash");
    } else if (crashStep === "step4b-after-epoch-bump") {
      const acpStart = await ts1.callOk({ cmd: "start_acp_turn", callId: "acp-step4b" });
      if (typeof acpStart.childPid === "number") spawnedPids.push(acpStart.childPid);
      await ts1.callOk({ cmd: "complete_acp_turn", callId: "acp-step4b" });
      const authBefore = readFileSync(join(home, "auth.json"), "utf8");
      const codexBefore = readFileSync(join(home, "codex-accounts.json"), "utf8");
      const bumped = bumpWriterEpochFence(home, "rust", process.pid);
      epochHistory.push(bumped);
      const staleRefresh = await ts1.call({ cmd: "refresh_account", kind: "preserve-if-absent" });
      const staleRedeem = await ts1.call({
        cmd: "redeem_paid",
        operationId: "op-stale-should-fail",
        provider: "anthropic",
        accountId: "acct-anthropic-1",
        costUnits: 99,
      });
      const authAfter = readFileSync(join(home, "auth.json"), "utf8");
      const codexAfter = readFileSync(join(home, "codex-accounts.json"), "utf8");
      staleWriterBlocked = staleRefresh.ok === false
        && String(staleRefresh.error).includes("HOME_LEASE_STALE_EPOCH")
        && staleRedeem.ok === false
        && String(staleRedeem.error).includes("HOME_LEASE_STALE_EPOCH")
        && authBefore === authAfter
        && codexBefore === codexAfter;
      await ts1.killHard();
    } else {
      const acpStart = await ts1.callOk({ cmd: "start_acp_turn", callId: "acp-clean" });
      if (typeof acpStart.childPid === "number") spawnedPids.push(acpStart.childPid);
      await ts1.callOk({ cmd: "complete_acp_turn", callId: "acp-clean" });
      await ts1.callOk({ cmd: "refresh_account", kind: "dual-call" });
      await ts1.callOk({ cmd: "refresh_account", kind: "shared-kimi" });
      await ts1.callOk({ cmd: "refresh_account", kind: "codex-shared" });
      await ts1.drainAndStop();
    }

    reapOwnedChildren(home, spawnedPids);

    const rust1 = spawnTracked("rust");
    const rustLease = await rust1.callOk({ cmd: "acquire_lease" });
    epochHistory.push(Number(rustLease.writerEpoch));
    const rustRecover = await rust1.callOk({ cmd: "recover_wal" });

    if (crashStep === "step3-during-wal-recovery") {
      if (rustRecover.retiredDispatched !== 1) {
        throw new Error(`expected retiredDispatched === 1 on step3, got ${JSON.stringify(rustRecover)}`);
      }
      const rustKimiRetry = await rust1.call({ cmd: "refresh_account", kind: "shared-kimi" });
      retiredGrantBlockedReplay = rustKimiRetry.ok === false && rustKimiRetry.error === "grant_retired";
      await rust1.callOk({ cmd: "refresh_account", kind: "dual-call" });
      await rust1.callOk({ cmd: "refresh_account", kind: "mandatory-rotate" });
      await rust1.callOk({ cmd: "refresh_account", kind: "codex-shared" });
    } else if (crashStep === "step4a-after-rotated-wal") {
      if (rustRecover.recovered !== 1) {
        throw new Error(`expected recovered === 1 on step4a, got ${JSON.stringify(rustRecover)}`);
      }
      await rust1.callOk({ cmd: "refresh_account", kind: "codex-shared" });
      await rust1.callOk({ cmd: "refresh_account", kind: "shared-kimi" });
    } else {
      await rust1.callOk({ cmd: "refresh_account", kind: "dual-call" });
      await rust1.callOk({ cmd: "refresh_account", kind: "mandatory-rotate" });
      await rust1.callOk({ cmd: "refresh_account", kind: "codex-shared" });
    }

    const rustPaidReplay = await rust1.callOk({
      cmd: "redeem_paid",
      operationId: "op-paid-1",
      provider: "anthropic",
      accountId: "acct-anthropic-1",
      costUnits: 5,
    });
    if (rustPaidReplay.replayed !== true) {
      throw new Error(`Rust failed to replay settled paid op idempotently: ${JSON.stringify(rustPaidReplay)}`);
    }

    const rustCooldown = await rust1.call({
      cmd: "send_upstream",
      turnId: "turn-rust-cooled",
      provider: "openai",
      model: "gpt-5.4-cooled",
      threadKey: "thread-p15-affinity-1",
      scope: "shared",
      fallbackAccount: "pool-2",
    });
    const cooldownRespectedByRust = rustCooldown.ok === false && rustCooldown.cooled === true;

    const rustAffinity = await rust1.callOk({
      cmd: "send_upstream",
      turnId: "turn-rust-live-1",
      provider: "openai",
      model: "gpt-5.4",
      threadKey: "thread-p15-affinity-1",
      scope: "shared",
      fallbackAccount: "pool-2",
    });
    const affinityPreservedByRust = rustAffinity.accountId === "pool-1";

    if (crashStep === "step5-after-candidate-refresh") {
      await rust1.callExpectCrash({ cmd: "refresh_account", kind: "codex-shared", crashAt: "after-rotated-wal" });
      if (listWalRecords(home).length !== 1) throw new Error("expected 1 rotated WAL after step 5 crash");
    } else {
      await rust1.drainAndStop();
    }
    reapOwnedChildren(home, spawnedPids);

    const ts2 = spawnTracked("ts");
    const ts2Lease = await ts2.callOk({ cmd: "acquire_lease" });
    epochHistory.push(Number(ts2Lease.writerEpoch));
    const ts2Recover = await ts2.callOk({ cmd: "recover_wal" });
    if (crashStep === "step5-after-candidate-refresh" && ts2Recover.recovered !== 1) {
      throw new Error(`expected ts2 recovered === 1 on step5, got ${JSON.stringify(ts2Recover)}`);
    }

    const sharedAfterRecover = readSharedCodexTokens(home);
    sharedCodexTokenMatchedAfterRollback = sharedAfterRecover.chatgptRefresh === sharedAfterRecover.poolRefresh
      && sharedAfterRecover.poolGen > 1;

    await ts2.callOk({ cmd: "refresh_account", kind: "preserve-if-absent" });
    await ts2.callOk({ cmd: "refresh_account", kind: "mandatory-rotate" });
    await ts2.callOk({ cmd: "refresh_account", kind: "dual-call" });
    await ts2.callOk({ cmd: "refresh_account", kind: "codex-shared" });

    if (crashStep === "step3-during-wal-recovery") {
      const ts2KimiRetry = await ts2.call({ cmd: "refresh_account", kind: "shared-kimi" });
      retiredGrantBlockedReplay = retiredGrantBlockedReplay
        && ts2KimiRetry.ok === false
        && ts2KimiRetry.error === "grant_retired";
    }

    const tsCooldown = await ts2.call({
      cmd: "send_upstream",
      turnId: "turn-ts-cooled",
      provider: "openai",
      model: "gpt-5.4-cooled",
      threadKey: "thread-p15-affinity-1",
      scope: "shared",
      fallbackAccount: "pool-2",
    });
    const cooldownRespectedByTsAfterRollback = tsCooldown.ok === false && tsCooldown.cooled === true;

    const tsAffinity = await ts2.callOk({
      cmd: "send_upstream",
      turnId: "turn-ts-live-2",
      provider: "openai",
      model: "gpt-5.4",
      threadKey: "thread-p15-affinity-1",
      scope: "shared",
      fallbackAccount: "pool-2",
    });
    const affinityPreservedByTsAfterRollback = tsAffinity.accountId === "pool-1";

    const persistedAffinity = readThreadAffinity(home, "thread-p15-affinity-1", "shared");
    const persistedCooldowns = readCooldowns(home);
    if (listWalRecords(home).length !== 0) {
      throw new Error("residual WAL records remain after round-trip");
    }

    await ts2.drainAndStop();
    reapOwnedChildren(home, spawnedPids);

    const residualPids = spawnedPids.filter(pid => isProcessAlive(pid));
    const unknownFieldsAfter = extractUnknownFields(home);
    const spendLedgerTotal = readSpendLedger(home).reduce((sum, row) => sum + row.costUnits, 0);
    const idpMetrics = idp.metrics();

    const base = {
      refused: false,
      refusedReason: null,
      unresolvedOps: [],
      epochHistory,
      staleWriterBlocked,
      orphanReaped,
      retiredGrantBlockedReplay,
      sharedCodexTokenMatchedAfterRollback,
      cooldownRespectedByRust: cooldownRespectedByRust && Boolean(persistedCooldowns["openai:gpt-5.4-cooled"]),
      cooldownRespectedByTsAfterRollback,
      affinityPreservedByRust: affinityPreservedByRust && persistedAffinity === "pool-1",
      affinityPreservedByTsAfterRollback,
      spawnedPids,
      residualPids,
      reloginAccounts: collectReloginAccounts(home),
      unknownFieldsBefore,
      unknownFieldsAfter,
      spendLedgerTotal,
      idpMetrics,
    };

    const evaluated = evaluateSection13Criteria(base);
    const leaks = scanForSecretLeaks([
      cliLedgerPath,
      join(home, "spend-ledger.jsonl"),
      join(home, "owned-processes.json"),
    ]);
    if (leaks.length > 0) {
      evaluated.passed = false;
      evaluated.failures.push(...leaks);
    }
    return { ...base, ...evaluated };
  } finally {
    for (const worker of activeWorkers) {
      await worker.killHard();
    }
    reapOwnedChildren(home, spawnedPids);
    if (idp) await idp.stop();
    rmSync(scratch, { recursive: true, force: true });
  }
}
