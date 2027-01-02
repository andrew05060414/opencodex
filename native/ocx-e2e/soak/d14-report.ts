import {
  ALL_CRITERIA_IDS,
  analyzeSoakPair,
  analyzeSoakRun,
  parseSoakJsonl,
  type CorrectnessRecord,
  type LatencyRecord,
  type SampleRecord,
  type ShadowReplayCell,
  type SoakPairAnalysis,
  type SoakPairInput,
  type SoakRunAnalysis,
  type SoakRunInput,
  type SoakThresholds,
} from "./analyze";
import {
  canonicalJson,
  sha256Hex,
  type SidecarMode,
  type SoakBuildInfo,
  type SoakSegmentId,
  type SoakWorkloadPlan,
} from "./workload-plan";

export interface RawSoakJsonlRun {
  runId: string;
  order: "ts-first" | "rust-first";
  sidecarMode: SidecarMode;
  plan: SoakWorkloadPlan;
  thresholds: SoakThresholds;
  buildInfo: SoakBuildInfo;
  samplesJsonl: string;
  latenciesJsonl: string;
  correctnessJsonl: string;
  observedSegmentArrivals?: Partial<Record<SoakSegmentId, number>>;
  arrivalTimeScale?: number;
  expectedSampleCountPerEngine?: number;
  shadowReplayCells?: ShadowReplayCell[];
  runtimeEnv?: Record<string, string | undefined>;
}

export interface ReportVerificationResult {
  ok: boolean;
  mismatches: string[];
  recomputedRawDataSha256: string;
  reportedRawDataSha256: string | null;
  recomputedBodySha256: string;
  reportedBodySha256: string | null;
}

export interface RawSoakJsonlPair {
  run1: RawSoakJsonlRun;
  run2: RawSoakJsonlRun;
}

export type ReportInput = SoakPairInput | SoakRunInput | RawSoakJsonlPair | RawSoakJsonlRun;

export function encodeSoakRunToJsonl(run: SoakRunInput): RawSoakJsonlRun {
  const toJsonl = <T>(rows: readonly T[]): string =>
    rows.length === 0 ? "" : `${rows.map((r) => JSON.stringify(r)).join("\n")}\n`;
  return {
    runId: run.runId,
    order: run.order,
    sidecarMode: run.sidecarMode,
    plan: run.plan,
    thresholds: run.thresholds,
    buildInfo: run.buildInfo,
    samplesJsonl: toJsonl(run.samples),
    latenciesJsonl: toJsonl(run.latencies),
    correctnessJsonl: toJsonl(run.correctness),
    observedSegmentArrivals: run.observedSegmentArrivals,
    arrivalTimeScale: run.arrivalTimeScale,
    expectedSampleCountPerEngine: run.expectedSampleCountPerEngine,
    shadowReplayCells: run.shadowReplayCells,
    runtimeEnv: run.runtimeEnv,
  };
}

export function decodeRawSoakJsonlRun(raw: RawSoakJsonlRun): SoakRunInput {
  return {
    runId: raw.runId,
    order: raw.order,
    sidecarMode: raw.sidecarMode,
    plan: raw.plan,
    thresholds: raw.thresholds,
    buildInfo: raw.buildInfo,
    samples: parseSoakJsonl<SampleRecord>(raw.samplesJsonl),
    latencies: parseSoakJsonl<LatencyRecord>(raw.latenciesJsonl),
    correctness: parseSoakJsonl<CorrectnessRecord>(raw.correctnessJsonl),
    observedSegmentArrivals: raw.observedSegmentArrivals,
    arrivalTimeScale: raw.arrivalTimeScale,
    expectedSampleCountPerEngine: raw.expectedSampleCountPerEngine,
    shadowReplayCells: raw.shadowReplayCells,
    runtimeEnv: raw.runtimeEnv,
  };
}

function normalizeReportInput(raw: ReportInput): SoakPairInput | SoakRunInput {
  if ("run1" in raw && "run2" in raw) {
    const run1 = "samplesJsonl" in raw.run1 ? decodeRawSoakJsonlRun(raw.run1) : raw.run1;
    const run2 = "samplesJsonl" in raw.run2 ? decodeRawSoakJsonlRun(raw.run2) : raw.run2;
    return { run1, run2 };
  }
  return "samplesJsonl" in raw ? decodeRawSoakJsonlRun(raw) : raw;
}

