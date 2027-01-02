import { readFileSync } from "node:fs";
import { join } from "node:path";
import {
  computeSoakDigests,
  createSeededPrng,
  evaluateArrivalRates,
  validateSoakPlan,
  type ArrivalRateSummary,
  type SegmentPhase,
  type SidecarMode,
  type SoakBuildInfo,
  type SoakPinnedDigests,
  type SoakSegmentId,
  type SoakWorkloadPlan,
} from "./workload-plan";

export type EngineName = "ts" | "rust";
export type RunOrder = "ts-first" | "rust-first";
export type CriterionVerdict = "pass" | "fail" | "inconclusive";
export type OverallVerdict = "pass" | "fail" | "inconclusive" | "INVALID";

export type CriterionId =
  | "T-01"
  | "T-02"
  | "T-03"
  | "T-04"
  | "T-05"
  | "T-06"
  | "T-07"
  | "T-08"
  | "T-09";

export interface SoakThresholds {
  schemaVersion: 1;
  t01MaxResidualDescendants: number;
  t02MaxMemoryRatio: number;
  t03MaxPeakMemoryRatio: number;
  t04MaxLeakSlopeMiBPerHour: number;
  t04WarmupHours: number;
  t04MinIdleSamples: number;
  t05MaxRecoveryRatio: number;
  t05RecoveryWindowMinutes: number;
  t06MaxFdDelta: number;
  t06MaxThreadDelta: number;
  t07MaxRequestOverheadP95Ratio: number;
  t08MaxChunkOverheadP95Ratio: number;
  t09MaxDuplicateUsageRows: number;
  t09MaxMissingUsageRows: number;
  t09MaxMissingTerminalEvents: number;
  t09MaxDuplicateTerminalEvents: number;
  t09MaxDuplicateUpstreamDispatches: number;
  t09MaxMissingUpstreamDispatches: number;
  bootstrapReplicates: number;
  bootstrapConfidenceLevel: number;
  bootstrapMinBlocks: number;
  bootstrapBlockDurationMs: number;
  bootstrapSeed: number;
  samplerExpectedIntervalMs: number;
  samplerMaxGapMultiplier: number;
  hostSleepGapMs: number;
  maxMissingSamples: number;
  shadowReplay: {
    minComparedTurnsPerCell: number;
    maxDroppedToComparedRatio: number;
    maxUnresolvedMismatchFingerprints: number;
  };
}

export interface SampleRecord {
  engine: EngineName;
  runId: string;
  seq: number;
  tsMs: number;
  segment: SoakSegmentId;
  phase?: SegmentPhase;
  rssBytes: number;
  childrenRssBytes: number;
  fdCount: number;
  threadCount: number;
  residualDescendants: number;
  samplerInterrupted?: boolean;
  hostSleepGapMs?: number;
}

export interface LatencyRecord {
  engine: EngineName;
  runId: string;
  tsMs: number;
  segment: SoakSegmentId;
  kind: "request" | "chunk";
  overheadMs: number;
}

export interface CorrectnessRecord {
  engine: EngineName;
  runId: string;
  turnId: string;
  expectedUsageRows: number;
  actualUsageRows: number;
  terminalEventCount: number;
  expectedUpstreamDispatches: number;
  actualUpstreamDispatches: number;
}

export interface ShadowReplayCell {
  cellId: string;
  protocol: string;
  provider: string;
  comparedTurns: number;
  droppedTurns: number;
  unresolvedMismatchFingerprints: string[];
}

export interface SoakRunInput {
  runId: string;
  order: RunOrder;
  sidecarMode: SidecarMode;
  plan: SoakWorkloadPlan;
  thresholds: SoakThresholds;
  buildInfo: SoakBuildInfo;
  samples: SampleRecord[];
  latencies: LatencyRecord[];
  correctness: CorrectnessRecord[];
  observedSegmentArrivals?: Partial<Record<SoakSegmentId, number>>;
  arrivalTimeScale?: number;
  expectedSampleCountPerEngine?: number;
  shadowReplayCells?: ShadowReplayCell[];
  runtimeEnv?: Record<string, string | undefined>;
}

export interface SoakPairInput {
  run1: SoakRunInput;
  run2: SoakRunInput;
}

export interface LatencySummary {
  count: number;
  p50: number;
  p95: number;
  p99: number;
  max: number;
}

export interface TheilSenResult {
  n: number;
  pairCount: number;
  slope: number;
  ciLower: number;
  ciUpper: number;
  valid: boolean;
  reason?: string;
}

export interface BlockBootstrapRatioResult {
  rustSummary: LatencySummary;
  tsSummary: LatencySummary;
  pointRatio: number;
  ciLower: number;
  ciUpper: number;
  blockCountRust: number;
  blockCountTs: number;
  replicates: number;
  seed: number;
  valid: boolean;
  reason?: string;
}

export interface CriterionEvaluation {
  id: CriterionId;
  verdict: CriterionVerdict;
  thresholdLabel: string;
  measuredLabel: string;
  ciLabel: string;
  value: number | null;
  ciLower: number | null;
  ciUpper: number | null;
  detail: string;
}

export interface ShadowReplayCellResult {
  cellId: string;
  protocol: string;
  provider: string;
  comparedTurns: number;
  droppedTurns: number;
  unresolvedCount: number;
  verdict: CriterionVerdict;
  reason: string;
}

export interface ShadowReplayEvaluation {
  verdict: CriterionVerdict;
  cells: ShadowReplayCellResult[];
  totalComparedTurns: number;
  totalDroppedTurns: number;
  totalUnresolvedFingerprints: number;
  reasons: string[];
}

export interface InvalidationReport {
  invalid: boolean;
  reasons: string[];
}

export interface SoakRunAnalysis {
  runId: string;
  order: RunOrder;
  sidecarMode: SidecarMode;
  digests: SoakPinnedDigests;
  invalidation: InvalidationReport;
  arrivalRates: ArrivalRateSummary | null;
  criteria: Record<CriterionId, CriterionEvaluation>;
  theilSen: TheilSenResult;
  requestLatency: BlockBootstrapRatioResult;
  chunkLatency: BlockBootstrapRatioResult;
  shadowReplay: ShadowReplayEvaluation | null;
  verdict: OverallVerdict;
}

export interface CrossRunCriterionSummary {
  id: CriterionId;
  run1Verdict: CriterionVerdict;
  run2Verdict: CriterionVerdict;
  consistent: boolean;
  combinedVerdict: CriterionVerdict;
}

