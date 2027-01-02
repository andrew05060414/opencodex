import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { createHash, generateKeyPairSync, randomUUID, sign as cryptoSign } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, renameSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { rollbackEngineSwitch, runEngineSwitch } from "../../src/engine-switch/controller.mjs";
import {
  acquireEngineSwitchLock,
  beginEngineSwitchJournal,
  createEngineSwitchRecord,
  endpointHoldKeys,
  readEngineSwitchJournal,
  transitionEngineSwitchJournal,
  type EngineEndpoint,
  type EngineId,
} from "../../src/engine-switch/journal.mjs";
import { handoffEngineOwnership, readCredentialEngineOwner } from "../../src/engine-switch/ownership";
import {
  engineSwitchSnapshotDir,
  evaluateEngineChannelGate,
  readConfigBeforeSnapshot,
  runEngineSwitchPreflight,
  type SignedBundleInput,
} from "../../src/engine-switch/preflight.mjs";
import { recoverEngineSwitch } from "../../src/engine-switch/recover.mjs";
import { STATE_STORE_FORMATS } from "../../src/state/formats";
import { removeTreeWithRetry } from "../helpers/remove-tree";
import { repoPath } from "../helpers/repo-root";

const DEFAULT_READS: Record<string, [number, number]> = Object.fromEntries(
  STATE_STORE_FORMATS.map(store => [store.id, [store.oldestReadable, store.format] as [number, number]]),
);

function makeValidStateManifest(overrides: Record<string, { format: number; minReader: number; kind: string; rollback: string }> = {}) {
  const stores: Record<string, { format: number; minReader: number; kind: string; rollback: string }> = Object.fromEntries(
    STATE_STORE_FORMATS.map(store => [store.id, { format: store.format, minReader: store.minReader, kind: store.kind, rollback: store.rollback }]),
  );
  Object.assign(stores, overrides);
  return {
    schema: 1,
    homeId: randomUUID(),
    writtenBy: { version: "2.105.0", engine: "ts" },
    rollbackFloor: null,
    stores,
  };
}

let workspace = "";

beforeEach(() => {
  workspace = realpathSync(mkdtempSync(join(tmpdir(), "ocx-engine-switch-k-")));
});

afterEach(() => {
  removeTreeWithRetry(workspace);
});

function sha256(bytes: Uint8Array | string): string {
  return createHash("sha256").update(bytes).digest("hex");
}

function makeSignedBundle(options: {
  engineChannel: "internal" | "public";
  binarySha256?: string;
  platform?: string;
  arch?: string;
  omitTarget?: boolean;
  omitBinary?: boolean;
  omitReads?: boolean;
  tamperSignature?: boolean;
}): SignedBundleInput {
  const { publicKey, privateKey } = generateKeyPairSync("ed25519");
  const manifest: Record<string, unknown> = {
    schema: "ocx.engine.bundle/1",
    engineChannel: options.engineChannel,
  };
  if (!options.omitTarget) {
    manifest.target = { platform: options.platform ?? process.platform, arch: options.arch ?? process.arch };
  }
  if (!options.omitBinary && options.binarySha256) {
    manifest.binary = { sha256: options.binarySha256 };
  }
  if (!options.omitReads) {
    manifest.reads = DEFAULT_READS;
  }
  const manifestBytes = Buffer.from(JSON.stringify(manifest), "utf8");
  const sig = cryptoSign(null, manifestBytes, privateKey);
  if (options.tamperSignature) sig[0] = sig[0]! ^ 0xff;
  return {
    manifestBytes,
    signatureBase64: sig.toString("base64"),
    publicKeyPem: publicKey.export({ type: "spki", format: "pem" }).toString(),
  };
}

interface HomeFixture {
  home: string;
  binaryPath: string;
  binarySha256: string;
  bundle: SignedBundleInput;
  credentialFiles: Record<string, string>;
}

