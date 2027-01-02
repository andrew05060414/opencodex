import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import {
  analyzeSoakRun,
  loadDefaultThresholds,
  type CorrectnessRecord,
  type CriterionId,
  type EngineName,
  type LatencyRecord,
  type OverallVerdict,
  type RunOrder,
  type SampleRecord,
  type ShadowReplayCell,
  type SoakPairInput,
  type SoakRunAnalysis,
  type SoakRunInput,
  type SoakThresholds,
} from "./analyze";
import {
  createSeededPrng,
  loadDefaultSoakPlan,
  type SegmentPhase,
  type SidecarMode,
  type SoakBuildInfo,
  type SoakSegmentId,
  type SoakWorkloadPlan,
} from "./workload-plan";

export const SEEDED_FAULT_IDS = [
  "slow_memory_leak",
  "post_burst_unfreed_buffer",
  "orphaned_grandchild_pgrp",
  "unclosed_idle_fd_leak",
  "slow_relay_latency",
  "usage_and_dispatch_corruption",
  "sampler_halt_gap",
] as const;

export type SeededFaultId = (typeof SEEDED_FAULT_IDS)[number];

export interface SeededFaultExpectation {
  faultId: SeededFaultId;
  expectedOverallVerdict: OverallVerdict;
  expectedFailedCriteria: CriterionId[];
  expectInvalidated: boolean;
}

export interface SeededFaultVerificationOutcome {
  faultId: SeededFaultId;
  detected: boolean;
  actualOverallVerdict: OverallVerdict;
  actualFailedCriteria: CriterionId[];
  invalidated: boolean;
  analysis: SoakRunAnalysis;
}

export interface ReleaseExclusionFinding {
  file: string;
  rule: string;
  detail: string;
}

export interface ReleaseExclusionAuditReport {
  clean: boolean;
  checkedFiles: string[];
  findings: ReleaseExclusionFinding[];
}

export const SEEDED_FAULT_EXPECTATIONS: Record<SeededFaultId, SeededFaultExpectation> = {
  slow_memory_leak: {
    faultId: "slow_memory_leak",
    expectedOverallVerdict: "fail",
    expectedFailedCriteria: ["T-04"],
    expectInvalidated: false,
  },
  post_burst_unfreed_buffer: {
    faultId: "post_burst_unfreed_buffer",
    expectedOverallVerdict: "fail",
    expectedFailedCriteria: ["T-05"],
    expectInvalidated: false,
  },
  orphaned_grandchild_pgrp: {
    faultId: "orphaned_grandchild_pgrp",
    expectedOverallVerdict: "fail",
    expectedFailedCriteria: ["T-01"],
    expectInvalidated: false,
  },
  unclosed_idle_fd_leak: {
    faultId: "unclosed_idle_fd_leak",
    expectedOverallVerdict: "fail",
    expectedFailedCriteria: ["T-06"],
    expectInvalidated: false,
  },
  slow_relay_latency: {
    faultId: "slow_relay_latency",
    expectedOverallVerdict: "fail",
    expectedFailedCriteria: ["T-07", "T-08"],
    expectInvalidated: false,
  },
  usage_and_dispatch_corruption: {
    faultId: "usage_and_dispatch_corruption",
    expectedOverallVerdict: "fail",
    expectedFailedCriteria: ["T-09"],
    expectInvalidated: false,
  },
  sampler_halt_gap: {
    faultId: "sampler_halt_gap",
    expectedOverallVerdict: "INVALID",
    expectedFailedCriteria: [],
    expectInvalidated: true,
  },
};

const MIB = 1024 * 1024;
const MS_PER_HOUR = 3_600_000;

interface SyntheticWindow {
  segment: SoakSegmentId;
  phase: SegmentPhase;
  sampleCount: number;
  rustBaseMiB: number;
  tsBaseMiB: number;
  rustChildrenMiB: number;
  tsChildrenMiB: number;
  fdCount: number;
  threadCount: number;
}