export interface SoakPairAnalysis {
  digests: SoakPinnedDigests;
  run1: SoakRunAnalysis;
  run2: SoakRunAnalysis;
  crossRunConsistent: boolean;
  disagreements: string[];
  criteriaSummary: Record<CriterionId, CrossRunCriterionSummary>;
  verdict: OverallVerdict;
}

const MIB = 1024 * 1024;
const MS_PER_HOUR = 3_600_000;
const MS_PER_MINUTE = 60_000;
const Z_95 = 1.959963984540054;
const Z_99 = 2.5758293035489004;
const Z_90 = 1.6448536269514722;
const MAX_EXACT_THEIL_SEN_POINTS = 2000;

export function loadDefaultThresholds(
  thresholdsPath = join(import.meta.dir, "thresholds.json"),
): SoakThresholds {
  return JSON.parse(readFileSync(thresholdsPath, "utf8")) as SoakThresholds;
}

export function parseSoakJsonl<T>(text: string): T[] {
  const lines = text.split("\n");
  if (lines.length === 0) return [];
  if (text.length > 0 && lines[lines.length - 1] !== "") {
    throw new Error("JSONL input is truncated (missing trailing newline)");
  }
  const rows: T[] = [];
  for (let i = 0; i < lines.length - 1; i += 1) {
    const raw = lines[i]!;
    if (raw.trim().length === 0) continue;
    try {
      rows.push(JSON.parse(raw) as T);
    } catch (error) {
      throw new Error(`Invalid JSONL at line ${i + 1}: ${(error as Error).message}`);
    }
  }
  return rows;
}

function sortNumericAsc(values: readonly number[]): number[] {
  return [...values].sort((a, b) => a - b);
}

function minOf(values: readonly number[]): number {
  let min = Number.POSITIVE_INFINITY;
  for (let i = 0; i < values.length; i += 1) {
    const v = values[i]!;
    if (v < min) min = v;
  }
  return min;
}

function maxOf(values: readonly number[]): number {
  let max = Number.NEGATIVE_INFINITY;
  for (let i = 0; i < values.length; i += 1) {
    const v = values[i]!;
    if (v > max) max = v;
  }
  return max;
}

export function quantileType7(sortedValues: readonly number[], p: number): number {
  const n = sortedValues.length;
  if (n === 0) return Number.NaN;
  if (p <= 0) return sortedValues[0]!;
  if (p >= 1) return sortedValues[n - 1]!;
  const h = p * (n - 1);
  const lo = Math.floor(h);
  const hi = Math.ceil(h);
  if (lo === hi) return sortedValues[lo]!;
  return sortedValues[lo]! + (h - lo) * (sortedValues[hi]! - sortedValues[lo]!);
}

export function medianOf(values: readonly number[]): number {
  if (values.length === 0) return Number.NaN;
  return quantileType7(sortNumericAsc(values), 0.5);
}

export function summarizeLatency(values: readonly number[]): LatencySummary {
  const finite = values.filter((v) => Number.isFinite(v) && v >= 0);
  if (finite.length === 0) {
    return { count: 0, p50: Number.NaN, p95: Number.NaN, p99: Number.NaN, max: Number.NaN };
  }
  const sorted = sortNumericAsc(finite);
  return {
    count: sorted.length,
    p50: quantileType7(sorted, 0.5),
    p95: quantileType7(sorted, 0.95),
    p99: quantileType7(sorted, 0.99),
    max: sorted[sorted.length - 1]!,
  };
}

function zForConfidence(level: number): number {
  if (Math.abs(level - 0.95) < 1e-6) return Z_95;
  if (Math.abs(level - 0.99) < 1e-6) return Z_99;
  if (Math.abs(level - 0.9) < 1e-6) return Z_90;
  throw new RangeError(`Unsupported confidence level: ${level}`);
}

function bucketPointsForTheilSen(
  sortedPoints: ReadonlyArray<{ x: number; y: number }>,
  maxPoints: number,
): Array<{ x: number; y: number }> {
  if (sortedPoints.length <= maxPoints) return [...sortedPoints];
  const minX = sortedPoints[0]!.x;
  const maxX = sortedPoints[sortedPoints.length - 1]!.x;
  const span = maxX - minX;
  if (span <= 0) return sortedPoints.slice(0, maxPoints);
  const buckets = new Map<number, Array<{ x: number; y: number }>>();
  for (const pt of sortedPoints) {
    const idx = Math.min(maxPoints - 1, Math.floor(((pt.x - minX) / span) * maxPoints));
    const list = buckets.get(idx);
    if (list) list.push(pt);
    else buckets.set(idx, [pt]);
  }
  const reduced: Array<{ x: number; y: number }> = [];
  for (const idx of [...buckets.keys()].sort((a, b) => a - b)) {
    const group = buckets.get(idx)!;
    reduced.push({
      x: medianOf(group.map((p) => p.x)),
      y: medianOf(group.map((p) => p.y)),
    });
  }
  return reduced;
}

export function theilSenSlopeWithCi(
  points: ReadonlyArray<{ x: number; y: number }>,
  options: { confidenceLevel?: number; minSamples?: number } = {},
): TheilSenResult {
  const confidenceLevel = options.confidenceLevel ?? 0.95;
  const minSamples = options.minSamples ?? 10;
  const clean = points
    .filter((pt) => Number.isFinite(pt.x) && Number.isFinite(pt.y))
    .sort((a, b) => a.x - b.x);
  const working = bucketPointsForTheilSen(clean, MAX_EXACT_THEIL_SEN_POINTS);
  const n = working.length;

  if (n < minSamples) {
    return {
      n,
      pairCount: 0,
      slope: Number.NaN,
      ciLower: Number.NaN,
      ciUpper: Number.NaN,
      valid: false,
      reason: `insufficient_samples (${n} < ${minSamples})`,
    };
  }

  const xCounts = new Map<number, number>();
  for (const pt of working) xCounts.set(pt.x, (xCounts.get(pt.x) ?? 0) + 1);
  if (xCounts.size < minSamples) {
    return {
      n,
      pairCount: 0,
      slope: Number.NaN,
      ciLower: Number.NaN,
      ciUpper: Number.NaN,
      valid: false,
      reason: `insufficient_distinct_timestamps (${xCounts.size} < ${minSamples})`,
    };
  }

  const slopes: number[] = [];
  for (let i = 0; i < n; i += 1) {
    const pi = working[i]!;
    for (let j = i + 1; j < n; j += 1) {
      const pj = working[j]!;
      const dx = pj.x - pi.x;
      if (dx > 0) slopes.push((pj.y - pi.y) / dx);
    }
  }
  slopes.sort((a, b) => a - b);

  const pairCount = slopes.length;
  let tieCorrection = 0;
  for (const u of xCounts.values()) {
    if (u > 1) tieCorrection += u * (u - 1) * (2 * u + 5);
  }
  const varS = (n * (n - 1) * (2 * n + 5) - tieCorrection) / 18;
  if (pairCount === 0 || varS <= 0) {
    return {
      n,
      pairCount,
      slope: Number.NaN,
      ciLower: Number.NaN,
      ciUpper: Number.NaN,
      valid: false,
      reason: "zero_kendall_variance",
    };
  }

  const cAlpha = zForConfidence(confidenceLevel) * Math.sqrt(varS);
  const m1 = Math.floor((pairCount - cAlpha) / 2);
  const m2Index = pairCount - m1;
  if (m1 < 1 || m2Index >= pairCount) {
    return {
      n,
      pairCount,
      slope: quantileType7(slopes, 0.5),
      ciLower: Number.NaN,
      ciUpper: Number.NaN,
      valid: false,
      reason: "insufficient_pairs_for_confidence_interval",
    };
  }

  return {
    n,
    pairCount,
    slope: quantileType7(slopes, 0.5),
    ciLower: slopes[m1 - 1]!,
    ciUpper: slopes[m2Index]!,
    valid: true,
  };
}

