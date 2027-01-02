import { createHash, randomUUID, verify as cryptoVerify } from "node:crypto";
import * as fs from "node:fs";
import {
  closeSync,
  existsSync,
  fsyncSync,
  mkdirSync,
  openSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { dirname, join, resolve } from "node:path";
import { activationHome, assertNoLinkPath } from "../update/activation-journal.mjs";
import { homeCompatibilityRefusal } from "../update/state-compatibility.mjs";
import {
  allocateEngineSwitchReserve,
  assertRegularNonLink,
  endpointHoldKeys,
  ENGINE_SWITCH_RESERVE_BYTES,
  readActiveUpdateJournalStatus,
  readEngineSwitchJournal,
  releaseEngineSwitchReserve,
  TERMINAL_ENGINE_SWITCH_STATES,
} from "./journal.mjs";

const BUNDLE_MANIFEST_SCHEMA = "ocx.engine.bundle/1";
const ENGINE_SNAPSHOT_SCHEMA = 1;
const ENGINE_SNAPSHOT_MANIFEST = "engine-switch-snapshot.json";
const ENGINE_SNAPSHOT_COMPLETE = "engine-switch-snapshot-complete.json";
const MIN_PREFLIGHT_DISK_BYTES = 16 * 1024 * 1024;
const NEVER_SNAPSHOT_FILES = Object.freeze([
  "auth.json",
  "codex-accounts.json",
  "usage.jsonl",
  "spend-ledger.jsonl",
  "spend-ledger.salt",
]);

const SHA256_RE = /^[0-9a-f]{64}$/;
const SNAPSHOT_FILES = Object.freeze(["config.json", "state-manifest.json"]);
const HOME_HASH_EXCLUDED_ROOTS = new Set(["update", "backups"]);
const TERMINAL_STATES = new Set(TERMINAL_ENGINE_SWITCH_STATES);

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
    try { unlinkSync(temp); } catch { /* orphaned temp file */ }
    throw error;
  }
}

export function verifySignedBundleManifest({
  manifestBytes,
  signatureBase64,
  publicKeyPem,
  expectedPlatform = process.platform,
  expectedArch = process.arch,
} = {}) {
  if (!manifestBytes || !signatureBase64 || !publicKeyPem) {
    return { ok: false, engineChannel: "public", reason: "missing_bundle_manifest_or_signature", manifest: null };
  }
  const rawBytes = typeof manifestBytes === "string" ? Buffer.from(manifestBytes, "utf8") : Buffer.from(manifestBytes);
  let verified = false;
  try {
    const signature = Buffer.from(String(signatureBase64), "base64");
    verified = cryptoVerify(null, rawBytes, publicKeyPem, signature);
  } catch {
    verified = false;
  }
  if (!verified) {
    return { ok: false, engineChannel: "public", reason: "invalid_bundle_signature", manifest: null };
  }
  let manifest;
  try { manifest = JSON.parse(rawBytes.toString("utf8")); }
  catch { return { ok: false, engineChannel: "public", reason: "malformed_bundle_manifest", manifest: null }; }
  if (!manifest || typeof manifest !== "object" || Array.isArray(manifest)) {
    return { ok: false, engineChannel: "public", reason: "malformed_bundle_manifest", manifest: null };
  }
  if (manifest.schema !== BUNDLE_MANIFEST_SCHEMA) {
    return { ok: false, engineChannel: "public", reason: "unsupported_bundle_schema", manifest: null };
  }
  const channel = manifest.engineChannel === "internal" ? "internal" : "public";
  if (channel === "internal") {
    const target = manifest.target;
    if (!target || typeof target !== "object" || typeof target.platform !== "string" || !target.platform
        || typeof target.arch !== "string" || !target.arch) {
      return { ok: false, engineChannel: "public", reason: "bundle_target_missing", manifest: null };
    }
    if (target.platform !== expectedPlatform || target.arch !== expectedArch) {
      return { ok: false, engineChannel: channel, reason: "bundle_target_mismatch", manifest };
    }
    if (!manifest.binary || typeof manifest.binary !== "object" || typeof manifest.binary.sha256 !== "string"
        || !SHA256_RE.test(manifest.binary.sha256)) {
      return { ok: false, engineChannel: "public", reason: "bundle_binary_sha256_missing", manifest: null };
    }
  } else if (manifest.target && (manifest.target.platform !== expectedPlatform || manifest.target.arch !== expectedArch)) {
    return { ok: false, engineChannel: channel, reason: "bundle_target_mismatch", manifest };
  }
  return { ok: true, engineChannel: channel, reason: null, manifest };
}