const BASELINE_WINDOWS: readonly SyntheticWindow[] = [
  { segment: "idle_a", phase: "idle_initial", sampleCount: 60, rustBaseMiB: 38, tsBaseMiB: 92, rustChildrenMiB: 2, tsChildrenMiB: 4, fdCount: 32, threadCount: 8 },
  { segment: "steady_stream", phase: "warmup", sampleCount: 1680, rustBaseMiB: 44, tsBaseMiB: 108, rustChildrenMiB: 4, tsChildrenMiB: 6, fdCount: 44, threadCount: 10 },
  { segment: "heavy_tools", phase: "steady", sampleCount: 60, rustBaseMiB: 48, tsBaseMiB: 112, rustChildrenMiB: 5, tsChildrenMiB: 8, fdCount: 48, threadCount: 11 },
  { segment: "websocket", phase: "steady", sampleCount: 60, rustBaseMiB: 47, tsBaseMiB: 110, rustChildrenMiB: 4, tsChildrenMiB: 7, fdCount: 50, threadCount: 11 },
  { segment: "large_payload", phase: "burst", sampleCount: 60, rustBaseMiB: 112, tsBaseMiB: 176, rustChildrenMiB: 8, tsChildrenMiB: 14, fdCount: 54, threadCount: 12 },
  { segment: "large_payload", phase: "recovery", sampleCount: 60, rustBaseMiB: 40, tsBaseMiB: 96, rustChildrenMiB: 2, tsChildrenMiB: 4, fdCount: 34, threadCount: 8 },
  { segment: "failure_burst", phase: "steady", sampleCount: 45, rustBaseMiB: 49, tsBaseMiB: 114, rustChildrenMiB: 4, tsChildrenMiB: 8, fdCount: 46, threadCount: 10 },
  { segment: "acp_sdk", phase: "steady", sampleCount: 45, rustBaseMiB: 46, tsBaseMiB: 109, rustChildrenMiB: 7, tsChildrenMiB: 11, fdCount: 52, threadCount: 12 },
  { segment: "config_churn", phase: "steady", sampleCount: 45, rustBaseMiB: 45, tsBaseMiB: 108, rustChildrenMiB: 4, tsChildrenMiB: 7, fdCount: 45, threadCount: 10 },
  { segment: "remote_link", phase: "steady", sampleCount: 45, rustBaseMiB: 48, tsBaseMiB: 111, rustChildrenMiB: 5, tsChildrenMiB: 8, fdCount: 49, threadCount: 11 },
  { segment: "idle_b", phase: "idle_final", sampleCount: 240, rustBaseMiB: 38, tsBaseMiB: 92, rustChildrenMiB: 2, tsChildrenMiB: 4, fdCount: 32, threadCount: 8 },
];

export const DEFAULT_SYNTHETIC_BUILD_INFO: SoakBuildInfo = {
  gitCommit: "0000000000000000000000000000000000000000",
  tsRuntimeVersion: "bun-1.5.0",
  rustBinarySha256: "1111111111111111111111111111111111111111111111111111111111111111",
  platform: "linux",
  arch: "x64",
};

function generateEngineSamples(
  engine: EngineName,
  runId: string,
  intervalMs: number,
  seed: number,
): SampleRecord[] {
  const prng = createSeededPrng(seed);
  const samples: SampleRecord[] = [];
  let seq = 0;
  let tsMs = 0;

  for (const win of BASELINE_WINDOWS) {
    for (let i = 0; i < win.sampleCount; i += 1) {
      const jitterMiB = (prng.nextFloat() - 0.5) * 0.16;
      const baseMiB = engine === "rust" ? win.rustBaseMiB : win.tsBaseMiB;
      const childMiB = engine === "rust" ? win.rustChildrenMiB : win.tsChildrenMiB;
      samples.push({
        engine,
        runId,
        seq,
        tsMs,
        segment: win.segment,
        phase: win.phase,
        rssBytes: Math.round((baseMiB + jitterMiB) * MIB),
        childrenRssBytes: Math.round(childMiB * MIB),
        fdCount: win.fdCount,
        threadCount: win.threadCount,
        residualDescendants: 0,
      });
      seq += 1;
      tsMs += intervalMs;
    }
  }
  return samples;
}