function buildTimeBlocks(
  points: ReadonlyArray<{ tsMs: number; value: number }>,
  blockDurationMs: number,
): number[][] {
  if (points.length === 0) return [];
  const indexed = points
    .map((pt, idx) => ({ tsMs: pt.tsMs, value: pt.value, idx }))
    .sort((a, b) => (a.tsMs !== b.tsMs ? a.tsMs - b.tsMs : a.idx - b.idx));
  const startMs = indexed[0]!.tsMs;
  const byBucket = new Map<number, number[]>();
  for (const pt of indexed) {
    const bucket = Math.floor((pt.tsMs - startMs) / blockDurationMs);
    const list = byBucket.get(bucket);
    if (list) list.push(pt.value);
    else byBucket.set(bucket, [pt.value]);
  }
  return [...byBucket.keys()].sort((a, b) => a - b).map((k) => byBucket.get(k)!);
}

function sampleCircularBlocks(blocks: readonly number[][], prng: ReturnType<typeof createSeededPrng>): number[] {
  const k = blocks.length;
  const blockSpan = Math.max(1, Math.min(k, Math.round(Math.cbrt(k))));
  const out: number[] = [];
  let drawnBins = 0;
  while (drawnBins < k) {
    const start = prng.nextInt(k);
    const take = Math.min(blockSpan, k - drawnBins);
    for (let offset = 0; offset < take; offset += 1) {
      const bin = blocks[(start + offset) % k]!;
      for (let j = 0; j < bin.length; j += 1) out.push(bin[j]!);
    }
    drawnBins += take;
  }
  return out;
}

export function circularBlockBootstrapP95Ratio(
  rustPoints: ReadonlyArray<{ tsMs: number; value: number }>,
  tsPoints: ReadonlyArray<{ tsMs: number; value: number }>,
  options: {
    blockDurationMs: number;
    minBlocks: number;
    replicates: number;
    confidenceLevel: number;
    seed: number;
  },
): BlockBootstrapRatioResult {
  const hasInvalidPoint =
    rustPoints.some((p) => !Number.isFinite(p.tsMs) || !Number.isFinite(p.value) || p.value < 0)
    || tsPoints.some((p) => !Number.isFinite(p.tsMs) || !Number.isFinite(p.value) || p.value < 0);

  const rustValues = rustPoints.map((p) => p.value);
  const tsValues = tsPoints.map((p) => p.value);
  const rustSummary = summarizeLatency(rustValues);
  const tsSummary = summarizeLatency(tsValues);

  const invalidResult = (reason: string, blockCountRust = 0, blockCountTs = 0): BlockBootstrapRatioResult => ({
    rustSummary,
    tsSummary,
    pointRatio: tsSummary.p95 > 0 && Number.isFinite(rustSummary.p95) ? rustSummary.p95 / tsSummary.p95 : Number.NaN,
    ciLower: Number.NaN,
    ciUpper: Number.NaN,
    blockCountRust,
    blockCountTs,
    replicates: options.replicates,
    seed: options.seed,
    valid: false,
    reason,
  });

  if (hasInvalidPoint) return invalidResult("non_finite_or_negative_latency");
  if (!Number.isFinite(options.blockDurationMs) || options.blockDurationMs <= 0) {
    return invalidResult("invalid_block_duration");
  }
  if (!Number.isFinite(options.confidenceLevel) || options.confidenceLevel <= 0 || options.confidenceLevel >= 1) {
    return invalidResult("invalid_confidence_level");
  }
  if (!Number.isInteger(options.minBlocks) || options.minBlocks < 1) {
    return invalidResult("invalid_min_blocks");
  }
  if (!Number.isFinite(options.seed)) {
    return invalidResult("invalid_bootstrap_seed");
  }
  if (rustValues.length < 20 || tsValues.length < 20) {
    return invalidResult(`insufficient_latency_samples (rust=${rustValues.length}, ts=${tsValues.length})`);
  }
  if (!Number.isFinite(tsSummary.p95) || tsSummary.p95 <= 0) {
    return invalidResult("ts_p95_non_positive");
  }
  if (!Number.isInteger(options.replicates) || options.replicates < 100) {
    return invalidResult("invalid_bootstrap_replicates");
  }

  const rustBlocks = buildTimeBlocks(rustPoints, options.blockDurationMs);
  const tsBlocks = buildTimeBlocks(tsPoints, options.blockDurationMs);
  if (rustBlocks.length < options.minBlocks || tsBlocks.length < options.minBlocks) {
    return invalidResult(
      `insufficient_time_blocks (rust=${rustBlocks.length}, ts=${tsBlocks.length}, min=${options.minBlocks})`,
      rustBlocks.length,
      tsBlocks.length,
    );
  }

  const prng = createSeededPrng(options.seed);
  const ratios: number[] = new Array(options.replicates);
  for (let b = 0; b < options.replicates; b += 1) {
    const rustBoot = sampleCircularBlocks(rustBlocks, prng);
    const tsBoot = sampleCircularBlocks(tsBlocks, prng);
    const rustP95 = quantileType7(sortNumericAsc(rustBoot), 0.95);
    const tsP95 = quantileType7(sortNumericAsc(tsBoot), 0.95);
    if (!Number.isFinite(tsP95) || tsP95 <= 0 || !Number.isFinite(rustP95)) {
      return invalidResult("non_finite_bootstrap_ratio", rustBlocks.length, tsBlocks.length);
    }
    ratios[b] = rustP95 / tsP95;
  }

  ratios.sort((a, b) => a - b);
  const alpha = 1 - options.confidenceLevel;
  return {
    rustSummary,
    tsSummary,
    pointRatio: rustSummary.p95 / tsSummary.p95,
    ciLower: quantileType7(ratios, alpha / 2),
    ciUpper: quantileType7(ratios, 1 - alpha / 2),
    blockCountRust: rustBlocks.length,
    blockCountTs: tsBlocks.length,
    replicates: options.replicates,
    seed: options.seed,
    valid: true,
  };
}