export function evaluateEngineChannelGate({ targetEngine, bundle, expectedPlatform, expectedArch } = {}) {
  if (targetEngine === "ts") {
    const verified = bundle ? verifySignedBundleManifest({ ...bundle, expectedPlatform, expectedArch }) : null;
    return { allowed: true, engineChannel: verified?.ok ? verified.engineChannel : "public", reason: null, manifest: verified?.ok ? verified.manifest : null };
  }
  const verified = verifySignedBundleManifest({ ...(bundle ?? {}), expectedPlatform, expectedArch });
  if (!verified.ok) {
    return { allowed: false, engineChannel: "public", reason: verified.reason, manifest: null };
  }
  if (verified.engineChannel !== "internal") {
    return { allowed: false, engineChannel: "public", reason: "public_build_rejects_rust", manifest: verified.manifest };
  }
  return { allowed: true, engineChannel: "internal", reason: null, manifest: verified.manifest };
}

function computeHomeStateHash(home) {
  const root = activationHome(home);
  const hash = createHash("sha256");
  const walk = (dir, prefix) => {
    let entries;
    try { entries = readdirSync(dir, { withFileTypes: true }); }
    catch (error) {
      if (error?.code === "ENOENT") return;
      throw error;
    }
    entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
    for (const entry of entries) {
      if (!prefix && HOME_HASH_EXCLUDED_ROOTS.has(entry.name)) continue;
      const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
      const full = join(dir, entry.name);
      if (entry.isSymbolicLink()) {
        hash.update(`L:${rel}\0`);
      } else if (entry.isDirectory()) {
        hash.update(`D:${rel}\0`);
        walk(full, rel);
      } else if (entry.isFile()) {
        const bytes = readFileSync(full);
        hash.update(`F:${rel}:${bytes.byteLength}:${sha256Buffer(bytes)}\0`);
      }
    }
  };
  walk(root, "");
  return hash.digest("hex");
}

export function readConfigBeforeSnapshot(home) {
  const configPath = join(activationHome(home), "config.json");
  if (!existsSync(configPath)) {
    return { engine: null, sha256: null, present: false };
  }
  const { stat } = assertRegularNonLink(configPath, "config.json");
  if (stat.size > 16 * 1024 * 1024) {
    throw Object.assign(new Error("config.json exceeds preflight size limit"), { code: "ECONFIGSIZE" });
  }
  const bytes = readFileSync(configPath);
  const parsed = JSON.parse(bytes.toString("utf8"));
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw Object.assign(new Error("config.json is not a JSON object"), { code: "ECONFIGFORMAT" });
  }
  const engine = parsed.engine === "ts" || parsed.engine === "rust" ? parsed.engine : null;
  return { engine, sha256: sha256Buffer(bytes), present: true };
}

export function engineSwitchSnapshotDir(home, attempt) {
  return assertNoLinkPath(join(activationHome(home), "backups", `engine-switch-${attempt}`), { allowMissingLeaf: true });
}

