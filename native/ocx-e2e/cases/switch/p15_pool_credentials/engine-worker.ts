import { randomUUID } from "node:crypto";
import { join } from "node:path";
import {
  appendSpendLedger,
  assertWriterEpochCurrent,
  atomicWriteJson,
  bumpWriterEpochFence,
  credentialGrantHash,
  deleteWalRecord,
  isGrantRetired,
  listWalRecords,
  minimalChildEnv,
  readCooldowns,
  readJsonOrDefault,
  readThreadAffinity,
  recordOwnedProcess,
  releaseHomeLease,
  retireGrant,
  saveThreadAffinity,
  writeWalRecord,
  type AuthProviderSet,
  type AuthStoreDoc,
  type CodexAccountsDoc,
  type CodexPoolAccountRecord,
  type CredentialWalRecord,
  type EngineId,
  type WalTarget,
} from "./stores";

const home = process.env.OPENCODEX_HOME ?? "";
const engine = (process.env.P15_ENGINE ?? "ts") as EngineId;
const idpUrl = process.env.P15_IDP_URL ?? "";
const fakeCliPath = process.env.P15_FAKE_CLI_PATH ?? "";
const cliLedgerPath = process.env.P15_CLI_LEDGER_PATH ?? "";

if (!home || !idpUrl) {
  process.stderr.write("missing OPENCODEX_HOME or P15_IDP_URL\n");
  process.exit(2);
}

let writerEpoch = 0;
const activeChildren = new Map<string, { proc: Bun.Subprocess<"pipe", "pipe", "pipe">; lines: AsyncIterator<string> }>();