export function detectRunInvalidation(input: SoakRunInput): InvalidationReport {
  const reasons: string[] = [];
  const planCheck = validateSoakPlan(input.plan, input.runtimeEnv);
  if (!planCheck.valid) {
    for (const err of planCheck.errors) reasons.push(`plan_invalid:${err}`);
  }
  if (input.sidecarMode !== input.plan.sidecarMode) {
    reasons.push(`sidecar_mode_mismatch (run=${input.sidecarMode}, plan=${input.plan.sidecarMode})`);
  }

  const maxGapMs = input.thresholds.samplerExpectedIntervalMs * input.thresholds.samplerMaxGapMultiplier;
  for (const engine of ["ts", "rust"] as const) {
    const engineSamples = input.samples.filter((s) => s.engine === engine);
    if (engineSamples.length === 0) {
      reasons.push(`missing_samples_${engine}`);
      continue;
    }
    if (
      input.expectedSampleCountPerEngine !== undefined
      && engineSamples.length + input.thresholds.maxMissingSamples < input.expectedSampleCountPerEngine
    ) {
      reasons.push(
        `missing_samples_${engine} (observed=${engineSamples.length}, expected=${input.expectedSampleCountPerEngine})`,
      );
    }
    if (engineSamples[0]!.seq !== 0) {
      reasons.push(`missing_initial_samples_${engine} (firstSeq=${engineSamples[0]!.seq})`);
    }
    for (let i = 0; i < engineSamples.length; i += 1) {
      const curr = engineSamples[i]!;
      if (
        !Number.isFinite(curr.tsMs)
        || !Number.isFinite(curr.rssBytes)
        || curr.rssBytes < 0
        || !Number.isFinite(curr.childrenRssBytes)
        || curr.childrenRssBytes < 0
        || !Number.isFinite(curr.fdCount)
        || curr.fdCount < 0
        || !Number.isFinite(curr.threadCount)
        || curr.threadCount < 0
      ) {
        reasons.push(`invalid_numeric_sample_${engine}_seq_${curr.seq}`);
      }
      if (curr.samplerInterrupted) {
        reasons.push(`sampler_interrupted_${engine}_seq_${curr.seq}`);
      }
      if (curr.hostSleepGapMs !== undefined && curr.hostSleepGapMs > 0) {
        reasons.push(`host_sleep_gap_${engine}_seq_${curr.seq} (${curr.hostSleepGapMs}ms)`);
      }
      if (i > 0) {
        const prev = engineSamples[i - 1]!;
        if (curr.tsMs < prev.tsMs) {
          reasons.push(`non_monotonic_timestamp_${engine}_seq_${curr.seq}`);
        }
        if (curr.seq !== prev.seq + 1) {
          reasons.push(`missing_sample_seq_${engine} (prev=${prev.seq}, curr=${curr.seq})`);
        }
        const deltaMs = curr.tsMs - prev.tsMs;
        if (deltaMs >= input.thresholds.hostSleepGapMs) {
          reasons.push(`host_sleep_gap_detected_${engine}_seq_${curr.seq} (${deltaMs}ms)`);
        } else if (deltaMs > maxGapMs) {
          reasons.push(`sampler_gap_exceeded_${engine}_seq_${curr.seq} (${deltaMs}ms > ${maxGapMs}ms)`);
        }
      }
    }
  }

  for (let i = 0; i < input.latencies.length; i += 1) {
    const lat = input.latencies[i]!;
    if (!Number.isFinite(lat.tsMs) || !Number.isFinite(lat.overheadMs) || lat.overheadMs < 0) {
      reasons.push(`invalid_latency_record_${lat.engine}_idx_${i}`);
      break;
    }
  }

  return { invalid: reasons.length > 0, reasons };
}

export function evaluateShadowReplayCells(
  cells: readonly ShadowReplayCell[],
  thresholds: SoakThresholds["shadowReplay"],
): ShadowReplayEvaluation {
  if (cells.length === 0) {
    return {
      verdict: "fail",
      cells: [],
      totalComparedTurns: 0,
      totalDroppedTurns: 0,
      totalUnresolvedFingerprints: 0,
      reasons: ["no_shadow_replay_cells"],
    };
  }

  const results: ShadowReplayCellResult[] = [];
  const reasons: string[] = [];
  let totalComparedTurns = 0;
  let totalDroppedTurns = 0;
  let totalUnresolvedFingerprints = 0;
  let hasFail = false;
  let hasInconclusive = false;

  for (const cell of cells) {
    const invalidCounts =
      !Number.isFinite(cell.comparedTurns)
      || cell.comparedTurns < 0
      || !Number.isFinite(cell.droppedTurns)
      || cell.droppedTurns < 0
      || !Array.isArray(cell.unresolvedMismatchFingerprints);
    const unresolvedCount = Array.isArray(cell.unresolvedMismatchFingerprints)
      ? cell.unresolvedMismatchFingerprints.length
      : 0;
    if (!invalidCounts) {
      totalComparedTurns += cell.comparedTurns;
      totalDroppedTurns += cell.droppedTurns;
    }
    totalUnresolvedFingerprints += unresolvedCount;

    let verdict: CriterionVerdict = "pass";
    let reason = "complete";
    if (invalidCounts) {
      verdict = "fail";
      reason = "invalid_cell_counts";
      hasFail = true;
      reasons.push(`${cell.cellId}:${reason}`);
    } else if (cell.comparedTurns < thresholds.minComparedTurnsPerCell) {
      verdict = "fail";
      reason = `zero_compared_turns (${cell.comparedTurns})`;
      hasFail = true;
      reasons.push(`${cell.cellId}:${reason}`);
    } else if (unresolvedCount > thresholds.maxUnresolvedMismatchFingerprints) {
      verdict = "fail";
      reason = `unresolved_mismatch_fingerprints (${unresolvedCount})`;
      hasFail = true;
      reasons.push(`${cell.cellId}:${reason}`);
    } else if (cell.droppedTurns > cell.comparedTurns * thresholds.maxDroppedToComparedRatio) {
      verdict = "inconclusive";
      reason = `dropped_exceeds_compared (dropped=${cell.droppedTurns}, compared=${cell.comparedTurns})`;
      hasInconclusive = true;
      reasons.push(`${cell.cellId}:${reason}`);
    }

    results.push({
      cellId: cell.cellId,
      protocol: cell.protocol,
      provider: cell.provider,
      comparedTurns: cell.comparedTurns,
      droppedTurns: cell.droppedTurns,
      unresolvedCount,
      verdict,
      reason,
    });
  }

  return {
    verdict: hasFail ? "fail" : hasInconclusive ? "inconclusive" : "pass",
    cells: results,
    totalComparedTurns,
    totalDroppedTurns,
    totalUnresolvedFingerprints,
    reasons,
  };
}

