import { existsSync, realpathSync } from "node:fs";
import { homedir } from "node:os";
import { getConfigDir } from "../config/paths";
import { packageVersion } from "../lib/package-version";
import { redactSecrets, redactUserPath } from "../lib/redact";
import { localEngineSelection } from "../runtime/engine-selection";
import { STATE_STORE_FORMATS } from "../state/formats";
import { NORMAL_EXIT_CODE, RESTART_EXIT_CODE, STATE_REFUSED_EXIT_CODE } from "../update/stop-contract.mjs";
import { rollbackEngineSwitch, runEngineSwitch, type EngineSwitchControllerOps } from "./controller.mjs";
import {
  inspectEngineSwitchLock,
  readActiveUpdateJournalStatus,
  readEngineSwitchJournal,
  TERMINAL_ENGINE_SWITCH_STATES,
  type EngineEndpoint,
  type EngineId,
  type EngineSwitchRecord,
} from "./journal.mjs";
import { handoffEngineOwnership, readCredentialEngineOwner } from "./ownership";
import {
  evaluateEngineChannelGate,
  readConfigBeforeSnapshot,
  verifySignedBundleManifest,
  type PreflightBlocker,
  type SignedBundleInput,
} from "./preflight.mjs";
import { recoverEngineSwitch, type EngineRecoveryOps } from "./recover.mjs";

const TERMINAL_STATES = new Set<string>(TERMINAL_ENGINE_SWITCH_STATES);
const DEFAULT_TS_READS: Record<string, [number, number]> = Object.fromEntries(
  STATE_STORE_FORMATS.map(store => [store.id, [store.oldestReadable, store.format] as [number, number]]),
);

export interface EngineSwitchCliDeps {
  configDir?: string;
  version?: string;
  bundle?: SignedBundleInput;
  binaryPath?: string;
  targetReads?: Record<string, [number, number]>;
  targetPlatform?: string;
  targetArch?: string;
  extraBlockers?: PreflightBlocker[];
  ops?: EngineSwitchControllerOps & EngineRecoveryOps;
  now?: () => number;
  lockOptions?: Record<string, unknown>;
  fs?: Record<string, unknown>;
}

interface EngineSwitchCliIo {
  deps?: EngineSwitchCliDeps;
  stdout?: (line: string) => void;
  stderr?: (line: string) => void;
}

interface EngineSwitchStatusView {
  schema: "ocx.engine.status/1";
  defaultEngine: "ts";
  activeEngine: EngineId;
  configuredEngine: EngineId | null;
  engineChannel: "public" | "internal";
  version: string;
  credentialOwner: {
    ownerEngine: EngineId;
    writerEpoch: number;
    attempt: string;
    updatedAt: number;
  } | null;
  journal: {
    status: string;
    phase: string | null;
    attempt: string | null;
    revision: number | null;
    launch: string | null;
    candidateStarts: number | null;
    rollbacksUsed: number | null;
    heldBuilds: string[];
    reasonCode: string | null;
    failureCode: string | null;
    rollbackReason: string | null;
  };
  lock: {
    status: string;
    kind: string | null;
  };
  updateActive: boolean;
  blockers: Array<{ kind: string; id: string; message: string }>;
}

function summarizeRecord(record: EngineSwitchRecord | null) {
  if (!record) return null;
  return {
    attempt: record.attempt,
    revision: record.revision,
    phase: record.phase,
    from: { engine: record.from.engine, version: record.from.version },
    to: { engine: record.to.engine, version: record.to.version },
    launch: record.launch,
    candidateStarts: record.candidateStarts,
    rollbacksUsed: record.rollbacksUsed,
    heldBuilds: record.heldBuilds,
    ownerEpochAfter: record.ownerEpochAfter ?? null,
    reasonCode: record.reasonCode ?? null,
    failureCode: record.failureCode ?? null,
    rollbackReason: record.rollbackReason ?? null,
  };
}

function redactRoots(home: string): string[] {
  const roots = [home];
  try {
    const real = realpathSync(home);
    if (real !== home) roots.push(real);
  } catch { /* home may not exist yet */ }
  const userHome = homedir();
  if (userHome && !roots.includes(userHome)) roots.push(userHome);
  return roots.sort((a, b) => b.length - a.length);
}

