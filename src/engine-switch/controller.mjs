import { randomUUID } from "node:crypto";
import { activationHome } from "../update/activation-journal.mjs";
import {
  acquireEngineSwitchLock,
  beginEngineSwitchJournal,
  createEngineSwitchRecord,
  endpointHoldKeys,
  readEngineSwitchJournal,
  releaseEngineSwitchReserve,
  transitionEngineSwitchJournal,
} from "./journal.mjs";
import { readConfigBeforeSnapshot, runEngineSwitchPreflight } from "./preflight.mjs";
import { applyConfigEnginePreservingUserEdits } from "./recover.mjs";

function step(home, current, nextPhase, patch, lock, now, fsOps) {
  return transitionEngineSwitchJournal({
    home,
    expectedAttempt: current.attempt,
    expectedRevision: current.revision,
    nextPhase,
    patch,
    lock,
    now,
    fs: fsOps,
  });
}

async function runOp(fn, fallback = { ok: true }) {
  if (!fn) return fallback;
  const res = await fn();
  if (res === undefined) return fallback;
  return typeof res === "boolean" ? { ok: res } : res;
}

async function executeAutoRollback({ home, current, lock, ops, reason, holdCandidate, now, fsOps }) {
  if (current.rollbacksUsed >= 1) {
    const failed = step(home, current, "recovery-required", { launch: "none", failureCode: "rollback_budget_exhausted" }, lock, now, fsOps);
    return { ok: false, outcome: "recovery-required", record: failed, reason: "rollback_budget_exhausted" };
  }
  const heldPatch = holdCandidate ? endpointHoldKeys(current.to) : [];
  let state = step(
    home,
    current,
    "rolling-back",
    { launch: "from", rollbacksUsed: 1, rollbackReason: reason, ...(heldPatch.length > 0 ? { heldBuilds: heldPatch } : {}) },
    lock,
    now,
    fsOps,
  );
  await ops.faultHook?.("K-18", state);

  const stopCandidate = await runOp(() => ops.stopEngine?.(state.to));
  if (!stopCandidate.ok) {
    const failed = step(home, state, "recovery-required", { launch: "none", failureCode: "candidate_stop_failed" }, lock, now, fsOps);
    return { ok: false, outcome: "recovery-required", record: failed, reason: "candidate_stop_failed" };
  }

  let ownerEpochAfter = state.ownerEpochAfter;
  const handoff = await runOp(() => ops.handoffOwnership?.({ home, targetEngine: state.from.engine, attempt: state.attempt, direction: "rollback" }));
  if (!handoff.ok) {
    const failed = step(home, state, "recovery-required", { launch: "none", failureCode: handoff.code ?? "rollback_handoff_failed" }, lock, now, fsOps);
    return { ok: false, outcome: "recovery-required", record: failed, reason: handoff.code ?? "rollback_handoff_failed" };
  }
  if (Number.isSafeInteger(handoff.writerEpoch)) ownerEpochAfter = handoff.writerEpoch;
  await ops.faultHook?.("K-19", state);

  const restoreTarget = state.configBefore.present ? state.configBefore.engine : null;
  applyConfigEnginePreservingUserEdits({ home, targetEngine: restoreTarget, configBefore: state.configBefore });

  const startFrom = await runOp(() => ops.startEngine?.(state.from));
  const healthFrom = startFrom.ok ? await runOp(() => ops.probeHealth?.(state.from)) : { ok: false };
  if (!startFrom.ok || !healthFrom.ok) {
    await ops.faultHook?.("K-21", state);
    const failed = step(home, state, "recovery-required", { launch: "none", failureCode: startFrom.code ?? "from_restart_failed" }, lock, now, fsOps);
    return { ok: false, outcome: "recovery-required", record: failed, reason: startFrom.code ?? "from_restart_failed" };
  }
  await ops.faultHook?.("K-20", state);

  state = step(
    home,
    state,
    "rolled-back",
    { launch: "from", ...(ownerEpochAfter !== undefined ? { ownerEpochAfter } : {}) },
    lock,
    now,
    fsOps,
  );
  releaseEngineSwitchReserve(home, fsOps);
  return { ok: false, outcome: "rolled-back", record: state, reason };
}