function seedHome(name: string, initialEngine: EngineId | null = "ts"): HomeFixture {
  const home = join(workspace, name);
  mkdirSync(home, { recursive: true });
  const config: Record<string, unknown> = { port: 10100, userCustomField: "keep-me" };
  if (initialEngine !== null) config.engine = initialEngine;
  writeFileSync(join(home, "config.json"), `${JSON.stringify(config, null, 2)}\n`);
  writeFileSync(join(home, "state-manifest.json"), JSON.stringify(makeValidStateManifest()));
  const credentialFiles: Record<string, string> = {
    "auth.json": JSON.stringify({ openai: { access_token: "live-rotated-token-v1" } }),
    "codex-accounts.json": JSON.stringify({ accounts: [{ id: "acct-1", token: "live-codex-token-v1" }] }),
    "usage.jsonl": "{\"ts\":1700000000,\"tokens\":42}\n",
    "spend-ledger.jsonl": "{\"ts\":1700000000,\"usd\":0.15}\n",
  };
  for (const [file, content] of Object.entries(credentialFiles)) {
    writeFileSync(join(home, file), content);
  }
  const binaryPath = join(workspace, `${name}-candidate.bin`);
  const binaryContent = Buffer.from(`candidate-binary-${name}`);
  writeFileSync(binaryPath, binaryContent);
  const binarySha256 = sha256(binaryContent);
  const bundle = makeSignedBundle({ engineChannel: "internal", binarySha256 });
  return { home, binaryPath, binarySha256, bundle, credentialFiles };
}

function snapshotCredentialHashes(home: string, files: Record<string, string>): Record<string, string> {
  return Object.fromEntries(Object.keys(files).map(file => [file, sha256(readFileSync(join(home, file)))]));
}

interface SimulatedCluster {
  running: Set<EngineId>;
  maxConcurrent: number;
  healthOverride: Partial<Record<EngineId, boolean>>;
  startFail: Partial<Record<EngineId, boolean>>;
}

function makeCluster(initialRunning: EngineId): SimulatedCluster {
  return { running: new Set<EngineId>([initialRunning]), maxConcurrent: 1, healthOverride: {}, startFail: {} };
}

function makeClusterOps(cluster: SimulatedCluster, faultAt?: string) {
  const crash = new Error(`INJECTED_CRASH_${faultAt ?? ""}`);
  let crashed = false;
  return {
    crash,
    ops: {
      drain: async () => ({ ok: true }),
      stopEngine: async (ep: EngineEndpoint) => {
        cluster.running.delete(ep.engine);
        return { ok: true };
      },
      resumeEngine: async (ep: EngineEndpoint) => {
        cluster.running.add(ep.engine);
        cluster.maxConcurrent = Math.max(cluster.maxConcurrent, cluster.running.size);
        return { ok: true };
      },
      startEngine: async (ep: EngineEndpoint) => {
        if (cluster.startFail[ep.engine]) return { ok: false, code: "start_failed" };
        cluster.running.add(ep.engine);
        cluster.maxConcurrent = Math.max(cluster.maxConcurrent, cluster.running.size);
        return { ok: true };
      },
      probeProbation: async (ep: EngineEndpoint) => {
        const ok = cluster.running.has(ep.engine) && cluster.healthOverride[ep.engine] !== false;
        return { ok };
      },
      probeHealth: async (ep: EngineEndpoint) => {
        const ok = cluster.running.has(ep.engine) && cluster.healthOverride[ep.engine] !== false;
        return { ok };
      },
      readCredentialOwner: home => readCredentialEngineOwner(home),
      handoffOwnership: async (args: {
        home: string;
        targetEngine: EngineId;
        attempt: string;
        direction: "forward" | "rollback";
        onAfterEpochBump?: (epoch: number) => void | Promise<void>;
      }) => {
        const res = await handoffEngineOwnership({
          home: args.home,
          targetEngine: args.targetEngine,
          attempt: args.attempt,
          direction: args.direction,
          onAfterEpochBump: async epoch => {
            if (faultAt === "K-09" && args.direction === "forward" && !crashed) {
              crashed = true;
              throw crash;
            }
            await args.onAfterEpochBump?.(epoch);
          },
        });
        return { ok: res.ok, code: res.code ?? undefined, writerEpoch: res.writerEpoch };
      },
      faultHook: async (point: string) => {
        if (faultAt && point === faultAt && !crashed) {
          crashed = true;
          throw crash;
        }
      },
    },
  };
}