function sanitizeText(text: string, roots: readonly string[]): string {
  let out = text;
  for (const root of roots) out = out.replaceAll(root, "[HOME]");
  return redactUserPath(out);
}

function sanitizeStrings(value: unknown, roots: readonly string[]): unknown {
  if (typeof value === "string") return sanitizeText(value, roots);
  if (Array.isArray(value)) return value.map(item => sanitizeStrings(item, roots));
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, sanitizeStrings(v, roots)]));
  }
  return value;
}

function sanitizeOutput<T>(payload: T, home: string): T {
  return sanitizeStrings(redactSecrets(payload), redactRoots(home)) as T;
}

function emitResult(payload: Record<string, unknown>, humanLines: string[], json: boolean, home: string, stdout: (line: string) => void): void {
  const roots = redactRoots(home);
  const safe = sanitizeStrings(redactSecrets(payload), roots);
  if (json) {
    stdout(JSON.stringify(safe, null, 2));
    return;
  }
  stdout(humanLines.map(line => sanitizeText(line, roots)).join("\n"));
}

function readConfiguredEngine(home: string): EngineId | null {
  try {
    return readConfigBeforeSnapshot(home).engine;
  } catch {
    return null;
  }
}

function resolveBundleChannel(deps: EngineSwitchCliDeps): "public" | "internal" {
  if (!deps.bundle) return "public";
  const verified = verifySignedBundleManifest({
    ...deps.bundle,
    expectedPlatform: deps.targetPlatform,
    expectedArch: deps.targetArch,
  });
  return verified.ok && verified.engineChannel === "internal" ? "internal" : "public";
}

function collectStatus(home: string, deps: EngineSwitchCliDeps): EngineSwitchStatusView {
  const homeExists = existsSync(home);
  const configuredEngine = homeExists ? readConfiguredEngine(home) : null;
  const engineChannel = resolveBundleChannel(deps);
  const owner = homeExists ? readCredentialEngineOwner(home) : null;
  const journalRead = homeExists ? readEngineSwitchJournal({ home, fs: deps.fs }) : { status: "absent" as const };
  const lock = homeExists ? inspectEngineSwitchLock({ home, now: deps.now }) : { status: "absent", record: null };
  const update = homeExists ? readActiveUpdateJournalStatus({ home, fs: deps.fs }) : { active: false };
  const selection = localEngineSelection(configuredEngine ?? "ts", home);
  const activeEngine: EngineId = engineChannel === "internal" && configuredEngine === "rust"
    && (owner?.ownerEngine === "rust" || (journalRead.status === "known" && journalRead.value.phase === "committed" && journalRead.value.to.engine === "rust"))
    ? "rust"
    : "ts";
  const value = journalRead.status === "known" ? journalRead.value : null;
  const lockKind = lock.record && typeof lock.record === "object" && "kind" in lock.record && typeof lock.record.kind === "string"
    ? lock.record.kind
    : null;
  const blockers = selection.blockers.filter(item => !(engineChannel === "internal" && item.id === "rust-engine"));
  return {
    schema: "ocx.engine.status/1",
    defaultEngine: "ts",
    activeEngine,
    configuredEngine,
    engineChannel,
    version: deps.version ?? packageVersion(),
    credentialOwner: owner,
    journal: {
      status: journalRead.status,
      phase: value?.phase ?? null,
      attempt: value?.attempt ?? null,
      revision: value?.revision ?? null,
      launch: value?.launch ?? null,
      candidateStarts: value?.candidateStarts ?? null,
      rollbacksUsed: value?.rollbacksUsed ?? null,
      heldBuilds: value?.heldBuilds ?? [],
      reasonCode: value?.reasonCode ?? null,
      failureCode: value?.failureCode ?? null,
      rollbackReason: value?.rollbackReason ?? null,
    },
    lock: { status: lock.status, kind: lockKind },
    updateActive: update.active,
    blockers,
  };
}