async function cancelSwitch({ home, current, lock, ops, reason, now, fsOps }) {
  const resumed = await runOp(() => ops.resumeEngine?.(current.from));
  if (!resumed.ok) {
    const failed = step(home, current, "recovery-required", { launch: "none", failureCode: resumed.code ?? "from_resume_failed" }, lock, now, fsOps);
    return { ok: false, outcome: "recovery-required", record: failed, reason: resumed.code ?? "from_resume_failed" };
  }
  const cancelled = step(home, current, "cancelled", { launch: "from", reasonCode: reason }, lock, now, fsOps);
  releaseEngineSwitchReserve(home, fsOps);
  return { ok: false, outcome: "cancelled", record: cancelled, reason };
}

async function stopSourceEngine({ home, current, lock, ops, now, fsOps }) {
  let state = step(home, current, "draining", { launch: "from" }, lock, now, fsOps);
  await ops.faultHook?.("K-05", state);
  const drained = await runOp(() => ops.drain?.(state.from));
  if (!drained.ok) {
    return { ok: false, result: await cancelSwitch({ home, current: state, lock, ops, reason: drained.code ?? "drain_failed", now, fsOps }) };
  }
  state = step(home, state, "stopping", { launch: "from" }, lock, now, fsOps);
  await ops.faultHook?.("K-06", state);
  const stopped = await runOp(() => ops.stopEngine?.(state.from));
  if (!stopped.ok) {
    return { ok: false, result: await cancelSwitch({ home, current: state, lock, ops, reason: stopped.code ?? "stop_failed", now, fsOps }) };
  }
  state = step(home, state, "stopped", { launch: "none" }, lock, now, fsOps);
  await ops.faultHook?.("K-07", state);
  return { ok: true, state };
}

async function activateAndCommitCandidate({ home, current, ownerEpochAfter, lock, ops, now, fsOps }) {
  if (current.candidateStarts >= 1) {
    return executeAutoRollback({ home, current, lock, ops, reason: "candidate_start_limit", holdCandidate: true, now, fsOps });
  }
  const startPatch = {
    launch: "to",
    candidateStarts: 1,
    ...(Number.isSafeInteger(ownerEpochAfter) ? { ownerEpochAfter } : {}),
  };
  let state = step(home, current, "starting", startPatch, lock, now, fsOps);
  await ops.faultHook?.("K-11", state);

  const started = await runOp(() => ops.startEngine?.(state.to));
  await ops.faultHook?.("K-12", state);
  if (!started.ok) {
    return executeAutoRollback({ home, current: state, lock, ops, reason: started.code ?? "candidate_start_failed", holdCandidate: true, now, fsOps });
  }

  state = step(home, state, "probation", { launch: "to" }, lock, now, fsOps);
  await ops.faultHook?.("K-13", state);
  const probation = await runOp(() => ops.probeProbation?.(state.to));
  await ops.faultHook?.("K-14", state);
  if (!probation.ok) {
    return executeAutoRollback({ home, current: state, lock, ops, reason: probation.code ?? "probation_failed", holdCandidate: true, now, fsOps });
  }

  state = step(home, state, "committing", { launch: "to" }, lock, now, fsOps);
  await ops.faultHook?.("K-15", state);
  applyConfigEnginePreservingUserEdits({ home, targetEngine: state.to.engine, configBefore: state.configBefore });
  await ops.faultHook?.("K-16", state);

  state = step(home, state, "committed", { launch: "to" }, lock, now, fsOps);
  await ops.faultHook?.("K-17", state);
  releaseEngineSwitchReserve(home, fsOps);
  return { ok: true, outcome: "committed", record: state, reason: null };
}

