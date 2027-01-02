import { createHash, randomUUID } from "node:crypto";
import {
  closeSync,
  existsSync,
  fsyncSync,
  mkdirSync,
  openSync,
  readFileSync,
  renameSync,
  rmSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";
import { activationHome } from "../update/activation-journal.mjs";
import {
  acquireEngineSwitchLock,
  assertRegularNonLink,
  endpointHoldKeys,
  readEngineSwitchJournal,
  releaseEngineSwitchReserve,
  TERMINAL_ENGINE_SWITCH_STATES,
  transitionEngineSwitchJournal,
} from "./journal.mjs";
import { engineSwitchSnapshotDir } from "./preflight.mjs";

const TERMINAL_STATES = new Set(TERMINAL_ENGINE_SWITCH_STATES);
const PRE_HANDOFF_STATES = new Set(["planned", "checked", "draining", "stopping", "stopped"]);
const CANDIDATE_ACTIVE_STATES = new Set(["starting", "probation"]);

function sha256Buffer(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

function durableDirectory(path) {
  if (process.platform === "win32") return;
  const fd = openSync(path, "r");
  try { fsyncSync(fd); } finally { closeSync(fd); }
}

function writeAtomic(path, bytes) {
  mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
  const temp = `${path}.${randomUUID()}.tmp`;
  const fd = openSync(temp, "wx", 0o600);
  try {
    writeFileSync(fd, bytes);
    fsyncSync(fd);
  } finally {
    closeSync(fd);
  }
  try {
    renameSync(temp, path);
    durableDirectory(dirname(path));
  } catch (error) {
    try { unlinkSync(temp); } catch { /* orphaned temp */ }
    throw error;
  }
}

export function applyConfigEnginePreservingUserEdits({ home, targetEngine, configBefore }) {
  const configPath = join(activationHome(home), "config.json");
  if (!existsSync(configPath)) {
    if (targetEngine === null) {
      return { changed: false, userEdited: false, sha256Before: null, sha256After: null };
    }
    const bytes = Buffer.from(`${JSON.stringify({ engine: targetEngine }, null, 2)}\n`, "utf8");
    writeAtomic(configPath, bytes);
    return { changed: true, userEdited: configBefore?.present === true, sha256Before: null, sha256After: sha256Buffer(bytes) };
  }
  assertRegularNonLink(configPath, "config.json");
  const beforeBytes = readFileSync(configPath);
  const sha256Before = sha256Buffer(beforeBytes);
  const userEdited = Boolean(configBefore?.present && configBefore.sha256 && sha256Before !== configBefore.sha256);
  const parsed = JSON.parse(beforeBytes.toString("utf8"));
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw Object.assign(new Error("config.json is not a JSON object"), { code: "ECONFIGFORMAT" });
  }
  const currentEngine = parsed.engine === "ts" || parsed.engine === "rust" ? parsed.engine : null;
  if (currentEngine === targetEngine) {
    return { changed: false, userEdited, sha256Before, sha256After: sha256Before };
  }
  const updated = { ...parsed };
  if (targetEngine === null) delete updated.engine;
  else updated.engine = targetEngine;
  const afterBytes = Buffer.from(`${JSON.stringify(updated, null, 2)}\n`, "utf8");
  writeAtomic(configPath, afterBytes);
  return { changed: true, userEdited, sha256Before, sha256After: sha256Buffer(afterBytes) };
}

function cleanupIncompleteSnapshot(home, attempt) {
  try {
    const dir = engineSwitchSnapshotDir(home, attempt);
    if (existsSync(dir)) rmSync(dir, { recursive: true, force: true });
  } catch {
    /* ignore cleanup failure */
  }
}

async function ensureSingleWriterStopped(engine, ops) {
  if (!ops.stopEngine) return true;
  const res = await ops.stopEngine(engine);
  return res === undefined ? true : Boolean(res?.ok ?? res);
}

async function ensureEngineStarted(engine, ops) {
  if (!ops.startEngine) return { ok: true };
  const res = await ops.startEngine(engine);
  if (res === undefined) return { ok: true };
  return typeof res === "boolean" ? { ok: res } : { ok: Boolean(res.ok), code: res.code };
}

async function probeEngineHealthy(engine, ops) {
  if (!ops.probeHealth) return false;
  const res = await ops.probeHealth(engine);
  return typeof res === "boolean" ? res : Boolean(res?.ok);
}

async function rollbackToFrom({ home, record, lock, ops, reason, holdCandidate, now, fsOps }) {
  let current = record;
  const heldPatch = holdCandidate ? endpointHoldKeys(current.to) : [];

  if (current.phase !== "rolling-back") {
    current = transitionEngineSwitchJournal({
      home,
      expectedAttempt: current.attempt,
      expectedRevision: current.revision,
      nextPhase: "rolling-back",
      patch: {
        launch: "from",
        rollbacksUsed: 1,
        rollbackReason: reason,
        heldBuilds: heldPatch,
      },
      lock,
      now,
      fs: fsOps,
    });
  }

  await ops.faultHook?.("rollback_before_stop_candidate", current);
  const stoppedTo = await ensureSingleWriterStopped(current.to, ops);
  if (!stoppedTo) {
    return escalateRecoveryRequired({ home, record: current, lock, reason: "candidate_stop_failed", now, fsOps });
  }

  let ownerEpochAfter = current.ownerEpochAfter;
  let fromAlreadyLiveAndOwned = false;
  const fromHealthyBeforeHandoff = await probeEngineHealthy(current.from, ops);
  if (fromHealthyBeforeHandoff) {
    const ownerRow = ops.readCredentialOwner ? await ops.readCredentialOwner(home) : null;
    if (!ops.readCredentialOwner || !ownerRow || ownerRow.ownerEngine === current.from.engine) {
      fromAlreadyLiveAndOwned = true;
      if (Number.isSafeInteger(ownerRow?.writerEpoch)) ownerEpochAfter = ownerRow.writerEpoch;
    } else {
      const stoppedFrom = await ensureSingleWriterStopped(current.from, ops);
      if (!stoppedFrom) {
        return escalateRecoveryRequired({ home, record: current, lock, reason: "from_stop_for_handoff_failed", now, fsOps });
      }
    }
  }

  if (!fromAlreadyLiveAndOwned && ops.handoffOwnership) {
    const handoff = await ops.handoffOwnership({
      home,
      targetEngine: current.from.engine,
      attempt: current.attempt,
      direction: "rollback",
    });
    if (!handoff?.ok) {
      return escalateRecoveryRequired({ home, record: current, lock, reason: handoff?.code ?? "rollback_handoff_failed", now, fsOps });
    }
    if (Number.isSafeInteger(handoff.writerEpoch)) ownerEpochAfter = handoff.writerEpoch;
  }

  const restoreTarget = current.configBefore.present ? current.configBefore.engine : null;
  applyConfigEnginePreservingUserEdits({
    home,
    targetEngine: restoreTarget,
    configBefore: current.configBefore,
  });

  await ops.faultHook?.("rollback_before_start_from", current);
  if (!fromAlreadyLiveAndOwned) {
    const started = await ensureEngineStarted(current.from, ops);
    if (!started.ok) {
      return escalateRecoveryRequired({ home, record: current, lock, reason: started.code ?? "from_start_failed", now, fsOps });
    }
    if (ops.probeHealth) {
      const verified = await probeEngineHealthy(current.from, ops);
      if (!verified) {
        return escalateRecoveryRequired({ home, record: current, lock, reason: "from_health_failed", now, fsOps });
      }
    }
  }

  await ops.faultHook?.("rollback_before_persist_done", current);
  const finalRecord = transitionEngineSwitchJournal({
    home,
    expectedAttempt: current.attempt,
    expectedRevision: current.revision,
    nextPhase: "rolled-back",
    patch: {
      launch: "from",
      ...(ownerEpochAfter !== undefined ? { ownerEpochAfter } : {}),
      recoveredAt: now(),
    },
    lock,
    now,
    fs: fsOps,
  });
  releaseEngineSwitchReserve(home, fsOps);
  return { ok: true, action: "rolled-back", idempotent: false, record: finalRecord, reason };
}

function escalateRecoveryRequired({ home, record, lock, reason, now, fsOps }) {
  const finalRecord = transitionEngineSwitchJournal({
    home,
    expectedAttempt: record.attempt,
    expectedRevision: record.revision,
    nextPhase: "recovery-required",
    patch: {
      launch: "none",
      failureCode: reason,
      recoveredAt: now(),
    },
    lock,
    now,
    fs: fsOps,
  });
  return { ok: false, action: "recovery-required", idempotent: false, record: finalRecord, reason };
}

async function cancelBeforeHandoff({ home, record, lock, ops, now, fsOps }) {
  if (record.phase === "planned") {
    cleanupIncompleteSnapshot(home, record.attempt);
  }
  const stoppedTo = await ensureSingleWriterStopped(record.to, ops);
  if (!stoppedTo) {
    return escalateRecoveryRequired({ home, record, lock, reason: "candidate_stop_failed", now, fsOps });
  }
  const fromHealthy = await probeEngineHealthy(record.from, ops);
  if (!fromHealthy) {
    const started = await ensureEngineStarted(record.from, ops);
    if (!started.ok) {
      return escalateRecoveryRequired({ home, record, lock, reason: started.code ?? "from_resume_failed", now, fsOps });
    }
    if (ops.probeHealth) {
      const verified = await probeEngineHealthy(record.from, ops);
      if (!verified) {
        return escalateRecoveryRequired({ home, record, lock, reason: "from_resume_unhealthy", now, fsOps });
      }
    }
  }
  await ops.faultHook?.("recover_before_cancel_commit", record);
  const finalRecord = transitionEngineSwitchJournal({
    home,
    expectedAttempt: record.attempt,
    expectedRevision: record.revision,
    nextPhase: "cancelled",
    patch: {
      launch: "from",
      reasonCode: "recovered_pre_handoff",
      recoveredAt: now(),
    },
    lock,
    now,
    fs: fsOps,
  });
  releaseEngineSwitchReserve(home, fsOps);
  return { ok: true, action: "cancelled", idempotent: false, record: finalRecord, reason: "recovered_pre_handoff" };
}

async function recoverCommitting({ home, record, lock, ops, now, fsOps }) {
  const toHealthy = await probeEngineHealthy(record.to, ops);
  if (toHealthy) {
    applyConfigEnginePreservingUserEdits({
      home,
      targetEngine: record.to.engine,
      configBefore: record.configBefore,
    });
    await ops.faultHook?.("recover_before_commit_done", record);
    const committed = transitionEngineSwitchJournal({
      home,
      expectedAttempt: record.attempt,
      expectedRevision: record.revision,
      nextPhase: "committed",
      patch: { launch: "to", recoveredAt: now() },
      lock,
      now,
      fs: fsOps,
    });
    releaseEngineSwitchReserve(home, fsOps);
    return { ok: true, action: "committed", idempotent: false, record: committed, reason: "recovered_commit" };
  }
  return rollbackToFrom({
    home,
    record,
    lock,
    ops,
    reason: "commit_candidate_unhealthy",
    holdCandidate: true,
    now,
    fsOps,
  });
}

export async function recoverEngineSwitch({
  home,
  ops = {},
  now = Date.now,
  lockOptions = {},
  fs: fsOps = {},
} = {}) {
  const canonicalHome = activationHome(home);
  const lock = acquireEngineSwitchLock({ home: canonicalHome, now, fs: fsOps, ...lockOptions });
  try {
    const read = readEngineSwitchJournal({ home: canonicalHome, fs: fsOps });
    if (read.status === "absent") {
      releaseEngineSwitchReserve(canonicalHome, fsOps);
      return { ok: true, action: "noop", idempotent: true, record: null, reason: "no_journal" };
    }
    if (read.status === "unknown" || read.status === "malformed" || read.status === "unreadable") {
      return {
        ok: false,
        action: "fail-closed",
        idempotent: true,
        record: null,
        status: read.status,
        reason: `journal_${read.status}`,
      };
    }

    const record = read.value;
    if (TERMINAL_STATES.has(record.phase)) {
      if (record.phase !== "recovery-required") releaseEngineSwitchReserve(canonicalHome, fsOps);
      return {
        ok: record.phase !== "recovery-required",
        action: record.phase === "recovery-required" ? "recovery-required" : "noop",
        idempotent: true,
        record,
        reason: `already_${record.phase}`,
      };
    }

    if (PRE_HANDOFF_STATES.has(record.phase)) {
      return await cancelBeforeHandoff({ home: canonicalHome, record, lock, ops, now, fsOps });
    }
    if (record.phase === "handing-over") {
      return await rollbackToFrom({
        home: canonicalHome,
        record,
        lock,
        ops,
        reason: "recovered_handing_over",
        holdCandidate: false,
        now,
        fsOps,
      });
    }
    if (CANDIDATE_ACTIVE_STATES.has(record.phase)) {
      return await rollbackToFrom({
        home: canonicalHome,
        record,
        lock,
        ops,
        reason: `recovered_${record.phase}`,
        holdCandidate: true,
        now,
        fsOps,
      });
    }
    if (record.phase === "committing") {
      return await recoverCommitting({ home: canonicalHome, record, lock, ops, now, fsOps });
    }
    if (record.phase === "rolling-back") {
      return await rollbackToFrom({
        home: canonicalHome,
        record,
        lock,
        ops,
        reason: record.rollbackReason ?? "recovered_rolling_back",
        holdCandidate: false,
        now,
        fsOps,
      });
    }
    return escalateRecoveryRequired({ home: canonicalHome, record, lock, reason: "unexpected_phase", now, fsOps });
  } finally {
    lock.release();
  }
}