function generateEngineLatencies(
  engine: EngineName,
  runId: string,
  blockDurationMs: number,
  blockCount: number,
  seed: number,
): LatencyRecord[] {
  const prng = createSeededPrng(seed);
  const out: LatencyRecord[] = [];
  const reqBase = engine === "rust" ? 1.85 : 2.15;
  const chunkBase = engine === "rust" ? 0.42 : 0.50;

  for (let block = 0; block < blockCount; block += 1) {
    const blockStart = block * blockDurationMs;
    for (let i = 0; i < 6; i += 1) {
      const tsMs = blockStart + i * 5000;
      const tailBump = i === 5 ? 0.35 : 0;
      out.push({
        engine,
        runId,
        tsMs,
        segment: "steady_stream",
        kind: "request",
        overheadMs: Number((reqBase + tailBump + prng.nextFloat() * 0.18).toFixed(4)),
      });
      out.push({
        engine,
        runId,
        tsMs,
        segment: "steady_stream",
        kind: "chunk",
        overheadMs: Number((chunkBase + tailBump * 0.25 + prng.nextFloat() * 0.05).toFixed(4)),
      });
    }
  }
  return out;
}

function generateCorrectnessRecords(runId: string, turnsPerEngine: number): CorrectnessRecord[] {
  const out: CorrectnessRecord[] = [];
  for (const engine of ["ts", "rust"] as const) {
    for (let i = 0; i < turnsPerEngine; i += 1) {
      out.push({
        engine,
        runId,
        turnId: `${runId}-${engine}-turn-${i}`,
        expectedUsageRows: 1,
        actualUsageRows: 1,
        terminalEventCount: 1,
        expectedUpstreamDispatches: 1,
        actualUpstreamDispatches: 1,
      });
    }
  }
  return out;
}

function fullObservedArrivals(plan: SoakWorkloadPlan): Partial<Record<SoakSegmentId, number>> {
  const counts: Partial<Record<SoakSegmentId, number>> = {};
  for (const seg of plan.segments) {
    const activeMs = Math.max(0, seg.durationMs - (seg.postBurstRecoveryCooldownMs ?? 0));
    counts[seg.id] = Math.round(seg.targetArrivalRateRps * (activeMs / 1000));
  }
  return counts;
}

export function buildCleanBaselineSoakRun(options: {
  runId?: string;
  order?: RunOrder;
  sidecarMode?: SidecarMode;
  plan?: SoakWorkloadPlan;
  thresholds?: SoakThresholds;
  buildInfo?: SoakBuildInfo;
  seedOffset?: number;
  shadowReplayCells?: ShadowReplayCell[];
} = {}): SoakRunInput {
  const basePlan = options.plan ?? loadDefaultSoakPlan();
  const sidecarMode = options.sidecarMode ?? basePlan.sidecarMode;
  const plan: SoakWorkloadPlan = { ...basePlan, sidecarMode };
  const thresholds = options.thresholds ?? loadDefaultThresholds();
  const buildInfo = options.buildInfo ?? DEFAULT_SYNTHETIC_BUILD_INFO;
  const runId = options.runId ?? "soak-run-1";
  const order = options.order ?? "ts-first";
  const seedOffset = options.seedOffset ?? 0;

  const tsSamples = generateEngineSamples("ts", runId, thresholds.samplerExpectedIntervalMs, plan.seed + 11 + seedOffset);
  const rustSamples = generateEngineSamples("rust", runId, thresholds.samplerExpectedIntervalMs, plan.seed + 23 + seedOffset);
  const blockCount = Math.max(thresholds.bootstrapMinBlocks + 4, 24);
  const tsLat = generateEngineLatencies("ts", runId, thresholds.bootstrapBlockDurationMs, blockCount, plan.seed + 37 + seedOffset);
  const rustLat = generateEngineLatencies("rust", runId, thresholds.bootstrapBlockDurationMs, blockCount, plan.seed + 53 + seedOffset);
  const correctness = generateCorrectnessRecords(runId, 40);
  const shadowReplayCells = options.shadowReplayCells ?? [
    { cellId: "responses-openai", protocol: "responses", provider: "openai", comparedTurns: 120, droppedTurns: 4, unresolvedMismatchFingerprints: [] },
    { cellId: "messages-anthropic", protocol: "messages", provider: "anthropic", comparedTurns: 96, droppedTurns: 2, unresolvedMismatchFingerprints: [] },
    { cellId: "acp-stdio", protocol: "acp", provider: "synthetic", comparedTurns: 64, droppedTurns: 0, unresolvedMismatchFingerprints: [] },
  ];

  return {
    runId,
    order,
    sidecarMode,
    plan,
    thresholds,
    buildInfo,
    samples: [...tsSamples, ...rustSamples],
    latencies: [...tsLat, ...rustLat],
    correctness,
    observedSegmentArrivals: fullObservedArrivals(plan),
    expectedSampleCountPerEngine: rustSamples.length,
    shadowReplayCells,
  };
}