function buildDefaultOps(deps: EngineSwitchCliDeps): EngineSwitchControllerOps & EngineRecoveryOps {
  return {
    readCredentialOwner: home => readCredentialEngineOwner(home),
    handoffOwnership: async args => {
      const hook = "onAfterEpochBump" in args ? args.onAfterEpochBump : undefined;
      const result = await handoffEngineOwnership({
        home: args.home,
        targetEngine: args.targetEngine,
        attempt: args.attempt,
        direction: args.direction,
        now: deps.now,
        onAfterEpochBump: hook ? async epoch => { await hook(epoch); } : undefined,
      });
      return { ok: result.ok, code: result.code ?? undefined, writerEpoch: result.writerEpoch };
    },
    ...deps.ops,
  };
}

function blockedJournalRefusal(home: string, fsOps?: Record<string, unknown>) {
  if (!existsSync(home)) return null;
  const existing = readEngineSwitchJournal({ home, fs: fsOps });
  if (existing.status === "absent") return null;
  if (existing.status !== "known") {
    return {
      reason: `journal_${existing.status}`,
      message: `Engine journal is ${existing.status}; run 'ocx engine recover'.`,
      phase: null,
    };
  }
  if (!TERMINAL_STATES.has(existing.value.phase)) {
    return {
      reason: "active_switch_use_recover",
      message: `Active switch in phase ${existing.value.phase}; run 'ocx engine recover'.`,
      phase: existing.value.phase,
    };
  }
  if (existing.value.phase === "recovery-required") {
    return {
      reason: "recovery_required",
      message: "Previous engine switch requires explicit recovery before switching or rolling back.",
      phase: existing.value.phase,
    };
  }
  return null;
}

function parseSwitchFlags(args: string[]): {
  ok: true;
  targetEngine: EngineId;
  forceHeld: boolean;
  binaryPath?: string;
  version?: string;
  buildSha?: string;
  binarySha256?: string;
} | { ok: false; error: string } {
  let target: string | null = null;
  let forceHeld = false;
  let binaryPath: string | undefined;
  let version: string | undefined;
  let buildSha: string | undefined;
  let binarySha256: string | undefined;
  for (let i = 0; i < args.length; i += 1) {
    const token = args[i]!;
    if (token === "--force-held") { forceHeld = true; continue; }
    if (token === "--binary" || token === "--version" || token === "--build-sha" || token === "--binary-sha256") {
      const next = args[i + 1];
      if (!next || next.startsWith("--")) return { ok: false, error: `Missing value for ${token}` };
      if (token === "--binary") binaryPath = next;
      if (token === "--version") version = next;
      if (token === "--build-sha") buildSha = next;
      if (token === "--binary-sha256") binarySha256 = next;
      i += 1;
      continue;
    }
    if (token.startsWith("-")) return { ok: false, error: `Unknown flag: ${token}` };
    if (target !== null) return { ok: false, error: "Expected a single target engine (ts or rust)" };
    target = token;
  }
  if (target !== "ts" && target !== "rust") {
    return { ok: false, error: "Usage: ocx engine switch <ts|rust> [--json] [--force-held]" };
  }
  return { ok: true, targetEngine: target, forceHeld, binaryPath, version, buildSha, binarySha256 };
}

async function handleStatus(home: string, json: boolean, deps: EngineSwitchCliDeps, stdout: (line: string) => void): Promise<number> {
  const status = collectStatus(home, deps);
  emitResult(
    status as unknown as Record<string, unknown>,
    [
      `Engine Status (${status.schema})`,
      `  Active: ${status.activeEngine} (configured=${status.configuredEngine ?? "default:ts"}, default=${status.defaultEngine}, channel=${status.engineChannel})`,
      `  Journal: status=${status.journal.status} phase=${status.journal.phase ?? "none"} launch=${status.journal.launch ?? "none"}`,
      `  Owner: engine=${status.credentialOwner?.ownerEngine ?? "none"} epoch=${status.credentialOwner?.writerEpoch ?? "none"}`,
      `  Lock: status=${status.lock.status} updateActive=${status.updateActive}`,
    ],
    json,
    home,
    stdout,
  );
  return NORMAL_EXIT_CODE;
}

