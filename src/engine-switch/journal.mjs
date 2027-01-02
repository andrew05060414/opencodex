import { randomUUID } from "node:crypto";
import {
  closeSync, constants as fsConstants, existsSync, fstatSync, fsyncSync, lstatSync,
  mkdirSync, openSync, readSync, renameSync, unlinkSync, writeFileSync,
} from "node:fs";
import { dirname, isAbsolute, join, resolve } from "node:path";
import {
  acquireActivationLock, activationHome, assertActivationLock, assertNoLinkPath,
  ENGINE_JOURNAL_KIND, inspectActivationLock, journalPath,
  readActivationJournal, UPDATE_JOURNAL_KIND,
} from "../update/activation-journal.mjs";
import { retryWindowsTransientFs } from "../update/windows-fs-retry.mjs";

const ENGINE_SWITCH_SCHEMA = 1;
const ENGINE_SWITCH_KIND = ENGINE_JOURNAL_KIND;
const ENGINE_SWITCH_MAX_BYTES = 128 * 1024;
const ENGINE_SWITCH_RESERVE_FILENAME = "engine-switch.reserve";
export const ENGINE_SWITCH_RESERVE_BYTES = 64 * 1024;
const VALID_ENGINES = Object.freeze(["ts", "rust"]);
const VALID_LAUNCH_TARGETS = Object.freeze(["from", "to", "none"]);

const ENGINE_SWITCH_STATES = Object.freeze([
  "planned", "checked", "draining", "stopping", "stopped", "handing-over", "starting",
  "probation", "committing", "committed", "rolling-back", "rolled-back", "cancelled", "recovery-required",
]);

export const TERMINAL_ENGINE_SWITCH_STATES = Object.freeze([
  "committed", "rolled-back", "cancelled", "recovery-required",
]);

const ENGINE_SWITCH_TRANSITIONS = Object.freeze({
  planned: Object.freeze(["checked", "cancelled", "recovery-required"]),
  checked: Object.freeze(["draining", "cancelled", "recovery-required"]),
  draining: Object.freeze(["stopping", "cancelled", "recovery-required"]),
  stopping: Object.freeze(["stopped", "cancelled", "recovery-required"]),
  stopped: Object.freeze(["handing-over", "cancelled", "recovery-required"]),
  "handing-over": Object.freeze(["starting", "rolling-back", "recovery-required"]),
  starting: Object.freeze(["probation", "rolling-back", "recovery-required"]),
  probation: Object.freeze(["committing", "rolling-back", "recovery-required"]),
  committing: Object.freeze(["committed", "rolling-back", "recovery-required"]),
  committed: Object.freeze([]),
  "rolling-back": Object.freeze(["rolled-back", "recovery-required"]),
  "rolled-back": Object.freeze([]),
  cancelled: Object.freeze([]),
  "recovery-required": Object.freeze([]),
});

const STATE_SET = new Set(ENGINE_SWITCH_STATES);
const TERMINAL_SET = new Set(TERMINAL_ENGINE_SWITCH_STATES);
const UPDATE_TERMINAL_PHASES = new Set(["committed", "closed", "cancelled"]);
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;
const SHA256_RE = /^[0-9a-f]{64}$/;
const HELD_BUILD_RE = /^(?:ts|rust)@[0-9a-fA-F]{7,64}$/;
const SAFE_CODE_RE = /^[a-z0-9._-]{1,64}$/i;

const ALLOWED_TOP_KEYS = new Set([
  "schema", "kind", "attempt", "revision", "phase", "from", "to", "launch",
  "candidateStarts", "rollbacksUsed", "heldBuilds", "configBefore", "snapshotId",
  "ownerEpochBefore", "ownerEpochAfter", "startedAt", "updatedAt",
  "reasonCode", "failureCode", "rollbackReason", "recoveredAt",
]);

const ALLOWED_ENDPOINT_KEYS = new Set(["engine", "version", "buildSha", "binarySha256"]);
const ALLOWED_CONFIG_BEFORE_KEYS = new Set(["engine", "sha256", "present"]);