export function buildCleanBaselineSoakPair(options: {
  sidecarMode?: SidecarMode;
  plan?: SoakWorkloadPlan;
  thresholds?: SoakThresholds;
  buildInfo?: SoakBuildInfo;
} = {}): SoakPairInput {
  const plan = options.plan ?? loadDefaultSoakPlan();
  const thresholds = options.thresholds ?? loadDefaultThresholds();
  const buildInfo = options.buildInfo ?? DEFAULT_SYNTHETIC_BUILD_INFO;
  const sidecarMode = options.sidecarMode ?? plan.sidecarMode;
  return {
    run1: buildCleanBaselineSoakRun({
      runId: "soak-run-1-ts-first",
      order: "ts-first",
      sidecarMode,
      plan,
      thresholds,
      buildInfo,
      seedOffset: 0,
    }),
    run2: buildCleanBaselineSoakRun({
      runId: "soak-run-2-rust-first",
      order: "rust-first",
      sidecarMode,
      plan,
      thresholds,
      buildInfo,
      seedOffset: 101,
    }),
  };
}

function cloneRun(input: SoakRunInput): SoakRunInput {
  return {
    ...input,
    samples: input.samples.map((s) => ({ ...s })),
    latencies: input.latencies.map((l) => ({ ...l })),
    correctness: input.correctness.map((c) => ({ ...c })),
    shadowReplayCells: input.shadowReplayCells?.map((c) => ({
      ...c,
      unresolvedMismatchFingerprints: [...c.unresolvedMismatchFingerprints],
    })),
    observedSegmentArrivals: input.observedSegmentArrivals ? { ...input.observedSegmentArrivals } : undefined,
  };
}

export function injectSeededFault(baseline: SoakRunInput, faultId: SeededFaultId): SoakRunInput {
  const mutated = cloneRun(baseline);

  switch (faultId) {
    case "slow_memory_leak": {
      let startMs = Number.POSITIVE_INFINITY;
      for (const s of mutated.samples) {
        if (s.engine === "rust" && s.tsMs < startMs) startMs = s.tsMs;
      }
      const warmupCutoffMs = startMs + mutated.thresholds.t04WarmupHours * MS_PER_HOUR;
      const leakRateMiBPerHour = mutated.thresholds.t04MaxLeakSlopeMiBPerHour * 2.0;
      for (const s of mutated.samples) {
        if (s.engine === "rust" && s.phase === "idle_final" && s.tsMs >= warmupCutoffMs) {
          const elapsedHours = (s.tsMs - warmupCutoffMs) / MS_PER_HOUR;
          s.rssBytes += Math.round(elapsedHours * leakRateMiBPerHour * MIB);
        }
      }
      return mutated;
    }

    case "post_burst_unfreed_buffer": {
      for (const s of mutated.samples) {
        if (s.engine === "rust" && s.phase === "recovery") {
          s.rssBytes += Math.round(24 * MIB);
        }
      }
      return mutated;
    }

    case "orphaned_grandchild_pgrp": {
      const target = mutated.samples.findLast((s) => s.engine === "rust" && s.phase === "idle_final");
      if (target) target.residualDescendants = 1;
      return mutated;
    }

    case "unclosed_idle_fd_leak": {
      for (const s of mutated.samples) {
        if (s.engine === "rust" && s.phase === "idle_final") {
          s.fdCount += 16;
        }
      }
      return mutated;
    }

    case "slow_relay_latency": {
      for (const l of mutated.latencies) {
        if (l.engine === "rust") {
          l.overheadMs = Number((l.overheadMs * 1.45).toFixed(4));
        }
      }
      return mutated;
    }

    case "usage_and_dispatch_corruption": {
      const rustRecords = mutated.correctness.filter((c) => c.engine === "rust");
      if (rustRecords[0]) rustRecords[0].actualUsageRows = 0;
      if (rustRecords[1]) rustRecords[1].actualUpstreamDispatches = 2;
      return mutated;
    }

    case "sampler_halt_gap": {
      let removed = 0;
      mutated.samples = mutated.samples.filter((s) => {
        if (s.engine === "rust" && s.seq >= 120 && s.seq <= 123) {
          removed += 1;
          return false;
        }
        return true;
      });
      const resumed = mutated.samples.find((s) => s.engine === "rust" && s.seq === 124);
      if (resumed && removed > 0) resumed.samplerInterrupted = true;
      return mutated;
    }
  }
}