function totalMemoryBytes(sample: SampleRecord): number {
  return sample.rssBytes + sample.childrenRssBytes;
}

function fmt(value: number | null, digits = 4): string {
  if (value === null || !Number.isFinite(value)) return "N/A";
  return value.toFixed(digits);
}

function isSteadySample(s: SampleRecord): boolean {
  if (s.phase === "steady") return true;
  if (s.phase !== undefined) return false;
  return (
    s.segment !== "idle_a"
    && s.segment !== "idle_b"
    && s.segment !== "steady_stream"
    && s.segment !== "large_payload"
  );
}

function isBurstSample(s: SampleRecord): boolean {
  if (s.phase !== undefined) return s.phase === "burst";
  return s.segment === "large_payload";
}

function isInitialIdleSample(s: SampleRecord): boolean {
  if (s.phase !== undefined) return s.phase === "idle_initial";
  return s.segment === "idle_a";
}

function isFinalIdleSample(s: SampleRecord): boolean {
  if (s.phase !== undefined) return s.phase === "idle_final";
  return s.segment === "idle_b";
}

function evaluateCiThreshold(
  valid: boolean,
  ciLower: number,
  ciUpper: number,
  maxThreshold: number,
): CriterionVerdict {
  if (!valid || !Number.isFinite(ciLower) || !Number.isFinite(ciUpper)) return "inconclusive";
  if (ciUpper <= maxThreshold) return "pass";
  if (ciLower > maxThreshold) return "fail";
  return "inconclusive";
}

function evaluateT01(rustSamples: readonly SampleRecord[], t: SoakThresholds): CriterionEvaluation {
  if (rustSamples.length === 0) {
    return {
      id: "T-01",
      verdict: "inconclusive",
      thresholdLabel: `== ${t.t01MaxResidualDescendants}`,
      measuredLabel: "N/A",
      ciLabel: "exact",
      value: null,
      ciLower: null,
      ciUpper: null,
      detail: "no rust samples",
    };
  }
  const hasInvalid = rustSamples.some((s) => !Number.isFinite(s.residualDescendants) || s.residualDescendants < 0);
  if (hasInvalid) {
    return {
      id: "T-01",
      verdict: "fail",
      thresholdLabel: `== ${t.t01MaxResidualDescendants}`,
      measuredLabel: "INVALID",
      ciLabel: "exact",
      value: null,
      ciLower: null,
      ciUpper: null,
      detail: "negative or non-finite residualDescendants count",
    };
  }
  const maxResidual = maxOf(rustSamples.map((s) => s.residualDescendants));
  const verdict: CriterionVerdict = maxResidual <= t.t01MaxResidualDescendants ? "pass" : "fail";
  return {
    id: "T-01",
    verdict,
    thresholdLabel: `== ${t.t01MaxResidualDescendants}`,
    measuredLabel: String(maxResidual),
    ciLabel: "exact",
    value: maxResidual,
    ciLower: null,
    ciUpper: null,
    detail: `max residual descendant processes=${maxResidual}`,
  };
}

function evaluateT02(
  rustSamples: readonly SampleRecord[],
  tsSamples: readonly SampleRecord[],
  t: SoakThresholds,
): CriterionEvaluation {
  const rustSteady = rustSamples.filter(isSteadySample).map(totalMemoryBytes);
  const tsSteady = tsSamples.filter(isSteadySample).map(totalMemoryBytes);
  const rustMed = medianOf(rustSteady);
  const tsMed = medianOf(tsSteady);
  if (!Number.isFinite(rustMed) || !Number.isFinite(tsMed) || tsMed <= 0) {
    return {
      id: "T-02",
      verdict: "inconclusive",
      thresholdLabel: `<= ${t.t02MaxMemoryRatio.toFixed(2)}x TS`,
      measuredLabel: "N/A",
      ciLabel: "median ratio",
      value: null,
      ciLower: null,
      ciUpper: null,
      detail: "missing steady-state memory samples",
    };
  }
  const ratio = rustMed / tsMed;
  return {
    id: "T-02",
    verdict: ratio <= t.t02MaxMemoryRatio ? "pass" : "fail",
    thresholdLabel: `<= ${t.t02MaxMemoryRatio.toFixed(2)}x TS`,
    measuredLabel: `${fmt(ratio)}x (${fmt(rustMed / MIB, 2)} / ${fmt(tsMed / MIB, 2)} MiB)`,
    ciLabel: "median ratio",
    value: ratio,
    ciLower: null,
    ciUpper: null,
    detail: `rustMedianMiB=${fmt(rustMed / MIB, 2)} tsMedianMiB=${fmt(tsMed / MIB, 2)}`,
  };
}

function evaluateT03(
  rustSamples: readonly SampleRecord[],
  tsSamples: readonly SampleRecord[],
  t: SoakThresholds,
): CriterionEvaluation {
  const rustBurst = rustSamples.filter(isBurstSample).map(totalMemoryBytes);
  const tsBurst = tsSamples.filter(isBurstSample).map(totalMemoryBytes);
  if (rustBurst.length === 0 || tsBurst.length === 0) {
    return {
      id: "T-03",
      verdict: "inconclusive",
      thresholdLabel: `<= ${t.t03MaxPeakMemoryRatio.toFixed(2)}x TS`,
      measuredLabel: "N/A",
      ciLabel: "peak ratio",
      value: null,
      ciLower: null,
      ciUpper: null,
      detail: "missing image-burst samples",
    };
  }
  const rustPeak = maxOf(rustBurst);
  const tsPeak = maxOf(tsBurst);
  const ratio = tsPeak > 0 ? rustPeak / tsPeak : Number.NaN;
  return {
    id: "T-03",
    verdict: Number.isFinite(ratio) && ratio <= t.t03MaxPeakMemoryRatio ? "pass" : "fail",
    thresholdLabel: `<= ${t.t03MaxPeakMemoryRatio.toFixed(2)}x TS`,
    measuredLabel: `${fmt(ratio)}x (${fmt(rustPeak / MIB, 2)} / ${fmt(tsPeak / MIB, 2)} MiB)`,
    ciLabel: "peak ratio",
    value: ratio,
    ciLower: null,
    ciUpper: null,
    detail: `rustPeakMiB=${fmt(rustPeak / MIB, 2)} tsPeakMiB=${fmt(tsPeak / MIB, 2)}`,
  };
}