function codeError(message, code, details = {}) {
  return Object.assign(new Error(message), { code, ...details });
}

function isPlainObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function validKeys(obj, allowed) {
  return Object.keys(obj).every(key => allowed.has(key));
}

function validEndpoint(value) {
  if (!isPlainObject(value) || !validKeys(value, ALLOWED_ENDPOINT_KEYS)) return false;
  if (!VALID_ENGINES.includes(value.engine)) return false;
  if (typeof value.version !== "string" || value.version.length === 0 || value.version.length > 64) return false;
  if (value.buildSha !== undefined && (typeof value.buildSha !== "string" || !/^[0-9a-fA-F]{7,64}$/.test(value.buildSha))) {
    return false;
  }
  if (value.binarySha256 !== undefined && (typeof value.binarySha256 !== "string" || !SHA256_RE.test(value.binarySha256))) {
    return false;
  }
  return true;
}

function validConfigBefore(value) {
  if (!isPlainObject(value) || !validKeys(value, ALLOWED_CONFIG_BEFORE_KEYS)) return false;
  if (value.engine !== null && !VALID_ENGINES.includes(value.engine)) return false;
  if (typeof value.present !== "boolean") return false;
  if (value.present) {
    if (typeof value.sha256 !== "string" || !SHA256_RE.test(value.sha256)) return false;
  } else if (value.sha256 !== null) {
    return false;
  }
  return true;
}

function validEngineSwitchRecord(value) {
  if (!isPlainObject(value) || !validKeys(value, ALLOWED_TOP_KEYS)) return false;
  if (value.schema !== ENGINE_SWITCH_SCHEMA || value.kind !== ENGINE_SWITCH_KIND) return false;
  if (typeof value.attempt !== "string" || !UUID_RE.test(value.attempt)) return false;
  if (!Number.isSafeInteger(value.revision) || value.revision < 0) return false;
  if (!STATE_SET.has(value.phase)) return false;
  if (!validEndpoint(value.from) || !validEndpoint(value.to)) return false;
  if (value.from.engine === value.to.engine) return false;
  if (!VALID_LAUNCH_TARGETS.includes(value.launch)) return false;
  if (!Number.isSafeInteger(value.candidateStarts) || value.candidateStarts < 0 || value.candidateStarts > 1) return false;
  if (!Number.isSafeInteger(value.rollbacksUsed) || value.rollbacksUsed < 0 || value.rollbacksUsed > 1) return false;
  if (!Array.isArray(value.heldBuilds) || value.heldBuilds.length > 64) return false;
  if (value.heldBuilds.some(entry => typeof entry !== "string" || !HELD_BUILD_RE.test(entry))) return false;
  if (!validConfigBefore(value.configBefore)) return false;
  if (value.snapshotId !== undefined && (typeof value.snapshotId !== "string" || !UUID_RE.test(value.snapshotId))) return false;
  for (const epochKey of ["ownerEpochBefore", "ownerEpochAfter"]) {
    const epoch = value[epochKey];
    if (epoch !== undefined && (!Number.isSafeInteger(epoch) || epoch < 0)) return false;
  }
  for (const tsKey of ["startedAt", "updatedAt", "recoveredAt"]) {
    const ts = value[tsKey];
    if (ts !== undefined && (!Number.isSafeInteger(ts) || ts < 0)) return false;
  }
  for (const codeKey of ["reasonCode", "failureCode", "rollbackReason"]) {
    const item = value[codeKey];
    if (item !== undefined && (typeof item !== "string" || !SAFE_CODE_RE.test(item))) return false;
  }
  return true;
}

function engineSwitchJournalPath(home) {
  return journalPath(activationHome(home), ENGINE_SWITCH_KIND);
}

function engineSwitchReservePath(home) {
  return assertNoLinkPath(join(dirname(engineSwitchJournalPath(home)), ENGINE_SWITCH_RESERVE_FILENAME), { allowMissingLeaf: true });
}