export function verifyAllSeededFaults(baseline = buildCleanBaselineSoakRun()): {
  baselinePassed: boolean;
  allFaultsDetected: boolean;
  outcomes: SeededFaultVerificationOutcome[];
} {
  const cleanAnalysis = analyzeSoakRun(baseline);
  const outcomes: SeededFaultVerificationOutcome[] = [];

  for (const faultId of SEEDED_FAULT_IDS) {
    const expected = SEEDED_FAULT_EXPECTATIONS[faultId];
    const analysis = analyzeSoakRun(injectSeededFault(baseline, faultId));
    const actualFailedCriteria = (Object.keys(analysis.criteria) as CriterionId[]).filter(
      (id) => analysis.criteria[id].verdict === "fail",
    );
    const matchesVerdict = analysis.verdict === expected.expectedOverallVerdict;
    const matchesInvalid = analysis.invalidation.invalid === expected.expectInvalidated;
    const matchesCriteria = expected.expectedFailedCriteria.every((id) => actualFailedCriteria.includes(id));

    outcomes.push({
      faultId,
      detected: matchesVerdict && matchesInvalid && matchesCriteria,
      actualOverallVerdict: analysis.verdict,
      actualFailedCriteria,
      invalidated: analysis.invalidation.invalid,
      analysis,
    });
  }

  return {
    baselinePassed: cleanAnalysis.verdict === "pass",
    allFaultsDetected: outcomes.every((o) => o.detected),
    outcomes,
  };
}

const FORBIDDEN_RELEASE_PATTERNS: ReadonlyArray<{ rule: string; pattern: RegExp }> = [
  {
    rule: "cargo_all_features_in_release",
    pattern: /\b(?:cargo\s+(?:build|install|package|tauri)|tauri\s+build)\b[^\n]*--all-features\b/i,
  },
  {
    rule: "cargo_soak_or_fault_feature",
    pattern: /(?:--features|(?:^|[\s"'])-F)(?:=|\s+)["']?[^"'\n]*(?:soak|fault[-_]?inject|seeded[-_]?fault)/i,
  },
  { rule: "soak_fault_env_enabled", pattern: /\b(?:OCX|OPENCODEX)_(?:SOAK_)?FAULT_INJECT(?:ION)?\b/i },
  { rule: "soak_harness_invoked_in_release", pattern: /\bnative\/ocx-e2e\/soak\b/i },
];

const CARGO_DEFAULT_FAULT_FEATURE_RE =
  /^\s*default\s*=\s*\[[^\]]*(?:soak|fault[-_]?inject|seeded[-_]?fault)[^\]]*\]/im;
const CARGO_DEP_FAULT_FEATURE_RE =
  /\bfeatures\s*=\s*\[[^\]]*(?:soak|fault[-_]?inject|seeded[-_]?fault)[^\]]*\]/im;
const CARGO_FEATURES_TABLE_FAULT_RE =
  /^\s*(?!soak|fault[-_]?inject|seeded[-_]?fault)[a-z0-9_-]+\s*=\s*\[[^\]]*(?:soak|fault[-_]?inject|seeded[-_]?fault)[^\]]*\]/im;

function extractCargoSection(content: string, sectionHeader: string): string {
  const lines = content.split(/\r?\n/);
  const out: string[] = [];
  let active = false;
  for (const line of lines) {
    const trimmed = line.trim();
    if (trimmed.startsWith("[") && trimmed.endsWith("]")) {
      active = trimmed.toLowerCase() === `[${sectionHeader.toLowerCase()}]`;
      continue;
    }
    if (active) out.push(line);
  }
  return out.join("\n");
}