async function handleSwitch(
  rest: string[],
  home: string,
  json: boolean,
  deps: EngineSwitchCliDeps,
  stdout: (line: string) => void,
  stderr: (line: string) => void,
): Promise<number> {
  const parsed = parseSwitchFlags(rest);
  if (!parsed.ok) {
    stderr(sanitizeText(parsed.error, redactRoots(home)));
    return 64;
  }
  const gate = evaluateEngineChannelGate({
    targetEngine: parsed.targetEngine,
    bundle: deps.bundle,
    expectedPlatform: deps.targetPlatform,
    expectedArch: deps.targetArch,
  });
  if (!gate.allowed) {
    const payload = {
      ok: false,
      outcome: "refused",
      engineChannel: gate.engineChannel,
      targetEngine: parsed.targetEngine,
      reason: gate.reason ?? "public_build_rejects_rust",
      blockers: [{ id: gate.reason ?? "public_build_rejects_rust", kind: "channel", message: "Public builds only support engine 'ts'." }],
    };
    emitResult(payload, [`Engine switch refused: ${payload.reason}`], json, home, stdout);
    return STATE_REFUSED_EXIT_CODE;
  }
  const journalBlock = blockedJournalRefusal(home, deps.fs);
  if (journalBlock) {
    const payload = { ok: false, outcome: "refused", reason: journalBlock.reason, phase: journalBlock.phase };
    emitResult(payload, [`Engine switch refused: ${journalBlock.message}`], json, home, stdout);
    return STATE_REFUSED_EXIT_CODE;
  }
  const currentEngine: EngineId = readConfiguredEngine(home) === "rust" ? "rust" : "ts";
  const version = parsed.version ?? deps.version ?? packageVersion();
  if (currentEngine === parsed.targetEngine) {
    const payload = { ok: true, outcome: "noop", engine: currentEngine, reason: "already_on_target_engine" };
    emitResult(payload, [`Engine is already set to ${currentEngine}.`], json, home, stdout);
    return NORMAL_EXIT_CODE;
  }
  const from: EngineEndpoint = { engine: currentEngine, version };
  const to: EngineEndpoint = {
    engine: parsed.targetEngine,
    version,
    ...(parsed.buildSha ? { buildSha: parsed.buildSha } : {}),
    ...(parsed.binarySha256 ? { binarySha256: parsed.binarySha256 } : {}),
  };
  const selection = localEngineSelection(parsed.targetEngine, home);
  const registryBlockers: PreflightBlocker[] = [
    ...selection.blockers.filter(item => !(gate.engineChannel === "internal" && item.id === "rust-engine")),
    ...(deps.extraBlockers ?? []),
  ];
  const result = await runEngineSwitch({
    home,
    from,
    to,
    bundle: deps.bundle,
    binaryPath: parsed.binaryPath ?? deps.binaryPath,
    targetReads: deps.targetReads ?? (parsed.targetEngine === "ts" ? DEFAULT_TS_READS : undefined),
    targetPlatform: deps.targetPlatform,
    targetArch: deps.targetArch,
    forceHeld: parsed.forceHeld,
    extraBlockers: registryBlockers,
    ops: buildDefaultOps(deps),
    now: deps.now,
    lockOptions: deps.lockOptions,
    fs: deps.fs,
  });
  const payload = {
    ok: result.ok,
    outcome: result.outcome,
    engineChannel: gate.engineChannel,
    reason: result.reason,
    blockers: result.blockers ?? [],
    record: summarizeRecord(result.record),
  };
  emitResult(payload, [`Engine switch ${result.outcome}${result.reason ? ` (${result.reason})` : ""}`], json, home, stdout);
  if (result.ok) return NORMAL_EXIT_CODE;
  return result.outcome === "refused" || result.outcome === "recovery-required" ? STATE_REFUSED_EXIT_CODE : RESTART_EXIT_CODE;
}