function buildHoldKey(endpoint) {
  if (!endpoint || !VALID_ENGINES.includes(endpoint.engine)) return null;
  if (typeof endpoint.binarySha256 === "string" && SHA256_RE.test(endpoint.binarySha256)) {
    return `${endpoint.engine}@${endpoint.binarySha256.slice(0, 16)}`;
  }
  if (typeof endpoint.buildSha === "string" && /^[0-9a-fA-F]{7,64}$/.test(endpoint.buildSha)) {
    return `${endpoint.engine}@${endpoint.buildSha.toLowerCase()}`;
  }
  return null;
}

export function endpointHoldKeys(endpoint) {
  if (!endpoint || !VALID_ENGINES.includes(endpoint.engine)) return [];
  const keys = [];
  if (typeof endpoint.binarySha256 === "string" && SHA256_RE.test(endpoint.binarySha256)) {
    keys.push(`${endpoint.engine}@${endpoint.binarySha256.slice(0, 16)}`);
  }
  if (typeof endpoint.buildSha === "string" && /^[0-9a-fA-F]{7,64}$/.test(endpoint.buildSha)) {
    keys.push(`${endpoint.engine}@${endpoint.buildSha.toLowerCase()}`);
  }
  return [...new Set(keys)];
}

function readBoundedFile(path, maxBytes, fsOps = {}) {
  const flags = fsConstants.O_RDONLY | (fsConstants.O_NONBLOCK ?? 0) | (fsConstants.O_NOFOLLOW ?? 0);
  const open = fsOps.openSync ?? openSync;
  const fd = retryWindowsTransientFs(() => open(path, flags), fsOps);
  try {
    const stat = (fsOps.fstatSync ?? fstatSync)(fd);
    if (!stat.isFile() || stat.size > maxBytes) {
      throw codeError("engine-switch journal is not a bounded regular file", "EENGINESWITCHFORMAT");
    }
    const bytes = Buffer.alloc(stat.size);
    let offset = 0;
    while (offset < bytes.length) {
      const count = (fsOps.readSync ?? readSync)(fd, bytes, offset, bytes.length - offset, offset);
      if (count === 0) throw codeError("engine-switch journal read was truncated", "EENGINESWITCHFORMAT");
      offset += count;
    }
    return new Uint8Array(bytes);
  } finally {
    (fsOps.closeSync ?? closeSync)(fd);
  }
}

function durableDirectory(path, fsOps = {}) {
  if (process.platform === "win32") return;
  const open = fsOps.openSync ?? openSync;
  const sync = fsOps.fsyncSync ?? fsyncSync;
  const close = fsOps.closeSync ?? closeSync;
  const fd = open(path, "r");
  try { sync(fd); } finally { close(fd); }
}

function writeAtomicBytes(path, bytes, fsOps = {}) {
  const open = fsOps.openSync ?? openSync;
  const write = fsOps.writeFileSync ?? writeFileSync;
  const sync = fsOps.fsyncSync ?? fsyncSync;
  const close = fsOps.closeSync ?? closeSync;
  const rename = fsOps.renameSync ?? renameSync;
  const remove = fsOps.unlinkSync ?? unlinkSync;
  const parent = dirname(path);
  mkdirSync(parent, { recursive: true, mode: 0o700 });
  const temp = `${path}.${randomUUID()}.tmp`;
  let fd;
  try {
    fd = open(temp, "wx", 0o600);
    write(fd, bytes);
    sync(fd);
    close(fd);
    fd = undefined;
    retryWindowsTransientFs(() => rename(temp, path), fsOps);
    durableDirectory(parent, fsOps);
  } catch (error) {
    if (fd !== undefined) {
      try { close(fd); } catch { /* descriptor closes with process */ }
    }
    try { remove(temp); } catch { /* orphaned temp file */ }
    throw error;
  }
}

export function allocateEngineSwitchReserve(home, bytes = ENGINE_SWITCH_RESERVE_BYTES, fsOps = {}) {
  const path = engineSwitchReservePath(home);
  const payload = Buffer.alloc(Math.max(4096, bytes), 0);
  writeAtomicBytes(path, payload, fsOps);
  return { path, bytes: payload.byteLength };
}