export function scanReleaseContentForFaultLeak(file: string, content: string): ReleaseExclusionFinding[] {
  const findings: ReleaseExclusionFinding[] = [];
  const normalized = file.replace(/\\/g, "/");

  if (normalized.endsWith("Cargo.toml")) {
    const defaultMatch = CARGO_DEFAULT_FAULT_FEATURE_RE.exec(content);
    if (defaultMatch) {
      findings.push({
        file: normalized,
        rule: "cargo_default_enables_soak_fault_feature",
        detail: defaultMatch[0].trim(),
      });
    }
    const depMatch = CARGO_DEP_FAULT_FEATURE_RE.exec(content);
    if (depMatch) {
      findings.push({
        file: normalized,
        rule: "cargo_dependency_enables_soak_fault_feature",
        detail: depMatch[0].trim(),
      });
    }
    const featuresBody = extractCargoSection(content, "features");
    if (featuresBody.length > 0 && !defaultMatch) {
      const featureMatch = CARGO_FEATURES_TABLE_FAULT_RE.exec(featuresBody);
      if (featureMatch) {
        findings.push({
          file: normalized,
          rule: "cargo_feature_enables_soak_fault_feature",
          detail: featureMatch[0].trim(),
        });
      }
    }
    return findings;
  }

  const flattened = content.replace(/\\\r?\n/g, " ");

  if (normalized === "package.json" || normalized.endsWith("/package.json")) {
    try {
      const pkg = JSON.parse(content) as { files?: unknown; scripts?: Record<string, string> };
      if (Array.isArray(pkg.files)) {
        for (const entry of pkg.files) {
          if (typeof entry === "string" && entry.includes("native/ocx-e2e")) {
            findings.push({
              file: normalized,
              rule: "package_files_includes_soak_harness",
              detail: `${normalized} files contains "${entry}"`,
            });
          }
        }
      }
      if (pkg.scripts && typeof pkg.scripts === "object") {
        for (const [name, cmd] of Object.entries(pkg.scripts)) {
          if (!/^(?:build(?::|$)|pack$|prepare:|prepack|prepublish|release)/.test(name)) continue;
          const cmdFlat = cmd.replace(/\\\r?\n/g, " ");
          for (const { rule, pattern } of FORBIDDEN_RELEASE_PATTERNS) {
            if (pattern.test(cmdFlat)) {
              findings.push({ file: normalized, rule, detail: `scripts.${name}: ${cmd}` });
            }
          }
        }
      }
    } catch (error) {
      findings.push({ file: normalized, rule: "invalid_package_json", detail: (error as Error).message });
    }
    return findings;
  }

  for (const { rule, pattern } of FORBIDDEN_RELEASE_PATTERNS) {
    const match = pattern.exec(flattened);
    if (match) {
      findings.push({ file: normalized, rule, detail: match[0].trim() });
    }
  }
  return findings;
}

export function listReleaseSurfaceFiles(repoRoot: string): string[] {
  const candidates = [
    ".github/workflows/release.yml",
    ".github/workflows/release-ocx-child.yml",
    ".github/actions/build-native-set/action.yml",
    "package.json",
    "desktop/package.json",
    "scripts/release.ts",
    "scripts/build-standalone.ts",
    "scripts/prepare-package.ts",
    "scripts/generate-native-set.ts",
    "desktop/scripts/build-local.ts",
    "desktop/scripts/prepare-sidecar.ts",
    "desktop/src-tauri/Cargo.toml",
    "native/Cargo.toml",
  ];

  const nativeDir = join(repoRoot, "native");
  if (existsSync(nativeDir)) {
    for (const entry of readdirSync(nativeDir, { withFileTypes: true })) {
      if (!entry.isDirectory()) continue;
      const cargoRel = `native/${entry.name}/Cargo.toml`;
      if (existsSync(join(repoRoot, cargoRel))) candidates.push(cargoRel);
    }
  }

  return [...new Set(candidates)].filter((rel) => existsSync(join(repoRoot, rel))).sort();
}

export function auditReleaseExclusionGuard(repoRoot: string): ReleaseExclusionAuditReport {
  const checkedFiles = listReleaseSurfaceFiles(repoRoot);
  const findings: ReleaseExclusionFinding[] = [];
  for (const rel of checkedFiles) {
    const content = readFileSync(join(repoRoot, rel), "utf8");
    findings.push(...scanReleaseContentForFaultLeak(rel, content));
  }
  return {
    clean: findings.length === 0,
    checkedFiles,
    findings,
  };
}