function evaluateT04(
  rustSamples: readonly SampleRecord[],
  t: SoakThresholds,
): { evaluation: CriterionEvaluation; theilSen: TheilSenResult } {
  const startMs = rustSamples.length > 0 ? minOf(rustSamples.map((s) => s.tsMs)) : 0;
  const warmupCutoffMs = startMs + t.t04WarmupHours * MS_PER_HOUR;
  const idlePoints = rustSamples
    .filter((s) => s.tsMs >= warmupCutoffMs && isFinalIdleSample(s))
    .map((s) => ({ x: (s.tsMs - startMs) / MS_PER_HOUR, y: totalMemoryBytes(s) / MIB }));

  const theilSen = theilSenSlopeWithCi(idlePoints, {
    confidenceLevel: t.bootstrapConfidenceLevel,
    minSamples: t.t04MinIdleSamples,
  });
  const verdict = evaluateCiThreshold(
    theilSen.valid,
    theilSen.ciLower,
    theilSen.ciUpper,
    t.t04MaxLeakSlopeMiBPerHour,
  );
  const evaluation: CriterionEvaluation = {
    id: "T-04",
    verdict,
    thresholdLabel: `<= ${t.t04MaxLeakSlopeMiBPerHour.toFixed(2)} MiB/h`,
    measuredLabel: theilSen.valid ? `${fmt(theilSen.slope)} MiB/h` : "N/A",
    ciLabel: theilSen.valid ? `[${fmt(theilSen.ciLower)}, ${fmt(theilSen.ciUpper)}] MiB/h` : "N/A",
    value: theilSen.valid ? theilSen.slope : null,
    ciLower: theilSen.valid ? theilSen.ciLower : null,
    ciUpper: theilSen.valid ? theilSen.ciUpper : null,
    detail: theilSen.valid
      ? `n=${theilSen.n} pairs=${theilSen.pairCount} warmup>=${t.t04WarmupHours}h`
      : `inconclusive: ${theilSen.reason ?? "invalid"}`,
  };
  return { evaluation, theilSen };
}

function evaluateT05(rustSamples: readonly SampleRecord[], t: SoakThresholds): CriterionEvaluation {
  const preIdle = rustSamples.filter(isInitialIdleSample).map(totalMemoryBytes);
  const burstSamples = rustSamples.filter(isBurstSample);
  if (preIdle.length === 0 || burstSamples.length === 0) {
    return {
      id: "T-05",
      verdict: "inconclusive",
      thresholdLabel: `<= ${t.t05MaxRecoveryRatio.toFixed(2)}x pre-idle`,
      measuredLabel: "N/A",
      ciLabel: `${t.t05RecoveryWindowMinutes}m window`,
      value: null,
      ciLower: null,
      ciUpper: null,
      detail: "missing pre-idle or burst samples",
    };
  }
  const burstEndMs = maxOf(burstSamples.map((s) => s.tsMs));
  const recoveryCutoffMs = burstEndMs + t.t05RecoveryWindowMinutes * MS_PER_MINUTE;
  const inWindowRecovery = rustSamples
    .filter((s) => s.tsMs > burstEndMs && s.tsMs <= recoveryCutoffMs && (s.phase === "recovery" || isFinalIdleSample(s)))
    .map(totalMemoryBytes);

  const preMed = medianOf(preIdle);
  const postMed = medianOf(inWindowRecovery);
  if (!Number.isFinite(preMed) || preMed <= 0 || !Number.isFinite(postMed)) {
    return {
      id: "T-05",
      verdict: "inconclusive",
      thresholdLabel: `<= ${t.t05MaxRecoveryRatio.toFixed(2)}x pre-idle`,
      measuredLabel: "N/A",
      ciLabel: `${t.t05RecoveryWindowMinutes}m window`,
      value: null,
      ciLower: null,
      ciUpper: null,
      detail: `missing post-burst recovery samples within ${t.t05RecoveryWindowMinutes}m window`,
    };
  }
  const ratio = postMed / preMed;
  return {
    id: "T-05",
    verdict: ratio <= t.t05MaxRecoveryRatio ? "pass" : "fail",
    thresholdLabel: `<= ${t.t05MaxRecoveryRatio.toFixed(2)}x pre-idle`,
    measuredLabel: `${fmt(ratio)}x (${fmt(postMed / MIB, 2)} / ${fmt(preMed / MIB, 2)} MiB)`,
    ciLabel: `${t.t05RecoveryWindowMinutes}m window`,
    value: ratio,
    ciLower: null,
    ciUpper: null,
    detail: `postIdleMiB=${fmt(postMed / MIB, 2)} preIdleMiB=${fmt(preMed / MIB, 2)}`,
  };
}

function evaluateT06(rustSamples: readonly SampleRecord[], t: SoakThresholds): CriterionEvaluation {
  const firstIdle = rustSamples.filter(isInitialIdleSample);
  const lastIdle = rustSamples.filter(isFinalIdleSample);
  if (firstIdle.length === 0 || lastIdle.length === 0) {
    return {
      id: "T-06",
      verdict: "inconclusive",
      thresholdLabel: `fdDelta <= ${t.t06MaxFdDelta}, threadDelta <= ${t.t06MaxThreadDelta}`,
      measuredLabel: "N/A",
      ciLabel: "idle median delta",
      value: null,
      ciLower: null,
      ciUpper: null,
      detail: "missing initial or final idle samples",
    };
  }
  const fdDelta = medianOf(lastIdle.map((s) => s.fdCount)) - medianOf(firstIdle.map((s) => s.fdCount));
  const threadDelta = medianOf(lastIdle.map((s) => s.threadCount)) - medianOf(firstIdle.map((s) => s.threadCount));
  const pass = fdDelta <= t.t06MaxFdDelta && threadDelta <= t.t06MaxThreadDelta;
  return {
    id: "T-06",
    verdict: pass ? "pass" : "fail",
    thresholdLabel: `fdDelta <= ${t.t06MaxFdDelta}, threadDelta <= ${t.t06MaxThreadDelta}`,
    measuredLabel: `fd=${fmt(fdDelta, 2)}, threads=${fmt(threadDelta, 2)}`,
    ciLabel: "idle median delta",
    value: Math.max(fdDelta, threadDelta),
    ciLower: null,
    ciUpper: null,
    detail: `fdDelta=${fmt(fdDelta, 2)} threadDelta=${fmt(threadDelta, 2)}`,
  };
}