export function releaseEngineSwitchReserve(home, fsOps = {}) {
  const path = engineSwitchReservePath(home);
  try {
    (fsOps.unlinkSync ?? unlinkSync)(path);
    durableDirectory(dirname(path), fsOps);
    return true;
  } catch (error) {
    if (error?.code === "ENOENT") return false;
    throw error;
  }
}

function writeWithReserveFallback(home, path, bytes, fsOps = {}) {
  try {
    writeAtomicBytes(path, bytes, fsOps);
  } catch (error) {
    if (error?.code !== "ENOSPC") throw error;
    const freed = releaseEngineSwitchReserve(home, fsOps);
    if (!freed) throw error;
    writeAtomicBytes(path, bytes, fsOps);
  }
}

export function readEngineSwitchJournal({ home, fs: fsOps } = {}) {
  const canonicalHome = activationHome(home);
  const path = engineSwitchJournalPath(canonicalHome);
  try {
    const raw = readBoundedFile(path, ENGINE_SWITCH_MAX_BYTES, fsOps);
    let text;
    try { text = new TextDecoder("utf-8", { fatal: true }).decode(raw); }
    catch { return { status: "malformed", path, raw }; }
    let value;
    try { value = JSON.parse(text); }
    catch { return { status: "malformed", path, raw }; }
    if (!isPlainObject(value)) return { status: "malformed", path, raw };
    if (value.schema !== ENGINE_SWITCH_SCHEMA || value.kind !== ENGINE_SWITCH_KIND) {
      return { status: "unknown", path, raw, value };
    }
    if (!validEngineSwitchRecord(value)) {
      return { status: "malformed", path, raw, value };
    }
    return { status: "known", path, raw, value };
  } catch (error) {
    if (error?.code === "ENOENT") return { status: "absent", path };
    if (error?.code === "EJOURNALLINK") throw error;
    if (error?.code === "EENGINESWITCHFORMAT" || error?.code === "EISDIR") {
      return { status: "malformed", path, error };
    }
    return { status: "unreadable", path, error };
  }
}

export function readActiveUpdateJournalStatus({ home, fs: fsOps } = {}) {
  const canonicalHome = activationHome(home);
  const update = readActivationJournal({ home: canonicalHome, kind: UPDATE_JOURNAL_KIND, fs: fsOps });
  if (update.status === "absent") return { active: false, status: "absent", phase: null };
  if (update.status === "known") {
    const active = !UPDATE_TERMINAL_PHASES.has(update.value.phase);
    return { active, status: "known", phase: update.value.phase, attempt: update.value.attempt };
  }
  return { active: true, status: update.status, phase: null };
}

export function acquireEngineSwitchLock({ home, now, leaseMs, processIdentity, fs: fsOps, processAlive, ownScope } = {}) {
  return acquireActivationLock({ home: activationHome(home), kind: ENGINE_SWITCH_KIND, now, leaseMs, processIdentity, fs: fsOps, processAlive, ownScope });
}

export function inspectEngineSwitchLock({ home, now, processAlive, ownScope } = {}) {
  return inspectActivationLock({ home: activationHome(home), kind: ENGINE_SWITCH_KIND, now, processAlive, ownScope });
}

export function createEngineSwitchRecord({
  attempt = randomUUID(), revision = 0, phase = "planned", from, to, launch = "from",
  candidateStarts = 0, rollbacksUsed = 0, heldBuilds = [], configBefore,
  startedAt = Date.now(), updatedAt = startedAt, snapshotId, ownerEpochBefore, reasonCode,
} = {}) {
  const record = {
    schema: ENGINE_SWITCH_SCHEMA, kind: ENGINE_SWITCH_KIND, attempt, revision, phase, from, to, launch,
    candidateStarts, rollbacksUsed, heldBuilds: [...new Set(heldBuilds)], configBefore, startedAt, updatedAt,
    ...(snapshotId !== undefined ? { snapshotId } : {}),
    ...(ownerEpochBefore !== undefined ? { ownerEpochBefore } : {}),
    ...(reasonCode !== undefined ? { reasonCode } : {}),
  };
  if (!validEngineSwitchRecord(record)) throw codeError("invalid engine-switch journal record", "EENGINESWITCHFORMAT");
  return record;
}