export function computeRawDataSha256(raw: ReportInput): string {
  return sha256Hex(canonicalJson(normalizeReportInput(raw)));
}

function isPairInput(input: SoakPairInput | SoakRunInput): input is SoakPairInput {
  return "run1" in input && "run2" in input;
}

function fmtMs(value: number): string {
  return Number.isFinite(value) ? `${value.toFixed(3)}ms` : "N/A";
}

function renderLatencyRows(label: string, run: SoakRunAnalysis): string[] {
  const rows: string[] = [];
  for (const [id, metric] of [
    ["T-07 (request)", run.requestLatency],
    ["T-08 (chunk)", run.chunkLatency],
  ] as const) {
    const ratioStr = metric.valid ? `${metric.pointRatio.toFixed(4)}x` : "N/A";
    const ciStr = metric.valid ? `[${metric.ciLower.toFixed(4)}, ${metric.ciUpper.toFixed(4)}]` : "N/A";
    rows.push(
      `| ${label} | ${id} | ${fmtMs(metric.tsSummary.p50)} / ${fmtMs(metric.tsSummary.p95)} / ${fmtMs(metric.tsSummary.p99)} / ${fmtMs(metric.tsSummary.max)} | ${fmtMs(metric.rustSummary.p50)} / ${fmtMs(metric.rustSummary.p95)} / ${fmtMs(metric.rustSummary.p99)} / ${fmtMs(metric.rustSummary.max)} | ${ratioStr} | ${ciStr} |`,
    );
  }
  return rows;
}

function renderArrivalRows(label: string, run: SoakRunAnalysis): string[] {
  if (!run.arrivalRates) return [`| ${label} | (not recorded) | - | - | - | - |`];
  return run.arrivalRates.segments.map(
    (s) =>
      `| ${label} | ${s.segment} | ${s.targetArrivalRateRps.toFixed(2)} | ${s.achievedRateRps.toFixed(2)} | ${(s.ratio * 100).toFixed(2)}% | ${s.underAchieved ? "UNDER_ACHIEVED" : "OK"} |`,
  );
}

function renderShadowRows(label: string, run: SoakRunAnalysis): string[] {
  if (!run.shadowReplay) return [`| ${label} | (not configured) | 0 | 0 | 0 | N/A |`];
  if (run.shadowReplay.cells.length === 0) return [`| ${label} | (empty) | 0 | 0 | 0 | fail |`];
  return run.shadowReplay.cells.map(
    (c) =>
      `| ${label} | ${c.cellId} (${c.protocol}/${c.provider}) | ${c.comparedTurns} | ${c.droppedTurns} | ${c.unresolvedCount} | ${c.verdict} |`,
  );
}