function evaluateLatencyCriterion(
  id: "T-07" | "T-08",
  result: BlockBootstrapRatioResult,
  maxRatio: number,
): CriterionEvaluation {
  const verdict = evaluateCiThreshold(result.valid, result.ciLower, result.ciUpper, maxRatio);
  return {
    id,
    verdict,
    thresholdLabel: `p95 ratio <= ${maxRatio.toFixed(2)}`,
    measuredLabel: result.valid ? `${fmt(result.pointRatio)}x` : "N/A",
    ciLabel: result.valid ? `[${fmt(result.ciLower)}, ${fmt(result.ciUpper)}]` : "N/A",
    value: result.valid ? result.pointRatio : null,
    ciLower: result.valid ? result.ciLower : null,
    ciUpper: result.valid ? result.ciUpper : null,
    detail: result.valid
      ? `rustP95=${fmt(result.rustSummary.p95, 3)}ms tsP95=${fmt(result.tsSummary.p95, 3)}ms blocks=${result.blockCountRust}/${result.blockCountTs}`
      : `inconclusive: ${result.reason ?? "invalid"}`,
  };
}

function evaluateT09(records: readonly CorrectnessRecord[], t: SoakThresholds): CriterionEvaluation {
  const rustRecords = records.filter((r) => r.engine === "rust");
  if (rustRecords.length === 0) {
    return {
      id: "T-09",
      verdict: "inconclusive",
      thresholdLabel: "0 usage/terminal/dispatch anomalies",
      measuredLabel: "N/A",
      ciLabel: "exact",
      value: null,
      ciLower: null,
      ciUpper: null,
      detail: "no correctness records",
    };
  }
  let missingUsage = 0;
  let duplicateUsage = 0;
  let missingTerminal = 0;
  let duplicateTerminal = 0;
  let missingDispatch = 0;
  let duplicateDispatch = 0;

  for (const r of rustRecords) {
    if (
      !Number.isFinite(r.expectedUsageRows)
      || r.expectedUsageRows < 0
      || !Number.isFinite(r.actualUsageRows)
      || r.actualUsageRows < 0
      || !Number.isFinite(r.terminalEventCount)
      || r.terminalEventCount < 0
      || !Number.isFinite(r.expectedUpstreamDispatches)
      || r.expectedUpstreamDispatches < 0
      || !Number.isFinite(r.actualUpstreamDispatches)
      || r.actualUpstreamDispatches < 0
    ) {
      return {
        id: "T-09",
        verdict: "fail",
        thresholdLabel: "0 usage/terminal/dispatch anomalies",
        measuredLabel: "INVALID",
        ciLabel: "exact",
        value: null,
        ciLower: null,
        ciUpper: null,
        detail: `non-finite or negative correctness record on turn ${r.turnId}`,
      };
    }
    if (r.actualUsageRows < r.expectedUsageRows) missingUsage += r.expectedUsageRows - r.actualUsageRows;
    if (r.actualUsageRows > r.expectedUsageRows) duplicateUsage += r.actualUsageRows - r.expectedUsageRows;
    if (r.terminalEventCount < 1) missingTerminal += 1;
    if (r.terminalEventCount > 1) duplicateTerminal += r.terminalEventCount - 1;
    if (r.actualUpstreamDispatches < r.expectedUpstreamDispatches) {
      missingDispatch += r.expectedUpstreamDispatches - r.actualUpstreamDispatches;
    }
    if (r.actualUpstreamDispatches > r.expectedUpstreamDispatches) {
      duplicateDispatch += r.actualUpstreamDispatches - r.expectedUpstreamDispatches;
    }
  }

  const totalAnomalies =
    missingUsage + duplicateUsage + missingTerminal + duplicateTerminal + missingDispatch + duplicateDispatch;
  const pass =
    missingUsage <= t.t09MaxMissingUsageRows
    && duplicateUsage <= t.t09MaxDuplicateUsageRows
    && missingTerminal <= t.t09MaxMissingTerminalEvents
    && duplicateTerminal <= t.t09MaxDuplicateTerminalEvents
    && missingDispatch <= t.t09MaxMissingUpstreamDispatches
    && duplicateDispatch <= t.t09MaxDuplicateUpstreamDispatches;

  return {
    id: "T-09",
    verdict: pass ? "pass" : "fail",
    thresholdLabel: "0 usage/terminal/dispatch anomalies",
    measuredLabel: `${totalAnomalies} anomalies`,
    ciLabel: "exact",
    value: totalAnomalies,
    ciLower: null,
    ciUpper: null,
    detail: `missingUsage=${missingUsage} dupUsage=${duplicateUsage} missingTerm=${missingTerminal} dupTerm=${duplicateTerminal} missingDisp=${missingDispatch} dupDisp=${duplicateDispatch}`,
  };
}