function assertUpdateNotActive(home, fsOps) {
  const update = readActiveUpdateJournalStatus({ home, fs: fsOps });
  if (update.active) {
    throw codeError(
      `concurrent update journal is active or unusable (${update.status}${update.phase ? `:${update.phase}` : ""})`,
      "EUPDATEACTIVE",
      { update },
    );
  }
}

function archivePreviousRecord(home, previous, fsOps = {}) {
  const updateDir = dirname(engineSwitchJournalPath(home));
  const archiveDir = assertNoLinkPath(join(updateDir, "attempts", previous.value.attempt), { allowMissingLeaf: true });
  mkdirSync(archiveDir, { recursive: true, mode: 0o700 });
  const archivePath = join(archiveDir, "engine-switch.json");
  if (existsSync(archivePath)) {
    const existing = readBoundedFile(archivePath, ENGINE_SWITCH_MAX_BYTES, fsOps);
    if (Buffer.compare(Buffer.from(existing), Buffer.from(previous.raw)) === 0) return archivePath;
    throw codeError("engine-switch archive already exists with different bytes", "EENGINESWITCHARCHIVE");
  }
  writeAtomicBytes(archivePath, Buffer.from(previous.raw), fsOps);
  return archivePath;
}

function writeAndVerifyRecord(home, record, fsOps = {}) {
  const path = engineSwitchJournalPath(home);
  const bytes = Buffer.from(`${JSON.stringify(record)}\n`, "utf8");
  if (bytes.byteLength > ENGINE_SWITCH_MAX_BYTES) {
    throw codeError("engine-switch journal exceeds maximum size", "EENGINESWITCHFORMAT");
  }
  const existed = existsSync(path);
  if (!existed) durableDirectory(dirname(dirname(path)), fsOps);
  writeWithReserveFallback(home, path, bytes, fsOps);
  const verified = readEngineSwitchJournal({ home, fs: fsOps });
  if (verified.status !== "known" || Buffer.compare(Buffer.from(verified.raw), bytes) !== 0) {
    throw codeError("engine-switch journal readback verification failed", "EENGINESWITCHREADBACK");
  }
  return verified.value;
}

export function beginEngineSwitchJournal({ home, record, lock, allowReplaceRecovery = false, fs: fsOps = {} } = {}) {
  const canonicalHome = activationHome(home);
  assertActivationLock(lock, canonicalHome, ENGINE_SWITCH_KIND);
  assertUpdateNotActive(canonicalHome, fsOps);
  if (!validEngineSwitchRecord(record) || record.phase !== "planned" || record.revision !== 0) {
    throw codeError("new engine-switch journal must start at phase planned with revision 0", "EENGINESWITCHPHASE");
  }
  const current = readEngineSwitchJournal({ home: canonicalHome, fs: fsOps });
  if (current.status === "unknown" || current.status === "malformed" || current.status === "unreadable") {
    throw codeError(`refusing to overwrite ${current.status} engine-switch journal`, "EENGINESWITCHUNKNOWN", { current });
  }
  if (current.status === "known") {
    if (!TERMINAL_SET.has(current.value.phase)) {
      throw codeError(`engine-switch attempt ${current.value.attempt} is already active in phase ${current.value.phase}`, "EENGINESWITCHBUSY");
    }
    if (current.value.phase === "recovery-required" && !allowReplaceRecovery) {
      throw codeError("engine-switch journal is in recovery-required; run explicit recovery first", "EENGINESWITCHRECOVERY");
    }
    if (current.value.attempt === record.attempt) {
      throw codeError("new engine-switch attempt must use a fresh attempt id", "EENGINESWITCHATTEMPT");
    }
    archivePreviousRecord(canonicalHome, current, fsOps);
  }
  return writeAndVerifyRecord(canonicalHome, record, fsOps);
}