function createEngineSwitchSnapshot({ home, attempt }) {
  const root = activationHome(home);
  const dir = engineSwitchSnapshotDir(root, attempt);
  mkdirSync(join(dir, "files"), { recursive: true, mode: 0o700 });
  const entries = [];
  for (const filename of SNAPSHOT_FILES) {
    if (NEVER_SNAPSHOT_FILES.includes(filename)) continue;
    const source = join(root, filename);
    if (!existsSync(source)) {
      entries.push({ filename, present: false, sha256: null, size: 0 });
      continue;
    }
    assertRegularNonLink(source, filename);
    const bytes = readFileSync(source);
    const digest = sha256Buffer(bytes);
    writeAtomic(join(dir, "files", filename), bytes);
    entries.push({ filename, present: true, sha256: digest, size: bytes.byteLength });
  }
  const manifest = { schema: ENGINE_SNAPSHOT_SCHEMA, attempt, createdAt: Date.now(), entries };
  const manifestBytes = Buffer.from(`${JSON.stringify(manifest, null, 2)}\n`, "utf8");
  writeAtomic(join(dir, ENGINE_SNAPSHOT_MANIFEST), manifestBytes);
  const complete = {
    schema: ENGINE_SNAPSHOT_SCHEMA,
    attempt,
    manifestSha256: sha256Buffer(manifestBytes),
    completedAt: Date.now(),
  };
  writeAtomic(join(dir, ENGINE_SNAPSHOT_COMPLETE), Buffer.from(`${JSON.stringify(complete, null, 2)}\n`, "utf8"));
  return { dir, manifest, complete };
}

function verifyEngineSwitchSnapshot({ home, attempt }) {
  const dir = engineSwitchSnapshotDir(home, attempt);
  const manifestPath = join(dir, ENGINE_SNAPSHOT_MANIFEST);
  const completePath = join(dir, ENGINE_SNAPSHOT_COMPLETE);
  if (!existsSync(manifestPath) || !existsSync(completePath)) {
    return { ok: false, reason: "snapshot_incomplete", dir };
  }
  try {
    assertRegularNonLink(manifestPath, ENGINE_SNAPSHOT_MANIFEST);
    assertRegularNonLink(completePath, ENGINE_SNAPSHOT_COMPLETE);
    const manifestBytes = readFileSync(manifestPath);
    const complete = JSON.parse(readFileSync(completePath, "utf8"));
    if (complete?.schema !== ENGINE_SNAPSHOT_SCHEMA || complete.attempt !== attempt) {
      return { ok: false, reason: "snapshot_complete_mismatch", dir };
    }
    if (complete.manifestSha256 !== sha256Buffer(manifestBytes)) {
      return { ok: false, reason: "snapshot_manifest_hash_mismatch", dir };
    }
    const manifest = JSON.parse(manifestBytes.toString("utf8"));
    if (manifest?.schema !== ENGINE_SNAPSHOT_SCHEMA || manifest.attempt !== attempt || !Array.isArray(manifest.entries)) {
      return { ok: false, reason: "snapshot_manifest_invalid", dir };
    }
    for (const entry of manifest.entries) {
      if (NEVER_SNAPSHOT_FILES.includes(entry.filename)) {
        return { ok: false, reason: "snapshot_contains_forbidden_credential", dir };
      }
      if (!entry.present) continue;
      const filePath = join(dir, "files", entry.filename);
      assertRegularNonLink(filePath, entry.filename);
      const bytes = readFileSync(filePath);
      if (bytes.byteLength !== entry.size || sha256Buffer(bytes) !== entry.sha256) {
        return { ok: false, reason: `snapshot_entry_corrupt:${entry.filename}`, dir };
      }
    }
    return { ok: true, reason: null, dir, manifest };
  } catch (error) {
    return { ok: false, reason: error?.code ?? "snapshot_unreadable", dir };
  }
}

function checkHomeLockSupported(home) {
  const leasePath = join(activationHome(home), "home-lease.json");
  if (!existsSync(leasePath)) return null;
  try {
    const raw = JSON.parse(readFileSync(leasePath, "utf8"));
    if (raw?.released !== true && raw?.engineSwitchBlocked === "home-lock-unsupported") {
      return { id: "home-lock-unsupported", kind: "home", message: "OpenCodex cannot lock this home; engine switching is blocked." };
    }
  } catch {
    return null;
  }
  return null;
}