function renderPairReportBody(input: SoakPairInput, analysis: SoakPairAnalysis, rawDataSha256: string): string {
  const t = input.run1.thresholds;
  const lines: string[] = [
    "# D14 Soak & Shadow-Replay Evaluation Report",
    "",
    "## 1. Verdict & Run Integrity",
    `- overall_verdict: ${analysis.verdict}`,
    `- run1_verdict: ${analysis.run1.verdict} (order=${analysis.run1.order}, runId=${analysis.run1.runId})`,
    `- run2_verdict: ${analysis.run2.verdict} (order=${analysis.run2.order}, runId=${analysis.run2.runId})`,
    `- cross_run_consistent: ${analysis.crossRunConsistent}`,
    `- cross_run_disagreements: ${analysis.disagreements.length === 0 ? "none" : analysis.disagreements.join("; ")}`,
    `- sidecar_mode: ${analysis.run1.sidecarMode}`,
    `- run1_invalidation: ${analysis.run1.invalidation.invalid ? analysis.run1.invalidation.reasons.join("; ") : "none"}`,
    `- run2_invalidation: ${analysis.run2.invalidation.invalid ? analysis.run2.invalidation.reasons.join("; ") : "none"}`,
    "",
    "## 2. Provenance & Pinned Digests",
    `- plan_id: ${input.run1.plan.planId}`,
    `- plan_digest: ${analysis.digests.planDigest}`,
    `- thresholds_digest: ${analysis.digests.thresholdsDigest}`,
    `- build_digest: ${analysis.digests.buildDigest}`,
    `- bundle_digest: ${analysis.digests.bundleDigest}`,
    `- raw_data_sha256: ${rawDataSha256}`,
    `- warmup_hours: ${t.t04WarmupHours}`,
    `- bootstrap_replicates: ${t.bootstrapReplicates}`,
    `- bootstrap_block_duration_ms: ${t.bootstrapBlockDurationMs}`,
    `- bootstrap_seed: ${t.bootstrapSeed}`,
    "",
    "## 3. Acceptance Criteria Matrix (T-01..T-09)",
    "| Criterion | Threshold | Run 1 Measured | Run 1 CI | Run 1 | Run 2 Measured | Run 2 CI | Run 2 | Combined |",
    "| --- | --- | --- | --- | --- | --- | --- | --- | --- |",
  ];

  for (const id of ALL_CRITERIA_IDS) {
    const c1 = analysis.run1.criteria[id];
    const c2 = analysis.run2.criteria[id];
    const sum = analysis.criteriaSummary[id];
    lines.push(
      `| ${id} | ${c1.thresholdLabel} | ${c1.measuredLabel} | ${c1.ciLabel} | ${c1.verdict} | ${c2.measuredLabel} | ${c2.ciLabel} | ${c2.verdict} | ${sum.combinedVerdict} |`,
    );
  }

  lines.push(
    "",
    "## 4. Latency Overhead Breakdown (T-07 & T-08)",
    "| Run | Metric | TS p50/p95/p99/max | Rust p50/p95/p99/max | p95 Ratio | 95% CBB CI |",
    "| --- | --- | --- | --- | --- | --- |",
    ...renderLatencyRows("Run 1", analysis.run1),
    ...renderLatencyRows("Run 2", analysis.run2),
    "",
    "## 5. Open-Loop Arrival Rate Attainment",
    "| Run | Segment | Target RPS | Achieved RPS | Ratio | Status |",
    "| --- | --- | --- | --- | --- | --- |",
    ...renderArrivalRows("Run 1", analysis.run1),
    ...renderArrivalRows("Run 2", analysis.run2),
    "",
    "## 6. Shadow-Replay Cell Completeness",
    "| Run | Cell | Compared | Dropped | Unresolved | Verdict |",
    "| --- | --- | --- | --- | --- | --- |",
    ...renderShadowRows("Run 1", analysis.run1),
    ...renderShadowRows("Run 2", analysis.run2),
  );

  return lines.join("\n");
}

function renderSingleReportBody(input: SoakRunInput, analysis: SoakRunAnalysis, rawDataSha256: string): string {
  const t = input.thresholds;
  const lines: string[] = [
    "# D14 Soak & Shadow-Replay Evaluation Report",
    "",
    "## 1. Verdict & Run Integrity",
    `- overall_verdict: ${analysis.verdict}`,
    `- run1_verdict: ${analysis.verdict} (order=${analysis.order}, runId=${analysis.runId})`,
    `- sidecar_mode: ${analysis.sidecarMode}`,
    `- run1_invalidation: ${analysis.invalidation.invalid ? analysis.invalidation.reasons.join("; ") : "none"}`,
    "",
    "## 2. Provenance & Pinned Digests",
    `- plan_id: ${input.plan.planId}`,
    `- plan_digest: ${analysis.digests.planDigest}`,
    `- thresholds_digest: ${analysis.digests.thresholdsDigest}`,
    `- build_digest: ${analysis.digests.buildDigest}`,
    `- bundle_digest: ${analysis.digests.bundleDigest}`,
    `- raw_data_sha256: ${rawDataSha256}`,
    `- warmup_hours: ${t.t04WarmupHours}`,
    `- bootstrap_replicates: ${t.bootstrapReplicates}`,
    `- bootstrap_block_duration_ms: ${t.bootstrapBlockDurationMs}`,
    `- bootstrap_seed: ${t.bootstrapSeed}`,
    "",
    "## 3. Acceptance Criteria Matrix (T-01..T-09)",
    "| Criterion | Threshold | Measured | CI | Verdict |",
    "| --- | --- | --- | --- | --- |",
  ];

  for (const id of ALL_CRITERIA_IDS) {
    const c = analysis.criteria[id];
    lines.push(`| ${id} | ${c.thresholdLabel} | ${c.measuredLabel} | ${c.ciLabel} | ${c.verdict} |`);
  }

  lines.push(
    "",
    "## 4. Latency Overhead Breakdown (T-07 & T-08)",
    "| Run | Metric | TS p50/p95/p99/max | Rust p50/p95/p99/max | p95 Ratio | 95% CBB CI |",
    "| --- | --- | --- | --- | --- | --- |",
    ...renderLatencyRows("Run 1", analysis),
    "",
    "## 5. Open-Loop Arrival Rate Attainment",
    "| Run | Segment | Target RPS | Achieved RPS | Ratio | Status |",
    "| --- | --- | --- | --- | --- | --- |",
    ...renderArrivalRows("Run 1", analysis),
    "",
    "## 6. Shadow-Replay Cell Completeness",
    "| Run | Cell | Compared | Dropped | Unresolved | Verdict |",
    "| --- | --- | --- | --- | --- | --- |",
    ...renderShadowRows("Run 1", analysis),
  );

  return lines.join("\n");
}