async function* lineStream(stream: ReadableStream<Uint8Array>): AsyncGenerator<string> {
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

function sendReply(reply: Record<string, unknown>): void {
  process.stdout.write(JSON.stringify(reply) + "\n");
}

function readAuth(): AuthStoreDoc {
  return readJsonOrDefault<AuthStoreDoc>(join(home, "auth.json"), {});
}

function writeAuth(doc: AuthStoreDoc): void {
  assertWriterEpochCurrent(home, writerEpoch);
  atomicWriteJson(join(home, "auth.json"), doc);
}

function readCodex(): CodexAccountsDoc {
  return readJsonOrDefault<CodexAccountsDoc>(join(home, "codex-accounts.json"), {});
}

function writeCodex(doc: CodexAccountsDoc): void {
  assertWriterEpochCurrent(home, writerEpoch);
  atomicWriteJson(join(home, "codex-accounts.json"), doc);
}

function commitTargets(record: CredentialWalRecord): void {
  if (!record.next) return;
  const authTargets = record.targets.filter(t => t.store === "auth");
  if (authTargets.length > 0) {
    const auth = readAuth();
    for (const target of authTargets) {
      const set = auth[target.provider] as AuthProviderSet | undefined;
      if (!set || !Array.isArray(set.accounts)) continue;
      set.accounts = set.accounts.map(acct =>
        acct.id === target.account
          ? {
              ...acct,
              needsReauth: false,
              credential: {
                ...acct.credential,
                refresh: record.next!.refresh,
                access: record.next!.access,
                expires: record.next!.expires,
              },
            }
          : acct,
      );
      auth[target.provider] = set;
    }
    writeAuth(auth);
  }

  const codexTargets = record.targets.filter(t => t.store === "codex");
  if (codexTargets.length > 0) {
    const codex = readCodex();
    for (const target of codexTargets) {
      const row = codex[target.account] as CodexPoolAccountRecord | undefined;
      if (!row || !row.credential) continue;
      codex[target.account] = {
        ...row,
        generation: row.generation + 1,
        credential: {
          ...row.credential,
          refreshToken: record.next.refresh,
          accessToken: record.next.access,
          expiresAt: record.next.expires,
        },
      };
    }
    writeCodex(codex);
  }
}

async function finalizePartialCopilot(record: CredentialWalRecord): Promise<CredentialWalRecord> {
  if (!record.next?.partial || !record.next.githubIntermediateToken) return record;
  const resp = await fetch(`${idpUrl}/copilot_internal/v2/token`, {
    method: "GET",
    headers: { authorization: `token ${record.next.githubIntermediateToken}` },
  });
  if (!resp.ok) throw new Error(`copilot exchange failed (${resp.status})`);
  const data = (await resp.json()) as { token: string; expires_at: number };
  const updated: CredentialWalRecord = {
    ...record,
    next: {
      refresh: record.next.refresh,
      access: data.token,
      expires: data.expires_at * 1000,
      partial: false,
    },
  };
  writeWalRecord(home, updated);
  return updated;
}

async function recoverAllWals(crashDuringRecovery = false): Promise<{ recovered: number; retiredDispatched: number }> {
  const records = listWalRecords(home);
  let recovered = 0;
  let retiredDispatched = 0;
  for (const raw of records) {
    assertWriterEpochCurrent(home, writerEpoch);
    if (crashDuringRecovery) {
      process.kill(process.pid, "SIGKILL");
    }
    if (raw.state === "rotated" && raw.next) {
      const completed = await finalizePartialCopilot(raw);
      commitTargets(completed);
      const nextGrant = credentialGrantHash(completed.issuer, completed.next!.refresh);
      if (nextGrant !== completed.baseGrant) {
        retireGrant(home, completed.baseGrant, nextGrant);
      }
      deleteWalRecord(home, completed.baseGrant);
      recovered += 1;
    } else {
      retireGrant(home, raw.baseGrant, null);
      deleteWalRecord(home, raw.baseGrant);
      retiredDispatched += 1;
    }
  }
  return { recovered, retiredDispatched };
}

function resolveRefreshSpec(kind: string): {
  issuer: string;
  endpoint: string;
  provider: string;
  targets: WalTarget[];
  refreshToken: string;
} {
  const auth = readAuth();
  if (kind === "preserve-if-absent") {
    const acct = (auth.anthropic as AuthProviderSet).accounts[0]!;
    return {
      issuer: "https://api.anthropic.com",
      endpoint: "/oauth/preserve/token",
      provider: "anthropic",
      targets: [{ store: "auth", provider: "anthropic", account: acct.id, baseGen: acct.credential.refresh }],
      refreshToken: acct.credential.refresh,
    };
  }
  if (kind === "mandatory-rotate") {
    const acct = (auth.nous as AuthProviderSet).accounts[0]!;
    return {
      issuer: "https://portal.nousresearch.com",
      endpoint: "/oauth/nous/token",
      provider: "nous",
      targets: [{ store: "auth", provider: "nous", account: acct.id, baseGen: acct.credential.refresh }],
      refreshToken: acct.credential.refresh,
    };
  }
  if (kind === "dual-call") {
    const acct = (auth["github-copilot"] as AuthProviderSet).accounts[0]!;
    return {
      issuer: "https://github.com",
      endpoint: "/oauth/github/access_token",
      provider: "github-copilot",
      targets: [{ store: "auth", provider: "github-copilot", account: acct.id, baseGen: acct.credential.refresh }],
      refreshToken: acct.credential.refresh,
    };
  }
  if (kind === "shared-kimi") {
    const acct = (auth.kimi as AuthProviderSet).accounts[0]!;
    return {
      issuer: "https://auth.kimi.com",
      endpoint: "/oauth/kimi/token",
      provider: "kimi",
      targets: [{ store: "auth", provider: "kimi", account: acct.id, baseGen: acct.credential.refresh }],
      refreshToken: acct.credential.refresh,
    };
  }
  const chatgptAcct = (auth.chatgpt as AuthProviderSet).accounts[0]!;
  const codex = readCodex();
  const poolRow = codex["pool-1"] as CodexPoolAccountRecord;
  return {
    issuer: "https://auth.openai.com",
    endpoint: "/oauth/openai/token",
    provider: "openai",
    targets: [
      { store: "auth", provider: "chatgpt", account: chatgptAcct.id, baseGen: chatgptAcct.credential.refresh },
      { store: "codex", provider: "openai", account: "pool-1", baseGen: poolRow.generation },
    ],
    refreshToken: chatgptAcct.credential.refresh,
  };
}

async function performRefresh(kind: string, crashAt?: string): Promise<Record<string, unknown>> {
  assertWriterEpochCurrent(home, writerEpoch);
  const spec = resolveRefreshSpec(kind);
  const baseGrant = credentialGrantHash(spec.issuer, spec.refreshToken);
  if (isGrantRetired(home, baseGrant)) {
    return { ok: false, error: "grant_retired" };
  }

  const wal: CredentialWalRecord = {
    v: 1,
    state: "dispatched",
    attempt: randomUUID(),
    engine,
    epoch: writerEpoch,
    issuer: spec.issuer,
    baseGrant,
    startedAt: Date.now(),
    targets: spec.targets,
    next: null,
  };
  writeWalRecord(home, wal);

  if (crashAt === "during-dispatched-wal") {
    process.kill(process.pid, "SIGKILL");
  }

  const headers: Record<string, string> = { "content-type": "application/json" };
  if (kind === "mandatory-rotate") headers["x-nous-refresh-token"] = spec.refreshToken;
  const resp = await fetch(`${idpUrl}${spec.endpoint}`, {
    method: "POST",
    headers,
    body: JSON.stringify({ grant_type: "refresh_token", refresh_token: spec.refreshToken }),
  });
  const payload = (await resp.json()) as {
    access_token?: string;
    refresh_token?: string;
    expires_in?: number;
    error?: string;
  };
  if (!resp.ok) {
    retireGrant(home, baseGrant, null);
    deleteWalRecord(home, baseGrant);
    return { ok: false, error: payload.error ?? `http_${resp.status}` };
  }

  if (kind === "mandatory-rotate" && (!payload.refresh_token || payload.refresh_token === spec.refreshToken)) {
    retireGrant(home, baseGrant, null);
    deleteWalRecord(home, baseGrant);
    return { ok: false, error: "refresh_token_reused" };
  }

  if (crashAt === "after-idp-before-rotated-wal") {
    process.kill(process.pid, "SIGKILL");
  }

  assertWriterEpochCurrent(home, writerEpoch);
  const nextRefresh = payload.refresh_token ?? spec.refreshToken;
  const isDualCall = kind === "dual-call";
  const rotatedWal: CredentialWalRecord = {
    ...wal,
    state: "rotated",
    next: {
      refresh: nextRefresh,
      access: isDualCall ? "" : (payload.access_token ?? ""),
      expires: Date.now() + (payload.expires_in ?? 3600) * 1000,
      partial: isDualCall,
      ...(isDualCall ? { githubIntermediateToken: payload.access_token ?? "" } : {}),
    },
  };
  writeWalRecord(home, rotatedWal);

  if (crashAt === "after-rotated-wal") {
    process.kill(process.pid, "SIGKILL");
  }

  const completed = await finalizePartialCopilot(rotatedWal);
  commitTargets(completed);
  const nextGrant = credentialGrantHash(spec.issuer, nextRefresh);
  if (nextGrant !== baseGrant) {
    retireGrant(home, baseGrant, nextGrant);
  }
  deleteWalRecord(home, baseGrant);
  return { ok: true, provider: spec.provider, refresh: nextRefresh, access: completed.next!.access };
}

async function startAcpTurn(callId: string, crashBeforeDrain = false): Promise<Record<string, unknown>> {
  const proc = Bun.spawn([process.execPath, fakeCliPath, cliLedgerPath], {
    env: minimalChildEnv({}),
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
  });
  recordOwnedProcess(home, {
    pid: proc.pid,
    role: "acp-child",
    engine,
    epoch: writerEpoch,
    startedAt: Date.now(),
  });
  const lines = lineStream(proc.stdout);
  activeChildren.set(callId, { proc, lines });

  const ready = await lines.next();
  if (ready.done) throw new Error("fake CLI exited before ready");

  const rpc = async (id: number, method: string, params: Record<string, unknown> = {}) => {
    proc.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    const next = await lines.next();
    if (next.done) throw new Error(`fake CLI closed during ${method}`);
    return JSON.parse(next.value) as Record<string, unknown>;
  };

  await rpc(1, "initialize");
  await rpc(2, "session/new");
  const update = await rpc(3, "session/prompt", { parkTool: true, callId });

  if (crashBeforeDrain) {
    process.kill(process.pid, "SIGKILL");
  }
  return { ok: true, childPid: proc.pid, update };
}

async function completeAcpTurn(callId: string): Promise<Record<string, unknown>> {
  const active = activeChildren.get(callId);
  if (!active) return { ok: false, error: "no_active_child" };
  active.proc.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 4, method: "session/complete_tool", params: { callId } }) + "\n");
  const doneLine = await active.lines.next();
  active.proc.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 5, method: "session/cancel" }) + "\n");
  await active.proc.exited;
  activeChildren.delete(callId);
  return { ok: true, result: doneLine.done ? null : JSON.parse(doneLine.value) };
}