function checkBinaryIntegrity({ targetEngine, binaryPath, expectedSha256, targetPlatform, targetArch, bundleManifest }) {
  if (!binaryPath) {
    return { ok: false, id: "binary-missing", message: "Candidate engine binary path is missing." };
  }
  let safePath;
  try { safePath = assertRegularNonLink(resolve(binaryPath), "candidate binary").path; }
  catch { return { ok: false, id: "binary-unreadable", message: "Candidate engine binary is missing or not a regular file." }; }
  const actualSha = sha256Buffer(readFileSync(safePath));
  if (expectedSha256 && (!SHA256_RE.test(expectedSha256) || actualSha !== expectedSha256)) {
    return { ok: false, id: "binary-sha256-mismatch", message: "Candidate engine binary SHA-256 mismatch." };
  }
  if (targetEngine === "rust") {
    const manifestSha = bundleManifest?.binary?.sha256;
    if (typeof manifestSha !== "string" || !SHA256_RE.test(manifestSha)) {
      return { ok: false, id: "bundle-binary-sha256-missing", message: "Signed bundle manifest must pin candidate binary SHA-256." };
    }
    if (actualSha !== manifestSha) {
      return { ok: false, id: "binary-manifest-sha256-mismatch", message: "Candidate binary SHA-256 does not match signed bundle manifest." };
    }
  } else if (bundleManifest?.binary?.sha256 && actualSha !== bundleManifest.binary.sha256) {
    return { ok: false, id: "binary-manifest-sha256-mismatch", message: "Candidate binary SHA-256 does not match signed bundle manifest." };
  }
  if (bundleManifest?.target && (bundleManifest.target.platform !== targetPlatform || bundleManifest.target.arch !== targetArch)) {
    return { ok: false, id: "binary-target-mismatch", message: "Candidate binary target platform/arch mismatch." };
  }
  return { ok: true, actualSha, path: safePath };
}

function checkJournalBlockers(canonicalHome, allowPlannedAttempt, fsOps) {
  const blockers = [];
  const updateStatus = readActiveUpdateJournalStatus({ home: canonicalHome, fs: fsOps });
  if (updateStatus.active) {
    blockers.push({ id: "active-update-journal", kind: "update", message: `An update journal is active or unusable (${updateStatus.status}).` });
  }
  const existing = readEngineSwitchJournal({ home: canonicalHome, fs: fsOps });
  let heldBuilds = [];
  if (existing.status === "known") {
    heldBuilds = existing.value.heldBuilds ?? [];
    const samePlanned = existing.value.phase === "planned" && allowPlannedAttempt && existing.value.attempt === allowPlannedAttempt;
    if (!samePlanned && !TERMINAL_STATES.has(existing.value.phase)) {
      blockers.push({ id: "active-engine-switch", kind: "journal", message: `Engine switch is already active in phase ${existing.value.phase}.` });
    } else if (existing.value.phase === "recovery-required") {
      blockers.push({ id: "recovery-required", kind: "journal", message: "Previous engine switch requires explicit recovery before switching." });
    }
  } else if (existing.status !== "absent") {
    blockers.push({ id: `engine-switch-journal-${existing.status}`, kind: "journal", message: `Engine switch journal is ${existing.status}.` });
  }
  return { blockers, heldBuilds };
}