function canTransitionEngineSwitch(fromPhase, toPhase) {
  return Boolean(ENGINE_SWITCH_TRANSITIONS[fromPhase]?.includes(toPhase));
}

function sameEndpoint(left, right) {
  return left.engine === right.engine
    && left.version === right.version
    && left.buildSha === right.buildSha
    && left.binarySha256 === right.binarySha256;
}

export function transitionEngineSwitchJournal({
  home,
  expectedAttempt,
  expectedRevision,
  nextPhase,
  patch = {},
  lock,
  now = Date.now,
  fs: fsOps = {},
} = {}) {
  const canonicalHome = activationHome(home);
  assertActivationLock(lock, canonicalHome, ENGINE_SWITCH_KIND);
  const current = readEngineSwitchJournal({ home: canonicalHome, fs: fsOps });
  if (current.status === "absent") throw codeError("engine-switch journal is absent", "EENGINESWITCHABSENT");
  if (current.status !== "known") {
    throw codeError(`cannot transition ${current.status} engine-switch journal`, "EENGINESWITCHUNKNOWN", { current });
  }
  const record = current.value;
  if (record.attempt !== expectedAttempt || record.revision !== expectedRevision) {
    throw codeError("engine-switch journal CAS mismatch", "EENGINESWITCHCAS", { current: record });
  }
  const targetPhase = nextPhase ?? patch.phase;
  if (!canTransitionEngineSwitch(record.phase, targetPhase)) {
    throw codeError(`illegal engine-switch transition: ${record.phase} -> ${targetPhase}`, "EENGINESWITCHPHASE", {
      from: record.phase,
      to: targetPhase,
    });
  }
  const nextStarts = patch.candidateStarts ?? record.candidateStarts;
  const nextRollbacks = patch.rollbacksUsed ?? record.rollbacksUsed;
  if (nextStarts < record.candidateStarts || nextStarts > 1) {
    throw codeError("candidateStarts must be monotonic and at most 1", "EENGINESWITCHLIMIT");
  }
  if (nextRollbacks < record.rollbacksUsed || nextRollbacks > 1) {
    throw codeError("rollbacksUsed must be monotonic and at most 1", "EENGINESWITCHLIMIT");
  }
  const mergedHeld = Array.isArray(patch.heldBuilds)
    ? [...new Set([...record.heldBuilds, ...patch.heldBuilds])]
    : record.heldBuilds;
  const next = {
    ...record,
    ...patch,
    schema: ENGINE_SWITCH_SCHEMA,
    kind: ENGINE_SWITCH_KIND,
    attempt: record.attempt,
    revision: record.revision + 1,
    phase: targetPhase,
    from: record.from,
    to: record.to,
    configBefore: record.configBefore,
    heldBuilds: mergedHeld,
    updatedAt: now(),
  };
  if (patch.from && !sameEndpoint(patch.from, record.from)) {
    throw codeError("engine-switch journal from endpoint is immutable", "EENGINESWITCHIMMUTABLE");
  }
  if (patch.to && !sameEndpoint(patch.to, record.to)) {
    throw codeError("engine-switch journal to endpoint is immutable", "EENGINESWITCHIMMUTABLE");
  }
  if (!validEngineSwitchRecord(next)) {
    throw codeError("transition produced an invalid engine-switch journal record", "EENGINESWITCHFORMAT");
  }
  return writeAndVerifyRecord(canonicalHome, next, fsOps);
}

export function assertRegularNonLink(path, label) {
  if (typeof path !== "string" || !isAbsolute(path)) {
    throw codeError(`${label} must be an absolute path`, "EENGINESWITCHPATH");
  }
  const safe = assertNoLinkPath(resolve(path), { allowMissingLeaf: false });
  const stat = lstatSync(safe);
  if (!stat.isFile() || stat.isSymbolicLink()) {
    throw codeError(`${label} must be a regular non-symlink file`, "EENGINESWITCHPATH");
  }
  return { path: safe, stat };
}