describe("engine-switch journal, preflight, and ownership contracts", () => {
  test("enforces state transitions, CAS revisions, limits, unknown schema fail-closed, and update mutual exclusion", async () => {
    const fixture = seedHome("journal-rules", "ts");
    const from: EngineEndpoint = { engine: "ts", version: "2.105.0", buildSha: "aaaa111" };
    const to: EngineEndpoint = { engine: "rust", version: "2.105.0", buildSha: "bbbb222", binarySha256: fixture.binarySha256 };
    const configBefore = readConfigBeforeSnapshot(fixture.home);

    const lock = acquireEngineSwitchLock({ home: fixture.home });
    try {
      const attempt = randomUUID();
      const rec = createEngineSwitchRecord({ attempt, from, to, configBefore });
      const started = beginEngineSwitchJournal({ home: fixture.home, record: rec, lock });
      expect(started.phase).toBe("planned");
      expect(started.revision).toBe(0);

      expect(() =>
        transitionEngineSwitchJournal({ home: fixture.home, expectedAttempt: attempt, expectedRevision: 0, nextPhase: "starting", lock }),
      ).toThrow(/illegal engine-switch transition/);

      const checked = transitionEngineSwitchJournal({ home: fixture.home, expectedAttempt: attempt, expectedRevision: 0, nextPhase: "checked", lock });
      expect(checked.revision).toBe(1);

      expect(() =>
        transitionEngineSwitchJournal({ home: fixture.home, expectedAttempt: attempt, expectedRevision: 0, nextPhase: "draining", lock }),
      ).toThrow(/CAS mismatch/);

      expect(() =>
        transitionEngineSwitchJournal({
          home: fixture.home, expectedAttempt: attempt, expectedRevision: 1, nextPhase: "draining",
          patch: { candidateStarts: 2 }, lock,
        }),
      ).toThrow(/candidateStarts/);

      transitionEngineSwitchJournal({ home: fixture.home, expectedAttempt: attempt, expectedRevision: 1, nextPhase: "cancelled", lock });
    } finally {
      lock.release();
    }

    const updateDir = join(fixture.home, "update");
    mkdirSync(updateDir, { recursive: true });
    writeFileSync(join(updateDir, "journal.json"), JSON.stringify({
      schema: 1, kind: "update", attempt: randomUUID(), revision: 0, phase: "activating",
      scopeRoot: fixture.home, home: fixture.home, from: { version: "2.105.0" }, to: { version: "2.106.0", root: fixture.home, identity: "sha" },
    }));
    const lock2 = acquireEngineSwitchLock({ home: fixture.home });
    try {
      const rec2 = createEngineSwitchRecord({ from, to, configBefore });
      expect(() => beginEngineSwitchJournal({ home: fixture.home, record: rec2, lock: lock2 })).toThrow(/concurrent update journal/);
    } finally {
      lock2.release();
    }

    const unknownPath = join(updateDir, "engine-switch.json");
    const unknownBytes = JSON.stringify({ schema: 99, kind: "engine", futureField: true });
    writeFileSync(unknownPath, unknownBytes);
    expect(readEngineSwitchJournal({ home: fixture.home }).status).toBe("unknown");
    const recoveredUnknown = await recoverEngineSwitch({ home: fixture.home });
    expect(recoveredUnknown.ok).toBe(false);
    expect(recoveredUnknown.action).toBe("fail-closed");
    expect(readFileSync(unknownPath, "utf8")).toBe(unknownBytes);

    writeFileSync(unknownPath, "{\"schema\":1,\"kind\":\"engine\"");
    expect(readEngineSwitchJournal({ home: fixture.home }).status).toBe("malformed");
    const recoveredTruncated = await recoverEngineSwitch({ home: fixture.home });
    expect(recoveredTruncated.ok).toBe(false);
    expect(recoveredTruncated.action).toBe("fail-closed");
  });

  test("preflight enforces channel gate, blockers, binary sha, storage compat, disk space, and zero-mutation", () => {
    const fixture = seedHome("preflight-gates", "ts");
    const from: EngineEndpoint = { engine: "ts", version: "2.105.0" };
    const to: EngineEndpoint = { engine: "rust", version: "2.105.0", buildSha: "deadbeef", binarySha256: fixture.binarySha256 };

    const publicBundle = makeSignedBundle({ engineChannel: "public", binarySha256: fixture.binarySha256 });
    expect(evaluateEngineChannelGate({ targetEngine: "rust", bundle: publicBundle }).allowed).toBe(false);
    expect(evaluateEngineChannelGate({ targetEngine: "rust" }).allowed).toBe(false);
    expect(evaluateEngineChannelGate({ targetEngine: "ts" }).allowed).toBe(true);

    const tamperedBundle = makeSignedBundle({ engineChannel: "internal", binarySha256: fixture.binarySha256, tamperSignature: true });
    const badSig = runEngineSwitchPreflight({
      home: fixture.home, attempt: randomUUID(), from, to, bundle: tamperedBundle, binaryPath: fixture.binaryPath,
    });
    expect(badSig.ok).toBe(false);
    expect(badSig.blockers.some(b => b.id === "invalid_bundle_signature")).toBe(true);
    expect(badSig.homeHashBefore).toBe(badSig.homeHashAfter);

    const noTarget = evaluateEngineChannelGate({
      targetEngine: "rust",
      bundle: makeSignedBundle({ engineChannel: "internal", binarySha256: fixture.binarySha256, omitTarget: true }),
    });
    expect(noTarget.allowed).toBe(false);
    expect(noTarget.reason).toBe("bundle_target_missing");

    const noBinaryPin = evaluateEngineChannelGate({
      targetEngine: "rust",
      bundle: makeSignedBundle({ engineChannel: "internal", omitBinary: true }),
    });
    expect(noBinaryPin.allowed).toBe(false);
    expect(noBinaryPin.reason).toBe("bundle_binary_sha256_missing");

    const noReads = runEngineSwitchPreflight({
      home: fixture.home, attempt: randomUUID(), from, to,
      bundle: makeSignedBundle({ engineChannel: "internal", binarySha256: fixture.binarySha256, omitReads: true }),
      binaryPath: fixture.binaryPath,
    });
    expect(noReads.ok).toBe(false);
    expect(noReads.blockers.some(b => b.id === "storage-reads-missing")).toBe(true);

    writeFileSync(join(fixture.home, "state-manifest.json"), JSON.stringify(makeValidStateManifest({
      "responses-state": { format: 99, minReader: 99, kind: "authoritative", rollback: "keep" },
    })));
    const newerStore = runEngineSwitchPreflight({
      home: fixture.home, attempt: randomUUID(), from, to, bundle: fixture.bundle, binaryPath: fixture.binaryPath,
    });
    expect(newerStore.ok).toBe(false);
    expect(newerStore.blockers.some(b => b.id.startsWith("storage-"))).toBe(true);
    writeFileSync(join(fixture.home, "state-manifest.json"), JSON.stringify(makeValidStateManifest()));

    const badSha = runEngineSwitchPreflight({
      home: fixture.home, attempt: randomUUID(), from, to: { ...to, binarySha256: "0".repeat(64) },
      bundle: fixture.bundle, binaryPath: fixture.binaryPath,
    });
    expect(badSha.ok).toBe(false);
    expect(badSha.blockers.some(b => b.id === "binary-sha256-mismatch")).toBe(true);

    const lowDisk = runEngineSwitchPreflight({
      home: fixture.home, attempt: randomUUID(), from, to, bundle: fixture.bundle, binaryPath: fixture.binaryPath,
      availableDiskBytes: 1024, extraBlockers: [{ id: "u19-provider-blocker", kind: "provider", message: "blocked" }],
    });
    expect(lowDisk.ok).toBe(false);
    expect(lowDisk.blockers.some(b => b.id === "insufficient-disk-space")).toBe(true);
    expect(lowDisk.blockers.some(b => b.id === "u19-provider-blocker")).toBe(true);

    writeFileSync(join(fixture.home, "state-manifest.json"), JSON.stringify({ schema: 99, stores: {} }));
    const newerStorage = runEngineSwitchPreflight({
      home: fixture.home, attempt: randomUUID(), from, to, bundle: fixture.bundle, binaryPath: fixture.binaryPath,
    });
    expect(newerStorage.ok).toBe(false);
    expect(newerStorage.blockers.some(b => b.id === "storage-unknown")).toBe(true);

    writeFileSync(join(fixture.home, "state-manifest.json"), JSON.stringify(makeValidStateManifest()));
    const attempt = randomUUID();
    const okPreflight = runEngineSwitchPreflight({
      home: fixture.home, attempt, from, to, bundle: fixture.bundle, binaryPath: fixture.binaryPath,
    });
    expect(okPreflight.ok).toBe(true);
    expect(okPreflight.homeHashBefore).toBe(okPreflight.homeHashAfter);
    const snapFilesDir = join(engineSwitchSnapshotDir(fixture.home, attempt), "files");
    expect(existsSync(join(snapFilesDir, "config.json"))).toBe(true);
    expect(existsSync(join(snapFilesDir, "auth.json"))).toBe(false);
    expect(existsSync(join(snapFilesDir, "codex-accounts.json"))).toBe(false);
    expect(existsSync(join(snapFilesDir, "usage.jsonl"))).toBe(false);
    expect(existsSync(join(snapFilesDir, "spend-ledger.jsonl"))).toBe(false);
  });

  test("ownership handoff advances writerEpoch, updates credential-engine.sqlite idempotently, and aborts on rotated WAL", async () => {
    const fixture = seedHome("ownership-wal", "ts");
    const attempt1 = randomUUID();
    const first = await handoffEngineOwnership({ home: fixture.home, targetEngine: "rust", attempt: attempt1 });
    expect(first.ok).toBe(true);
    expect(first.idempotent).toBe(false);
    expect(first.ownerEngine).toBe("rust");
    expect(first.writerEpoch).toBeGreaterThan(0);

    const retry = await handoffEngineOwnership({ home: fixture.home, targetEngine: "rust", attempt: attempt1 });
    expect(retry.ok).toBe(true);
    expect(retry.idempotent).toBe(true);
    expect(retry.writerEpoch).toBe(first.writerEpoch);
    expect(readCredentialEngineOwner(fixture.home)?.ownerEngine).toBe("rust");

    const walDir = join(fixture.home, "credential-wal");
    mkdirSync(walDir, { recursive: true });
    const grant = "a".repeat(64);
    writeFileSync(join(walDir, `${grant}.json`), JSON.stringify({
      v: 1,
      state: "rotated",
      attempt: randomUUID(),
      engine: "rust",
      epoch: first.writerEpoch,
      issuer: "openai",
      baseGrant: grant,
      startedAt: Date.now(),
      targets: [],
      next: { refresh: "rotated-refresh-token", access: "rotated-access-token", expires: Date.now() + 60_000, partial: false },
    }));

    const blocked = await handoffEngineOwnership({ home: fixture.home, targetEngine: "ts", attempt: randomUUID() });
    expect(blocked.ok).toBe(false);
    expect(blocked.rollbackRequired).toBe(true);
    expect(blocked.code).toBe("credential_wal_rotated_pending");
    expect(blocked.rotatedWalCount).toBe(1);
    expect(readCredentialEngineOwner(fixture.home)?.ownerEngine).toBe("rust");
  });

  test("handoff releases home-lease cleanly for child server, WAL abort rolls back cleanly, and heldBuilds resists buildSha evasion", async () => {
    const f1 = seedHome("lease-child-start", "ts");
    const handoff = await handoffEngineOwnership({ home: f1.home, targetEngine: "rust", attempt: randomUUID() });
    expect(handoff.ok).toBe(true);
    expect(existsSync(join(f1.home, "home-lease.json"))).toBe(false);
    const childCheck = execFileSync(process.execPath, [
      "-e",
      `import { acquireHomeLease } from ${JSON.stringify(repoPath("src/runtime/home-lease.ts"))};
       const lease = acquireHomeLease({ configDir: ${JSON.stringify(f1.home)}, role: "server", waitMs: 200 });
       console.log(JSON.stringify({ epoch: lease.writerEpoch }));
       lease.release();`,
    ], { encoding: "utf8" }).trim();
    expect(JSON.parse(childCheck).epoch).toBeGreaterThan(handoff.writerEpoch!);

    const f2 = seedHome("wal-rollback", "ts");
    const walDir = join(f2.home, "credential-wal");
    mkdirSync(walDir, { recursive: true });
    const grant = "b".repeat(64);
    writeFileSync(join(walDir, `${grant}.json`), JSON.stringify({
      v: 1, state: "rotated", attempt: randomUUID(), engine: "ts", epoch: 1, issuer: "openai",
      baseGrant: grant, startedAt: Date.now(), targets: [],
      next: { refresh: "rot-ref", access: "rot-acc", expires: Date.now() + 60_000, partial: false },
    }));
    const cluster2 = makeCluster("ts");
    const { ops: ops2 } = makeClusterOps(cluster2);
    const res2 = await runEngineSwitch({
      home: f2.home,
      from: { engine: "ts", version: "2.105.0" },
      to: { engine: "rust", version: "2.105.0", binarySha256: f2.binarySha256 },
      bundle: f2.bundle,
      binaryPath: f2.binaryPath,
      ops: ops2,
    });
    expect(res2.outcome).toBe("rolled-back");
    expect(cluster2.running.has("ts")).toBe(true);

    const f3 = seedHome("held-evasion", "ts");
    const cluster3 = makeCluster("ts");
    cluster3.healthOverride.rust = false;
    const { ops: ops3 } = makeClusterOps(cluster3);
    const failed = await runEngineSwitch({
      home: f3.home,
      from: { engine: "ts", version: "2.105.0" },
      to: { engine: "rust", version: "2.105.0" },
      bundle: f3.bundle,
      binaryPath: f3.binaryPath,
      ops: ops3,
    });
    expect(failed.outcome).toBe("rolled-back");
    const retryNoSha = runEngineSwitchPreflight({
      home: f3.home, attempt: randomUUID(),
      from: { engine: "ts", version: "2.105.0" },
      to: { engine: "rust", version: "2.105.0" },
      bundle: f3.bundle, binaryPath: f3.binaryPath, createArtifacts: false,
    });
    expect(retryNoSha.ok).toBe(false);
    expect(retryNoSha.blockers.some(b => b.id === "build-held")).toBe(true);
    const retryFakeBuildSha = runEngineSwitchPreflight({
      home: f3.home, attempt: randomUUID(),
      from: { engine: "ts", version: "2.105.0" },
      to: { engine: "rust", version: "2.105.0", buildSha: "fffffff" },
      bundle: f3.bundle, binaryPath: f3.binaryPath, createArtifacts: false,
    });
    expect(retryFakeBuildSha.ok).toBe(false);
    expect(retryFakeBuildSha.blockers.some(b => b.id === "build-held")).toBe(true);
  });

  test("K-20 recovery succeeds when from server already holds home-lease in a separate process", async () => {
    const f = seedHome("k20-live-lease", "ts");
    const cluster = makeCluster("ts");
    cluster.healthOverride.rust = false;
    const { ops, crash } = makeClusterOps(cluster, "K-20");
    await expect(runEngineSwitch({
      home: f.home,
      from: { engine: "ts", version: "2.105.0" },
      to: { engine: "rust", version: "2.105.0", binarySha256: f.binarySha256 },
      bundle: f.bundle,
      binaryPath: f.binaryPath,
      ops,
    })).rejects.toThrow(crash.message);

    const holder = Bun.spawn([
      process.execPath,
      "-e",
      `import { acquireHomeLease } from ${JSON.stringify(repoPath("src/runtime/home-lease.ts"))};
       const lease = acquireHomeLease({ configDir: ${JSON.stringify(f.home)}, role: "server", waitMs: 500 });
       console.log("HELD");
       setTimeout(() => { lease.release(); process.exit(0); }, 5000);`,
    ], { stdout: "pipe", stderr: "pipe" });
    try {
      const reader = holder.stdout.getReader();
      const firstChunk = await reader.read();
      expect(new TextDecoder().decode(firstChunk.value)).toContain("HELD");
      const { ops: recOps } = makeClusterOps(cluster);
      const recovered = await recoverEngineSwitch({ home: f.home, ops: recOps });
      expect(recovered.ok).toBe(true);
      expect(recovered.action).toBe("rolled-back");
    } finally {
      holder.kill();
      await holder.exited;
    }
  });
});