async function handleRollback(home: string, json: boolean, deps: EngineSwitchCliDeps, stdout: (line: string) => void): Promise<number> {
  const journalBlock = blockedJournalRefusal(home, deps.fs);
  if (journalBlock) {
    const payload = { ok: false, outcome: "refused", reason: journalBlock.reason, phase: journalBlock.phase };
    emitResult(payload, [`Engine rollback refused: ${journalBlock.message}`], json, home, stdout);
    return STATE_REFUSED_EXIT_CODE;
  }
  const existing = existsSync(home) ? readEngineSwitchJournal({ home, fs: deps.fs }) : { status: "absent" as const };
  const configured = existsSync(home) ? readConfiguredEngine(home) : null;
  const committedRust = existing.status === "known" && existing.value.phase === "committed" && existing.value.to.engine === "rust";
  if (!committedRust && configured !== "rust") {
    const payload = { ok: true, outcome: "noop", engine: "ts", reason: "already_on_default_engine" };
    emitResult(payload, ["Engine is already on default runtime 'ts'."], json, home, stdout);
    return NORMAL_EXIT_CODE;
  }
  const version = deps.version ?? packageVersion();
  const result = await rollbackEngineSwitch({
    home,
    currentVersion: version,
    bundle: deps.bundle,
    binaryPath: deps.binaryPath,
    targetReads: deps.targetReads ?? DEFAULT_TS_READS,
    ops: buildDefaultOps(deps),
    now: deps.now,
    lockOptions: deps.lockOptions,
    fs: deps.fs,
  });
  const payload = {
    ok: result.ok,
    outcome: result.outcome,
    reason: result.reason,
    blockers: result.blockers ?? [],
    record: summarizeRecord(result.record),
  };
  emitResult(payload, [`Engine rollback ${result.outcome}${result.reason ? ` (${result.reason})` : ""}`], json, home, stdout);
  if (result.ok) return NORMAL_EXIT_CODE;
  return result.outcome === "refused" || result.outcome === "recovery-required" ? STATE_REFUSED_EXIT_CODE : RESTART_EXIT_CODE;
}

async function handleRecover(home: string, json: boolean, deps: EngineSwitchCliDeps, stdout: (line: string) => void): Promise<number> {
  const result = await recoverEngineSwitch({
    home,
    ops: buildDefaultOps(deps),
    now: deps.now,
    lockOptions: deps.lockOptions,
    fs: deps.fs,
  });
  const payload = {
    ok: result.ok,
    action: result.action,
    idempotent: result.idempotent,
    reason: result.reason,
    record: summarizeRecord(result.record),
  };
  emitResult(payload, [`Engine recover ${result.action} (${result.reason})`], json, home, stdout);
  if (result.ok) return NORMAL_EXIT_CODE;
  return STATE_REFUSED_EXIT_CODE;
}

export async function runEngineSwitchCli(rawArgs: string[], io: EngineSwitchCliIo = {}): Promise<number> {
  const deps = io.deps ?? {};
  const stdout = io.stdout ?? (line => console.log(line));
  const stderr = io.stderr ?? (line => console.error(line));
  const args = rawArgs.filter(arg => arg !== "--json");
  const json = rawArgs.includes("--json");
  const subcommand = args[0];
  const home = deps.configDir ?? getConfigDir();
  try {
    if (subcommand === "status" && args.length === 1) return await handleStatus(home, json, deps, stdout);
    if (subcommand === "switch") return await handleSwitch(args.slice(1), home, json, deps, stdout, stderr);
    if (subcommand === "rollback" && args.length === 1) return await handleRollback(home, json, deps, stdout);
    if (subcommand === "recover" && args.length === 1) return await handleRecover(home, json, deps, stdout);
    stderr("Usage: ocx engine <report|status|switch <ts|rust>|rollback|recover> [--json]");
    return 64;
  } catch (error) {
    const detail = sanitizeText(error instanceof Error ? error.message : String(error), redactRoots(home));
    if (json) {
      stdout(JSON.stringify(sanitizeOutput({ ok: false, outcome: "error", reason: detail }, home), null, 2));
    } else {
      stderr(`Engine command failed: ${detail}`);
    }
    return RESTART_EXIT_CODE;
  }
}

export function isEngineSwitchSubcommand(subcommand: string | undefined): boolean {
  return subcommand === "status" || subcommand === "switch" || subcommand === "rollback" || subcommand === "recover";
}