async function sendUpstreamTurn(params: {
  turnId: string;
  provider: string;
  model: string;
  threadKey: string;
  scope: string;
  fallbackAccount: string;
}): Promise<Record<string, unknown>> {
  const cooldowns = readCooldowns(home);
  const cooldownKey = `${params.provider}:${params.model}`;
  const cd = cooldowns[cooldownKey];
  if (cd && cd.cooldownUntil > Date.now()) {
    return { ok: false, cooled: true, cooldownKey, cooldownUntil: cd.cooldownUntil };
  }
  const pinned = readThreadAffinity(home, params.threadKey, params.scope);
  const accountId = pinned ?? params.fallbackAccount;
  if (!pinned) {
    assertWriterEpochCurrent(home, writerEpoch);
    saveThreadAffinity(home, params.threadKey, params.scope, accountId);
  }
  const resp = await fetch(`${idpUrl}/upstream/responses`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      turnId: params.turnId,
      provider: params.provider,
      accountId,
      engine,
    }),
  });
  const data = (await resp.json()) as Record<string, unknown>;
  return { ok: resp.ok, accountId, affinityHit: pinned !== null, upstream: data };
}

async function redeemPaid(params: {
  operationId: string;
  provider: string;
  accountId: string;
  costUnits: number;
}): Promise<Record<string, unknown>> {
  assertWriterEpochCurrent(home, writerEpoch);
  const ledgerPath = join(home, "anthropic-reset-grant-ledger.json");
  const ledger = readJsonOrDefault<{ version: 1; operations: Record<string, Record<string, unknown>> }>(ledgerPath, {
    version: 1,
    operations: {},
  });
  const existing = ledger.operations[params.operationId];
  if (existing && existing.status === "settled") {
    return { ok: true, replayed: true, code: existing.code ?? "reset" };
  }
  const now = Date.now();
  ledger.operations[params.operationId] = {
    accountId: params.accountId,
    grantId: params.operationId,
    orgDigest: "synthetic-digest",
    status: "open",
    attempts: 1,
    leaseUntil: now + 90_000,
    createdAt: now,
    updatedAt: now,
  };
  atomicWriteJson(ledgerPath, ledger);

  const resp = await fetch(`${idpUrl}/paid/redeem`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(params),
  });
  const body = (await resp.json()) as { code?: string };
  ledger.operations[params.operationId] = {
    ...ledger.operations[params.operationId],
    status: "settled",
    code: body.code ?? "reset",
    updatedAt: Date.now(),
  };
  atomicWriteJson(ledgerPath, ledger);
  appendSpendLedger(home, {
    operationId: params.operationId,
    provider: params.provider,
    accountId: params.accountId,
    costUnits: params.costUnits,
    engine,
    epoch: writerEpoch,
    at: Date.now(),
  });
  return { ok: true, replayed: false, code: body.code ?? "reset" };
}