export async function runEngineSwitch({
  home,
  attempt = randomUUID(),
  from,
  to,
  bundle,
  binaryPath,
  targetReads,
  targetPlatform,
  targetArch,
  forceHeld = false,
  minDiskBytes,
  reserveBytes,
  availableDiskBytes,
  extraBlockers,
  ops = {},
  now = Date.now,
  lockOptions = {},
  fs: fsOps = {},
} = {}) {
  const canonicalHome = activationHome(home);
  const lock = acquireEngineSwitchLock({ home: canonicalHome, now, fs: fsOps, ...lockOptions });
  try {
    await ops.faultHook?.("K-01", { attempt, phase: "lock-acquired" });

    const preCheck = runEngineSwitchPreflight({
      home: canonicalHome,
      attempt,
      from,
      to,
      bundle,
      binaryPath,
      targetReads,
      targetPlatform,
      targetArch,
      forceHeld,
      minDiskBytes,
      reserveBytes,
      availableDiskBytes,
      createArtifacts: false,
      extraBlockers,
      fs: fsOps,
    });
    if (!preCheck.ok) {
      return { ok: false, outcome: "refused", record: null, preflight: preCheck, blockers: preCheck.blockers, reason: preCheck.blockers[0]?.id ?? "preflight_blocked" };
    }

    const configBefore = preCheck.configBefore ?? readConfigBeforeSnapshot(canonicalHome);
    const initial = createEngineSwitchRecord({
      attempt,
      revision: 0,
      phase: "planned",
      from,
      to: preCheck.to,
      launch: "from",
      candidateStarts: 0,
      rollbacksUsed: 0,
      heldBuilds: preCheck.heldBuilds,
      configBefore,
      startedAt: now(),
    });
    let state = beginEngineSwitchJournal({ home: canonicalHome, record: initial, lock, fs: fsOps });
    await ops.faultHook?.("K-02", state);

    const artifactPreflight = runEngineSwitchPreflight({
      home: canonicalHome,
      attempt,
      allowPlannedAttempt: attempt,
      from,
      to: state.to,
      bundle,
      binaryPath,
      targetReads,
      targetPlatform,
      targetArch,
      forceHeld,
      minDiskBytes,
      reserveBytes,
      availableDiskBytes,
      createArtifacts: true,
      extraBlockers,
      fs: fsOps,
    });
    await ops.faultHook?.("K-03", state);
    if (!artifactPreflight.ok) {
      return await cancelSwitch({ home: canonicalHome, current: state, lock, ops, reason: artifactPreflight.blockers[0]?.id ?? "preflight_failed", now, fsOps });
    }

    state = step(canonicalHome, state, "checked", { launch: "from", snapshotId: attempt }, lock, now, fsOps);
    await ops.faultHook?.("K-04", state);

    const stopped = await stopSourceEngine({ home: canonicalHome, current: state, lock, ops, now, fsOps });
    if (!stopped.ok) return stopped.result;
    state = stopped.state;

    state = step(canonicalHome, state, "handing-over", { launch: "none" }, lock, now, fsOps);
    await ops.faultHook?.("K-08", state);

    const handoff = await runOp(() => ops.handoffOwnership?.({
      home: canonicalHome,
      targetEngine: state.to.engine,
      attempt: state.attempt,
      direction: "forward",
      onAfterEpochBump: epoch => ops.faultHook?.("K-09", { ...state, ownerEpochAfter: epoch }),
    }));
    if (!handoff.ok) {
      return await executeAutoRollback({
        home: canonicalHome,
        current: state,
        lock,
        ops,
        reason: handoff.code ?? "ownership_handoff_failed",
        holdCandidate: false,
        now,
        fsOps,
      });
    }
    const ownerEpochAfter = Number.isSafeInteger(handoff.writerEpoch) ? handoff.writerEpoch : undefined;
    await ops.faultHook?.("K-10", { ...state, ...(ownerEpochAfter !== undefined ? { ownerEpochAfter } : {}) });

    return await activateAndCommitCandidate({ home: canonicalHome, current: state, ownerEpochAfter, lock, ops, now, fsOps });
  } finally {
    lock.release();
  }
}

export async function rollbackEngineSwitch({
  home,
  currentVersion,
  from,
  to,
  bundle,
  binaryPath,
  targetReads,
  ops = {},
  now = Date.now,
  lockOptions = {},
  fs: fsOps = {},
} = {}) {
  const canonicalHome = activationHome(home);
  const existing = readEngineSwitchJournal({ home: canonicalHome, fs: fsOps });
  const committedRust = existing.status === "known" && existing.value.phase === "committed" && existing.value.to.engine === "rust";
  const inferredFrom = from ?? (committedRust ? existing.value.to : { engine: "rust", version: currentVersion ?? "0.0.0" });
  const inferredTo = to ?? (committedRust ? existing.value.from : { engine: "ts", version: currentVersion ?? "0.0.0" });
  return runEngineSwitch({
    home: canonicalHome,
    from: inferredFrom,
    to: inferredTo,
    bundle,
    binaryPath,
    targetReads,
    forceHeld: true,
    ops,
    now,
    lockOptions,
    fs: fsOps,
  });
}