function checkStorageCompatibility(canonicalHome, to, targetReads, bundleManifest) {
  const effectiveReads = targetReads
    ?? (bundleManifest?.reads && typeof bundleManifest.reads === "object" && !Array.isArray(bundleManifest.reads)
      ? bundleManifest.reads
      : null);
  const manifestPath = join(canonicalHome, "state-manifest.json");
  if (!effectiveReads) {
    if (to.engine === "rust") {
      return { id: "storage-reads-missing", kind: "storage", message: "Signed bundle manifest must declare readable storage versions for rust." };
    }
    if (!existsSync(manifestPath)) return null;
    try {
      const raw = JSON.parse(readFileSync(manifestPath, "utf8"));
      if (raw?.schema !== 1) {
        return { id: "storage-unknown", kind: "storage", message: `state-manifest.json uses unsupported schema ${String(raw?.schema)}.` };
      }
      if (raw?.stores && typeof raw.stores === "object") {
        for (const [storeId, entry] of Object.entries(raw.stores)) {
          if (!entry || typeof entry !== "object" || typeof entry.format !== "number" || entry.format > 1) {
            return { id: "storage-newer-format", kind: "storage", message: `Store ${storeId} format requires explicit targetReads validation.` };
          }
        }
      }
    } catch {
      return { id: "storage-damaged", kind: "storage", message: "state-manifest.json is damaged." };
    }
    return null;
  }
  const compat = homeCompatibilityRefusal({
    reads: effectiveReads,
    target: `${to.engine}@${to.version}`,
    targetVersion: to.version,
    stateHome: canonicalHome,
  });
  return compat ? { id: `storage-${compat.code}`, kind: "storage", message: compat.reason } : null;
}

function checkAvailableDiskBytes(home, overrideFreeBytes) {
  if (typeof overrideFreeBytes === "number" && Number.isFinite(overrideFreeBytes)) return overrideFreeBytes;
  if (typeof fs.statfsSync !== "function") return null;
  try {
    const stats = fs.statfsSync(activationHome(home));
    return Number(stats.bavail) * Number(stats.bsize);
  } catch {
    return null;
  }
}

function allocatePreflightArtifacts({ canonicalHome, attempt, reserveBytes, fsOps, blockers }) {
  let reserve = null;
  let snapshot = null;
  try {
    reserve = allocateEngineSwitchReserve(canonicalHome, reserveBytes, fsOps);
  } catch (error) {
    blockers.push({ id: error?.code ?? "reserve-allocation-failed", kind: "disk", message: error instanceof Error ? error.message : String(error) });
    return { reserve, snapshot };
  }
  if (!attempt) return { reserve, snapshot };
  const dir = engineSwitchSnapshotDir(canonicalHome, attempt);
  try {
    createEngineSwitchSnapshot({ home: canonicalHome, attempt });
    const verified = verifyEngineSwitchSnapshot({ home: canonicalHome, attempt });
    if (!verified.ok) {
      rmSync(dir, { recursive: true, force: true });
      releaseEngineSwitchReserve(canonicalHome, fsOps);
      blockers.push({ id: verified.reason ?? "snapshot-verification-failed", kind: "snapshot", message: `Snapshot integrity failed: ${verified.reason}.` });
    } else {
      snapshot = verified;
    }
  } catch (error) {
    try { rmSync(dir, { recursive: true, force: true }); } catch { /* ignore cleanup error */ }
    try { releaseEngineSwitchReserve(canonicalHome, fsOps); } catch { /* ignore cleanup error */ }
    blockers.push({ id: error?.code ?? "snapshot-creation-failed", kind: "snapshot", message: error instanceof Error ? error.message : String(error) });
  }
  return { reserve, snapshot };
}