async function drainAndStop(): Promise<void> {
  for (const [callId, active] of activeChildren.entries()) {
    try {
      active.proc.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 99, method: "session/cancel" }) + "\n");
      active.proc.kill("SIGTERM");
      await active.proc.exited;
    } catch {
      active.proc.kill("SIGKILL");
    }
    activeChildren.delete(callId);
  }
  releaseHomeLease(home, engine, writerEpoch);
}

for await (const rawLine of lineStream(Bun.stdin.stream())) {
  const cmd = JSON.parse(rawLine) as { cmd: string; [key: string]: unknown };
  try {
    if (cmd.cmd === "acquire_lease") {
      writerEpoch = bumpWriterEpochFence(home, engine, process.pid);
      recordOwnedProcess(home, { pid: process.pid, role: "engine", engine, epoch: writerEpoch, startedAt: Date.now() });
      sendReply({ ok: true, writerEpoch, pid: process.pid, engine });
    } else if (cmd.cmd === "recover_wal") {
      const res = await recoverAllWals(cmd.crashDuringRecovery === true);
      sendReply({ ok: true, ...res });
    } else if (cmd.cmd === "refresh_account") {
      const res = await performRefresh(String(cmd.kind), cmd.crashAt ? String(cmd.crashAt) : undefined);
      sendReply(res);
    } else if (cmd.cmd === "start_acp_turn") {
      const res = await startAcpTurn(String(cmd.callId), cmd.crashBeforeDrain === true);
      sendReply(res);
    } else if (cmd.cmd === "complete_acp_turn") {
      const res = await completeAcpTurn(String(cmd.callId));
      sendReply(res);
    } else if (cmd.cmd === "send_upstream") {
      const res = await sendUpstreamTurn({
        turnId: String(cmd.turnId),
        provider: String(cmd.provider),
        model: String(cmd.model),
        threadKey: String(cmd.threadKey),
        scope: String(cmd.scope),
        fallbackAccount: String(cmd.fallbackAccount),
      });
      sendReply(res);
    } else if (cmd.cmd === "redeem_paid") {
      const res = await redeemPaid({
        operationId: String(cmd.operationId),
        provider: String(cmd.provider),
        accountId: String(cmd.accountId),
        costUnits: Number(cmd.costUnits),
      });
      sendReply(res);
    } else if (cmd.cmd === "stale_write_probe") {
      assertWriterEpochCurrent(home, writerEpoch);
      sendReply({ ok: true, writerEpoch });
    } else if (cmd.cmd === "drain_and_stop") {
      await drainAndStop();
      sendReply({ ok: true, stopped: true });
      process.exit(0);
    } else {
      sendReply({ ok: false, error: `unknown_cmd:${cmd.cmd}` });
    }
  } catch (error) {
    sendReply({ ok: false, error: error instanceof Error ? error.message : String(error) });
  }
}