describe("engine-switch all 23 kill-points (K-01..K-23) in both directions", () => {
  const directions: Array<{ label: string; fromEngine: EngineId; toEngine: EngineId }> = [
    { label: "ts -> rust", fromEngine: "ts", toEngine: "rust" },
    { label: "rust -> ts", fromEngine: "rust", toEngine: "ts" },
  ];

  const killPoints = [
    "K-01", "K-02", "K-03", "K-04", "K-05", "K-06", "K-07", "K-08", "K-09", "K-10", "K-11",
    "K-12", "K-13", "K-14", "K-15", "K-16", "K-17", "K-18", "K-19", "K-20", "K-21", "K-22", "K-23",
  ] as const;

  for (const dir of directions) {
    test(`recovers cleanly and idempotently across K-01..K-23 for ${dir.label}`, async () => {
      for (const kp of killPoints) {
        const fixture = seedHome(`kp-${dir.fromEngine}-${dir.toEngine}-${kp}`, dir.fromEngine);
        const credsBefore = snapshotCredentialHashes(fixture.home, fixture.credentialFiles);
        const from: EngineEndpoint = { engine: dir.fromEngine, version: "2.105.0", buildSha: "1111aaa" };
        const to: EngineEndpoint = {
          engine: dir.toEngine,
          version: "2.105.0",
          buildSha: "2222bbb",
          ...(dir.toEngine === "rust" ? { binarySha256: fixture.binarySha256 } : {}),
        };
        const cluster = makeCluster(dir.fromEngine);

        if (kp === "K-23") {
          let injectedEnospc = false;
          const fsOps = {
            renameSync: (src: string, dst: string) => {
              if (!injectedEnospc && dst.endsWith("engine-switch.json") && existsSync(join(fixture.home, "update", "engine-switch.reserve"))) {
                injectedEnospc = true;
                throw Object.assign(new Error("no space left on device"), { code: "ENOSPC" });
              }
              return renameSync(src, dst);
            },
          };
          const { ops } = makeClusterOps(cluster);
          const res = await runEngineSwitch({
            home: fixture.home, from, to, bundle: fixture.bundle, binaryPath: fixture.binaryPath, ops, fs: fsOps,
          });
          expect(injectedEnospc).toBe(true);
          expect(res.ok).toBe(true);
          expect(res.outcome).toBe("committed");
          expect(existsSync(join(fixture.home, "update", "engine-switch.reserve"))).toBe(false);
          expect(snapshotCredentialHashes(fixture.home, fixture.credentialFiles)).toEqual(credsBefore);
          continue;
        }

        if (kp === "K-21") {
          cluster.healthOverride[dir.toEngine] = false;
          cluster.startFail[dir.fromEngine] = true;
          const { ops } = makeClusterOps(cluster);
          const res = await runEngineSwitch({
            home: fixture.home, from, to, bundle: fixture.bundle, binaryPath: fixture.binaryPath, ops,
          });
          expect(res.ok).toBe(false);
          expect(res.outcome).toBe("recovery-required");
          expect(res.record?.launch).toBe("none");
          const second = await recoverEngineSwitch({ home: fixture.home, ops });
          expect(second.ok).toBe(false);
          expect(second.action).toBe("recovery-required");
          expect(second.idempotent).toBe(true);
          expect(snapshotCredentialHashes(fixture.home, fixture.credentialFiles)).toEqual(credsBefore);
          continue;
        }

        if (kp === "K-18" || kp === "K-19" || kp === "K-20") {
          cluster.healthOverride[dir.toEngine] = false;
        }

        const injectInSwitch = kp === "K-22" ? "K-12" : kp;
        const { ops, crash } = makeClusterOps(cluster, injectInSwitch);
        await expect(
          runEngineSwitch({
            home: fixture.home, from, to, bundle: fixture.bundle, binaryPath: fixture.binaryPath,
            targetReads: DEFAULT_READS, ops,
          }),
        ).rejects.toThrow(crash.message);

        writeFileSync(join(fixture.home, "auth.json"), JSON.stringify({ openai: { access_token: `rotated-during-${kp}` } }));
        const credsAfterMutation = snapshotCredentialHashes(fixture.home, fixture.credentialFiles);

        const cfg = JSON.parse(readFileSync(join(fixture.home, "config.json"), "utf8")) as Record<string, unknown>;
        cfg.userAddedDuringSwitch = `edit-${kp}`;
        writeFileSync(join(fixture.home, "config.json"), `${JSON.stringify(cfg, null, 2)}\n`);

        const { ops: recoveryOps } = makeClusterOps(cluster);
        if (kp === "K-22") {
          let failedMidRecover = false;
          await expect(
            recoverEngineSwitch({
              home: fixture.home,
              ops: {
                ...recoveryOps,
                faultHook: async point => {
                  if (point === "rollback_before_start_from" && !failedMidRecover) {
                    failedMidRecover = true;
                    throw new Error("INJECTED_K22_MID_RECOVERY");
                  }
                },
              },
            }),
          ).rejects.toThrow("INJECTED_K22_MID_RECOVERY");
          expect(failedMidRecover).toBe(true);
        }

        const rec1 = await recoverEngineSwitch({ home: fixture.home, ops: recoveryOps });
        expect(rec1.ok, `${dir.label} ${kp}: ${rec1.reason}`).toBe(true);

        const journalAfterFirst = readEngineSwitchJournal({ home: fixture.home });
        const configAfterFirst = JSON.parse(readFileSync(join(fixture.home, "config.json"), "utf8")) as Record<string, unknown>;
        expect(configAfterFirst.userAddedDuringSwitch).toBe(`edit-${kp}`);
        expect(configAfterFirst.userCustomField).toBe("keep-me");
        expect(cluster.running.size).toBe(1);
        expect(cluster.maxConcurrent).toBe(1);
        expect(snapshotCredentialHashes(fixture.home, fixture.credentialFiles)).toEqual(credsAfterMutation);

        if (kp === "K-01") {
          expect(rec1.action).toBe("noop");
          expect(configAfterFirst.engine).toBe(dir.fromEngine);
        } else if (["K-02", "K-03", "K-04", "K-05", "K-06", "K-07"].includes(kp)) {
          expect(rec1.action).toBe("cancelled");
          expect(configAfterFirst.engine).toBe(dir.fromEngine);
          expect(cluster.running.has(dir.fromEngine)).toBe(true);
        } else if (kp === "K-15" || kp === "K-16") {
          expect(rec1.action).toBe("committed");
          expect(configAfterFirst.engine).toBe(dir.toEngine);
          expect(cluster.running.has(dir.toEngine)).toBe(true);
        } else if (kp === "K-17") {
          expect(rec1.action).toBe("noop");
          expect(configAfterFirst.engine).toBe(dir.toEngine);
          expect(existsSync(join(fixture.home, "update", "engine-switch.reserve"))).toBe(false);
        } else {
          expect(rec1.action).toBe("rolled-back");
          expect(configAfterFirst.engine).toBe(dir.fromEngine);
          expect(cluster.running.has(dir.fromEngine)).toBe(true);
          const ownerAfter = readCredentialEngineOwner(fixture.home);
          if (kp !== "K-08" && kp !== "K-09") {
            expect(ownerAfter?.ownerEngine).toBe(dir.fromEngine);
          } else if (ownerAfter) {
            expect(ownerAfter.ownerEngine).toBe(dir.fromEngine);
          }
          if (["K-11", "K-12", "K-13", "K-14", "K-18", "K-19", "K-20", "K-22"].includes(kp)) {
            const expectedHolds = endpointHoldKeys(to);
            expect(journalAfterFirst.status).toBe("known");
            if (journalAfterFirst.status === "known" && expectedHolds.length > 0) {
              expect(expectedHolds.some(h => journalAfterFirst.value.heldBuilds.includes(h))).toBe(true);
            }
          }
        }

        const rec2 = await recoverEngineSwitch({ home: fixture.home, ops: recoveryOps });
        expect(rec2.ok).toBe(true);
        expect(rec2.idempotent).toBe(true);
        expect(rec2.action).toBe("noop");
        const journalAfterSecond = readEngineSwitchJournal({ home: fixture.home });
        expect(journalAfterSecond.status).toBe(journalAfterFirst.status);
        if (journalAfterFirst.status === "known" && journalAfterSecond.status === "known") {
          expect(journalAfterSecond.value).toEqual(journalAfterFirst.value);
        }
        expect(snapshotCredentialHashes(fixture.home, fixture.credentialFiles)).toEqual(credsAfterMutation);
      }
    });
  }

  test("explicit rollback switches back to ts and preserves credentials and user config edits", async () => {
    const fixture = seedHome("explicit-rollback", "ts");
    const cluster = makeCluster("ts");
    const { ops } = makeClusterOps(cluster);
    const from: EngineEndpoint = { engine: "ts", version: "2.105.0", buildSha: "aaa1111" };
    const to: EngineEndpoint = { engine: "rust", version: "2.105.0", buildSha: "bbb2222", binarySha256: fixture.binarySha256 };

    const switched = await runEngineSwitch({
      home: fixture.home, from, to, bundle: fixture.bundle, binaryPath: fixture.binaryPath, ops,
    });
    expect(switched.ok).toBe(true);
    expect(switched.outcome).toBe("committed");
    expect(readCredentialEngineOwner(fixture.home)?.ownerEngine).toBe("rust");
    expect(switched.record?.ownerEpochAfter).toBeGreaterThan(0);

    writeFileSync(join(fixture.home, "auth.json"), JSON.stringify({ openai: { access_token: "post-switch-rotated-token" } }));
    const postCreds = snapshotCredentialHashes(fixture.home, fixture.credentialFiles);

    const rolled = await rollbackEngineSwitch({
      home: fixture.home, currentVersion: "2.105.0", targetReads: DEFAULT_READS, ops,
    });
    expect(rolled.ok).toBe(true);
    expect(rolled.outcome).toBe("committed");
    expect(rolled.record?.to.engine).toBe("ts");
    expect(readCredentialEngineOwner(fixture.home)?.ownerEngine).toBe("ts");
    expect(snapshotCredentialHashes(fixture.home, fixture.credentialFiles)).toEqual(postCreds);
  });

  test("pure Node 18+ ESM compatibility for all src/engine-switch/*.mjs modules", () => {
    const script = [
      "Promise.all([",
      `  import(${JSON.stringify(repoPath("src/engine-switch/journal.mjs"))}),`,
      `  import(${JSON.stringify(repoPath("src/engine-switch/preflight.mjs"))}),`,
      `  import(${JSON.stringify(repoPath("src/engine-switch/recover.mjs"))}),`,
      `  import(${JSON.stringify(repoPath("src/engine-switch/controller.mjs"))}),`,
      "]).then(mods => console.log(JSON.stringify(mods.map(m => Object.keys(m).length))));",
    ].join("\n");
    const out = execFileSync("node", ["-e", script], { encoding: "utf8" }).trim();
    const counts = JSON.parse(out) as number[];
    expect(counts).toHaveLength(4);
    expect(counts.every(c => c > 0)).toBe(true);
  });
});