export function generateD14Report(raw: ReportInput): string {
  const normalized = normalizeReportInput(raw);
  const rawDataSha256 = sha256Hex(canonicalJson(normalized));
  const body = isPairInput(normalized)
    ? renderPairReportBody(normalized, analyzeSoakPair(normalized), rawDataSha256)
    : renderSingleReportBody(normalized, analyzeSoakRun(normalized), rawDataSha256);
  const bodySha256 = sha256Hex(body);
  return `${body}\n\n## 7. Verification Footer\n- report_body_sha256: ${bodySha256}\n- raw_data_sha256: ${rawDataSha256}\n`;
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function checkImmutableThresholdPolicy(thresholds: SoakThresholds, label: string, mismatches: string[]): void {
  const numericChecks: ReadonlyArray<[string, unknown]> = [
    ["t01MaxResidualDescendants", thresholds.t01MaxResidualDescendants],
    ["t02MaxMemoryRatio", thresholds.t02MaxMemoryRatio],
    ["t03MaxPeakMemoryRatio", thresholds.t03MaxPeakMemoryRatio],
    ["t04MaxLeakSlopeMiBPerHour", thresholds.t04MaxLeakSlopeMiBPerHour],
    ["t04WarmupHours", thresholds.t04WarmupHours],
    ["t04MinIdleSamples", thresholds.t04MinIdleSamples],
    ["t05MaxRecoveryRatio", thresholds.t05MaxRecoveryRatio],
    ["t05RecoveryWindowMinutes", thresholds.t05RecoveryWindowMinutes],
    ["t06MaxFdDelta", thresholds.t06MaxFdDelta],
    ["t06MaxThreadDelta", thresholds.t06MaxThreadDelta],
    ["t07MaxRequestOverheadP95Ratio", thresholds.t07MaxRequestOverheadP95Ratio],
    ["t08MaxChunkOverheadP95Ratio", thresholds.t08MaxChunkOverheadP95Ratio],
    ["t09MaxDuplicateUsageRows", thresholds.t09MaxDuplicateUsageRows],
    ["t09MaxMissingUsageRows", thresholds.t09MaxMissingUsageRows],
    ["t09MaxMissingTerminalEvents", thresholds.t09MaxMissingTerminalEvents],
    ["t09MaxDuplicateTerminalEvents", thresholds.t09MaxDuplicateTerminalEvents],
    ["t09MaxDuplicateUpstreamDispatches", thresholds.t09MaxDuplicateUpstreamDispatches],
    ["t09MaxMissingUpstreamDispatches", thresholds.t09MaxMissingUpstreamDispatches],
    ["bootstrapReplicates", thresholds.bootstrapReplicates],
    ["bootstrapConfidenceLevel", thresholds.bootstrapConfidenceLevel],
    ["bootstrapMinBlocks", thresholds.bootstrapMinBlocks],
    ["bootstrapBlockDurationMs", thresholds.bootstrapBlockDurationMs],
    ["bootstrapSeed", thresholds.bootstrapSeed],
    ["samplerExpectedIntervalMs", thresholds.samplerExpectedIntervalMs],
    ["samplerMaxGapMultiplier", thresholds.samplerMaxGapMultiplier],
    ["hostSleepGapMs", thresholds.hostSleepGapMs],
    ["maxMissingSamples", thresholds.maxMissingSamples],
    ["shadowReplay.minComparedTurnsPerCell", thresholds.shadowReplay?.minComparedTurnsPerCell],
    ["shadowReplay.maxDroppedToComparedRatio", thresholds.shadowReplay?.maxDroppedToComparedRatio],
    ["shadowReplay.maxUnresolvedMismatchFingerprints", thresholds.shadowReplay?.maxUnresolvedMismatchFingerprints],
  ];

  let hasNonFinite = false;
  for (const [field, value] of numericChecks) {
    if (!isFiniteNumber(value)) {
      mismatches.push(`${label}: ${field} must be a finite number`);
      hasNonFinite = true;
    }
  }
  if (hasNonFinite) return;

  if (thresholds.t01MaxResidualDescendants < 0 || thresholds.t01MaxResidualDescendants > 0) {
    mismatches.push(`${label}: t01MaxResidualDescendants weakened`);
  }
  if (thresholds.t02MaxMemoryRatio <= 0 || thresholds.t02MaxMemoryRatio > 0.7) {
    mismatches.push(`${label}: t02MaxMemoryRatio weakened`);
  }
  if (thresholds.t03MaxPeakMemoryRatio <= 0 || thresholds.t03MaxPeakMemoryRatio > 1.0) {
    mismatches.push(`${label}: t03MaxPeakMemoryRatio weakened`);
  }
  if (thresholds.t04MaxLeakSlopeMiBPerHour < 0 || thresholds.t04MaxLeakSlopeMiBPerHour > 1.0) {
    mismatches.push(`${label}: t04MaxLeakSlopeMiBPerHour weakened`);
  }
  if (thresholds.t04WarmupHours < 6) mismatches.push(`${label}: t04WarmupHours < 6`);
  if (thresholds.t04MinIdleSamples < 10) mismatches.push(`${label}: t04MinIdleSamples < 10`);
  if (thresholds.t05MaxRecoveryRatio <= 0 || thresholds.t05MaxRecoveryRatio > 1.15) {
    mismatches.push(`${label}: t05MaxRecoveryRatio weakened`);
  }
  if (thresholds.t05RecoveryWindowMinutes <= 0 || thresholds.t05RecoveryWindowMinutes > 10) {
    mismatches.push(`${label}: t05RecoveryWindowMinutes out of (0, 10]`);
  }
  if (thresholds.t06MaxFdDelta > 0 || thresholds.t06MaxThreadDelta > 0) {
    mismatches.push(`${label}: t06 FD/thread non-increase weakened`);
  }
  if (thresholds.t07MaxRequestOverheadP95Ratio <= 0 || thresholds.t07MaxRequestOverheadP95Ratio > 1.1) {
    mismatches.push(`${label}: t07 p95 ratio weakened`);
  }
  if (thresholds.t08MaxChunkOverheadP95Ratio <= 0 || thresholds.t08MaxChunkOverheadP95Ratio > 1.1) {
    mismatches.push(`${label}: t08 p95 ratio weakened`);
  }
  if (
    thresholds.t09MaxDuplicateUsageRows < 0
    || thresholds.t09MaxDuplicateUsageRows > 0
    || thresholds.t09MaxMissingUsageRows < 0
    || thresholds.t09MaxMissingUsageRows > 0
    || thresholds.t09MaxMissingTerminalEvents < 0
    || thresholds.t09MaxMissingTerminalEvents > 0
    || thresholds.t09MaxDuplicateTerminalEvents < 0
    || thresholds.t09MaxDuplicateTerminalEvents > 0
    || thresholds.t09MaxDuplicateUpstreamDispatches < 0
    || thresholds.t09MaxDuplicateUpstreamDispatches > 0
    || thresholds.t09MaxMissingUpstreamDispatches < 0
    || thresholds.t09MaxMissingUpstreamDispatches > 0
  ) {
    mismatches.push(`${label}: t09 correctness anomaly ceiling weakened`);
  }
  if (thresholds.bootstrapReplicates < 2000) mismatches.push(`${label}: bootstrapReplicates < 2000`);
  if (thresholds.bootstrapMinBlocks < 20) mismatches.push(`${label}: bootstrapMinBlocks < 20`);
  if (thresholds.bootstrapBlockDurationMs < 60_000) {
    mismatches.push(`${label}: bootstrapBlockDurationMs < 60000`);
  }
  if (thresholds.bootstrapConfidenceLevel < 0.95 || thresholds.bootstrapConfidenceLevel >= 1) {
    mismatches.push(`${label}: bootstrapConfidenceLevel out of [0.95, 1)`);
  }
  if (thresholds.samplerExpectedIntervalMs <= 0 || thresholds.samplerExpectedIntervalMs > 10_000) {
    mismatches.push(`${label}: samplerExpectedIntervalMs weakened`);
  }
  if (thresholds.samplerMaxGapMultiplier <= 0 || thresholds.samplerMaxGapMultiplier > 2.5) {
    mismatches.push(`${label}: samplerMaxGapMultiplier weakened`);
  }
  if (thresholds.hostSleepGapMs <= 0 || thresholds.hostSleepGapMs > 30_000) {
    mismatches.push(`${label}: hostSleepGapMs weakened`);
  }
  if (thresholds.maxMissingSamples < 0 || thresholds.maxMissingSamples > 0) {
    mismatches.push(`${label}: maxMissingSamples > 0`);
  }
  if (
    thresholds.shadowReplay.minComparedTurnsPerCell < 1
    || thresholds.shadowReplay.maxUnresolvedMismatchFingerprints < 0
    || thresholds.shadowReplay.maxUnresolvedMismatchFingerprints > 0
    || thresholds.shadowReplay.maxDroppedToComparedRatio < 0
    || thresholds.shadowReplay.maxDroppedToComparedRatio > 1.0
  ) {
    mismatches.push(`${label}: shadowReplay completeness policy weakened`);
  }
}

function extractField(reportMd: string, key: string): string | null {
  const match = new RegExp(`^- ${key}: ([0-9a-f]{64})$`, "m").exec(reportMd);
  return match?.[1] ?? null;
}

export function verifyReportMatchesRawData(
  reportMd: string,
  raw: ReportInput,
): ReportVerificationResult {
  const normalized = normalizeReportInput(raw);
  const mismatches: string[] = [];
  if (isPairInput(normalized)) {
    checkImmutableThresholdPolicy(normalized.run1.thresholds, "run1.thresholds", mismatches);
    checkImmutableThresholdPolicy(normalized.run2.thresholds, "run2.thresholds", mismatches);
  } else {
    checkImmutableThresholdPolicy(normalized.thresholds, "thresholds", mismatches);
  }

  const expectedReport = generateD14Report(normalized);
  const recomputedRawDataSha256 = sha256Hex(canonicalJson(normalized));
  const reportedRawDataSha256 = extractField(reportMd, "raw_data_sha256");
  const recomputedBodySha256 = extractField(expectedReport, "report_body_sha256")!;
  const reportedBodySha256 = extractField(reportMd, "report_body_sha256");

  if (reportedRawDataSha256 !== recomputedRawDataSha256) {
    mismatches.push(
      `raw_data_sha256 mismatch (reported=${reportedRawDataSha256 ?? "missing"}, recomputed=${recomputedRawDataSha256})`,
    );
  }
  if (reportedBodySha256 !== recomputedBodySha256) {
    mismatches.push(
      `report_body_sha256 mismatch (reported=${reportedBodySha256 ?? "missing"}, recomputed=${recomputedBodySha256})`,
    );
  }

  const expectedLines = expectedReport.split("\n");
  const actualLines = reportMd.split("\n");
  const maxLines = Math.max(expectedLines.length, actualLines.length);
  for (let i = 0; i < maxLines; i += 1) {
    if (expectedLines[i] !== actualLines[i]) {
      mismatches.push(`line ${i + 1} differs: expected=${JSON.stringify(expectedLines[i] ?? "<EOF>")} actual=${JSON.stringify(actualLines[i] ?? "<EOF>")}`);
      if (mismatches.length >= 12) break;
    }
  }

  return {
    ok: mismatches.length === 0,
    mismatches,
    recomputedRawDataSha256,
    reportedRawDataSha256,
    recomputedBodySha256,
    reportedBodySha256,
  };
}