function collectPreflightBlockers({ canonicalHome, allowPlannedAttempt, to, gate, heldBuilds, forceHeld, extraBlockers, binaryPath, targetPlatform, targetArch, targetReads, fsOps }) {
  const { blockers, heldBuilds: existingHeld } = checkJournalBlockers(canonicalHome, allowPlannedAttempt, fsOps);
  const allHeld = [...new Set([...existingHeld, ...heldBuilds])];
  if (!gate.allowed) {
    blockers.push({ id: gate.reason ?? "engine-channel-blocked", kind: "channel", message: `Target engine ${to.engine} is blocked (${gate.reason}).` });
  }
  const lockBlocker = checkHomeLockSupported(canonicalHome);
  if (lockBlocker) blockers.push(lockBlocker);
  for (const extra of extraBlockers) {
    if (extra && typeof extra.id === "string" && typeof extra.message === "string") {
      blockers.push({ id: extra.id, kind: extra.kind ?? "registry", message: extra.message });
    }
  }
  let binaryCheck = { ok: true, actualSha: to.binarySha256 ?? null, path: binaryPath ?? null };
  if (to.engine === "rust" || binaryPath) {
    binaryCheck = checkBinaryIntegrity({
      targetEngine: to.engine, binaryPath, expectedSha256: to.binarySha256,
      targetPlatform, targetArch, bundleManifest: gate.manifest,
    });
    if (!binaryCheck.ok) blockers.push({ id: binaryCheck.id, kind: "binary", message: binaryCheck.message });
  }
  const resolvedTo = binaryCheck.actualSha ? { ...to, binarySha256: binaryCheck.actualSha } : to;
  const matchedHold = !forceHeld ? endpointHoldKeys(resolvedTo).find(key => allHeld.includes(key)) : null;
  if (matchedHold) {
    blockers.push({ id: "build-held", kind: "hold", message: `Candidate build ${matchedHold} is held after a prior rollback.` });
  }
  const storageBlocker = checkStorageCompatibility(canonicalHome, resolvedTo, targetReads, gate.manifest);
  if (storageBlocker) blockers.push(storageBlocker);
  return { blockers, heldBuilds: allHeld, binaryCheck };
}

export function runEngineSwitchPreflight({
  home,
  attempt,
  allowPlannedAttempt,
  from,
  to,
  bundle,
  binaryPath,
  targetReads,
  targetPlatform = process.platform,
  targetArch = process.arch,
  forceHeld = false,
  minDiskBytes = MIN_PREFLIGHT_DISK_BYTES,
  reserveBytes = ENGINE_SWITCH_RESERVE_BYTES,
  availableDiskBytes,
  createArtifacts = true,
  extraBlockers = [],
  fs: fsOps,
} = {}) {
  const canonicalHome = activationHome(home);
  const homeHashBefore = computeHomeStateHash(canonicalHome);
  const gate = evaluateEngineChannelGate({ targetEngine: to.engine, bundle, expectedPlatform: targetPlatform, expectedArch: targetArch });
  const { blockers, heldBuilds, binaryCheck } = collectPreflightBlockers({
    canonicalHome, allowPlannedAttempt, to, gate, heldBuilds: [], forceHeld, extraBlockers,
    binaryPath, targetPlatform, targetArch, targetReads, fsOps,
  });
  let configBefore = null;
  try { configBefore = readConfigBeforeSnapshot(canonicalHome); }
  catch (error) { blockers.push({ id: error?.code ?? "config-unreadable", kind: "storage", message: error instanceof Error ? error.message : String(error) }); }
  const freeBytes = checkAvailableDiskBytes(canonicalHome, availableDiskBytes);
  if (freeBytes !== null && freeBytes < minDiskBytes) {
    blockers.push({ id: "insufficient-disk-space", kind: "disk", message: `Insufficient disk space: ${freeBytes} < ${minDiskBytes}.` });
  }
  const { reserve, snapshot } = blockers.length === 0 && createArtifacts
    ? allocatePreflightArtifacts({ canonicalHome, attempt, reserveBytes, fsOps, blockers })
    : { reserve: null, snapshot: null };
  const homeHashAfter = computeHomeStateHash(canonicalHome);
  if (homeHashBefore !== homeHashAfter) {
    blockers.push({ id: "preflight-mutated-home", kind: "integrity", message: "Preflight violated zero-mutation guarantee." });
  }
  return {
    ok: blockers.length === 0,
    engineChannel: gate.engineChannel,
    from,
    to: binaryCheck.actualSha ? { ...to, binarySha256: binaryCheck.actualSha } : to,
    heldBuilds,
    configBefore,
    freeBytes,
    reserve,
    snapshot,
    homeHashBefore,
    homeHashAfter,
    blockers,
  };
}