export function analyzeSoakRun(input: SoakRunInput): SoakRunAnalysis {
  const digests = computeSoakDigests({
    plan: input.plan,
    thresholds: input.thresholds,
    buildInfo: input.buildInfo,
  });
  const invalidation = detectRunInvalidation(input);
  const arrivalRates = input.observedSegmentArrivals
    ? evaluateArrivalRates(input.plan, input.observedSegmentArrivals, {
        timeScale: input.arrivalTimeScale ?? 1,
      })
    : null;

  const phaseBySegment = new Map(input.plan.segments.map((seg) => [seg.id, seg.phase]));
  const normalizedSamples = input.samples.map((s) =>
    s.phase !== undefined ? s : { ...s, phase: phaseBySegment.get(s.segment) },
  );
  const rustSamples = normalizedSamples.filter((s) => s.engine === "rust");
  const tsSamples = normalizedSamples.filter((s) => s.engine === "ts");

  const t01 = evaluateT01(rustSamples, input.thresholds);
  const t02 = evaluateT02(rustSamples, tsSamples, input.thresholds);
  const t03 = evaluateT03(rustSamples, tsSamples, input.thresholds);
  const { evaluation: t04, theilSen } = evaluateT04(rustSamples, input.thresholds);
  const t05 = evaluateT05(rustSamples, input.thresholds);
  const t06 = evaluateT06(rustSamples, input.thresholds);

  const requestLatency = circularBlockBootstrapP95Ratio(
    input.latencies
      .filter((l) => l.engine === "rust" && l.kind === "request")
      .map((l) => ({ tsMs: l.tsMs, value: l.overheadMs })),
    input.latencies
      .filter((l) => l.engine === "ts" && l.kind === "request")
      .map((l) => ({ tsMs: l.tsMs, value: l.overheadMs })),
    {
      blockDurationMs: input.thresholds.bootstrapBlockDurationMs,
      minBlocks: input.thresholds.bootstrapMinBlocks,
      replicates: input.thresholds.bootstrapReplicates,
      confidenceLevel: input.thresholds.bootstrapConfidenceLevel,
      seed: input.thresholds.bootstrapSeed,
    },
  );
  const chunkLatency = circularBlockBootstrapP95Ratio(
    input.latencies
      .filter((l) => l.engine === "rust" && l.kind === "chunk")
      .map((l) => ({ tsMs: l.tsMs, value: l.overheadMs })),
    input.latencies
      .filter((l) => l.engine === "ts" && l.kind === "chunk")
      .map((l) => ({ tsMs: l.tsMs, value: l.overheadMs })),
    {
      blockDurationMs: input.thresholds.bootstrapBlockDurationMs,
      minBlocks: input.thresholds.bootstrapMinBlocks,
      replicates: input.thresholds.bootstrapReplicates,
      confidenceLevel: input.thresholds.bootstrapConfidenceLevel,
      seed: input.thresholds.bootstrapSeed + 1,
    },
  );

  const t07 = evaluateLatencyCriterion("T-07", requestLatency, input.thresholds.t07MaxRequestOverheadP95Ratio);
  const t08 = evaluateLatencyCriterion("T-08", chunkLatency, input.thresholds.t08MaxChunkOverheadP95Ratio);
  const t09 = evaluateT09(input.correctness, input.thresholds);

  const criteria: Record<CriterionId, CriterionEvaluation> = {
    "T-01": t01,
    "T-02": t02,
    "T-03": t03,
    "T-04": t04,
    "T-05": t05,
    "T-06": t06,
    "T-07": t07,
    "T-08": t08,
    "T-09": t09,
  };

  const shadowReplay = input.shadowReplayCells
    ? evaluateShadowReplayCells(input.shadowReplayCells, input.thresholds.shadowReplay)
    : null;

  let verdict: OverallVerdict = "pass";
  if (invalidation.invalid) {
    verdict = "INVALID";
  } else {
    const verdicts = Object.values(criteria).map((c) => c.verdict);
    if (shadowReplay) verdicts.push(shadowReplay.verdict);
    if (verdicts.includes("fail")) verdict = "fail";
    else if (verdicts.includes("inconclusive") || arrivalRates?.anyUnderAchieved) verdict = "inconclusive";
  }

  return {
    runId: input.runId,
    order: input.order,
    sidecarMode: input.sidecarMode,
    digests,
    invalidation,
    arrivalRates,
    criteria,
    theilSen,
    requestLatency,
    chunkLatency,
    shadowReplay,
    verdict,
  };
}

export const ALL_CRITERIA_IDS: readonly CriterionId[] = [
  "T-01",
  "T-02",
  "T-03",
  "T-04",
  "T-05",
  "T-06",
  "T-07",
  "T-08",
  "T-09",
];

export function analyzeSoakPair(input: SoakPairInput): SoakPairAnalysis {
  const run1 = analyzeSoakRun(input.run1);
  const run2 = analyzeSoakRun(input.run2);
  const disagreements: string[] = [];

  const hasCrossoverOrder = input.run1.order === "ts-first" && input.run2.order === "rust-first";
  const digestsMatch = run1.digests.bundleDigest === run2.digests.bundleDigest;

  const criteriaSummary = {} as Record<CriterionId, CrossRunCriterionSummary>;
  for (const id of ALL_CRITERIA_IDS) {
    const r1 = run1.criteria[id].verdict;
    const r2 = run2.criteria[id].verdict;
    const consistent = r1 === r2;
    if (!consistent) disagreements.push(`${id}: run1=${r1}, run2=${r2}`);
    const combinedVerdict: CriterionVerdict = consistent ? r1 : "inconclusive";
    criteriaSummary[id] = { id, run1Verdict: r1, run2Verdict: r2, consistent, combinedVerdict };
  }

  if (Boolean(run1.shadowReplay) !== Boolean(run2.shadowReplay)) {
    disagreements.push(
      `shadow-replay: asymmetric presence (run1=${Boolean(run1.shadowReplay)}, run2=${Boolean(run2.shadowReplay)})`,
    );
  } else if (run1.shadowReplay && run2.shadowReplay && run1.shadowReplay.verdict !== run2.shadowReplay.verdict) {
    disagreements.push(`shadow-replay: run1=${run1.shadowReplay.verdict}, run2=${run2.shadowReplay.verdict}`);
  }
  if (run1.verdict !== run2.verdict && run1.verdict !== "INVALID" && run2.verdict !== "INVALID") {
    disagreements.push(`overall: run1=${run1.verdict}, run2=${run2.verdict}`);
  }

  const hasAgreedFailure =
    ALL_CRITERIA_IDS.some((id) => criteriaSummary[id].combinedVerdict === "fail")
    || (run1.shadowReplay?.verdict === "fail" && run2.shadowReplay?.verdict === "fail");

  let verdict: OverallVerdict;
  if (!hasCrossoverOrder) {
    disagreements.push(`invalid_abba_order (run1=${input.run1.order}, run2=${input.run2.order})`);
    verdict = "INVALID";
  } else if (!digestsMatch) {
    disagreements.push("pinned_digest_mismatch_between_run1_and_run2");
    verdict = "INVALID";
  } else if (run1.verdict === "INVALID" || run2.verdict === "INVALID") {
    verdict = "INVALID";
  } else if (hasAgreedFailure) {
    verdict = "fail";
  } else if (disagreements.length > 0) {
    verdict = "inconclusive";
  } else if (run1.verdict === "pass" && run2.verdict === "pass") {
    verdict = "pass";
  } else {
    verdict = "inconclusive";
  }

  return {
    digests: run1.digests,
    run1,
    run2,
    crossRunConsistent: verdict !== "INVALID" && disagreements.length === 0,
    disagreements,
    criteriaSummary,
    verdict,
  };
}
