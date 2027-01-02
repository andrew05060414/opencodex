import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { repoPath, repoRoot } from "../helpers/repo-root";
import {
  analyzeSoakPair,
  analyzeSoakRun,
  circularBlockBootstrapP95Ratio,
  detectRunInvalidation,
  evaluateShadowReplayCells,
  loadDefaultThresholds,
  parseSoakJsonl,
  theilSenSlopeWithCi,
  type SoakRunInput,
} from "../../native/ocx-e2e/soak/analyze";
import {
  auditReleaseExclusionGuard,
  buildCleanBaselineSoakPair,
  buildCleanBaselineSoakRun,
  DEFAULT_SYNTHETIC_BUILD_INFO,
  injectSeededFault,
  scanReleaseContentForFaultLeak,
  SEEDED_FAULT_IDS,
  verifyAllSeededFaults,
} from "../../native/ocx-e2e/soak/faults";
import {
  encodeSoakRunToJsonl,
  generateD14Report,
  verifyReportMatchesRawData,
} from "../../native/ocx-e2e/soak/d14-report";
import {
  computeSoakDigests,
  createSeededPrng,
  evaluateArrivalRates,
  generateOpenLoopSchedule,
  loadDefaultSoakPlan,
  REQUIRED_SOAK_SEGMENTS,
  validateSoakPlan,
} from "../../native/ocx-e2e/soak/workload-plan";

const MIB = 1024 * 1024;

function cloneRunForMutation(run: SoakRunInput): SoakRunInput {
  return {
    ...run,
    plan: { ...run.plan, segments: run.plan.segments.map((s) => ({ ...s })), sharedEngineEnv: { ...run.plan.sharedEngineEnv } },
    thresholds: { ...run.thresholds, shadowReplay: { ...run.thresholds.shadowReplay } },
    samples: run.samples.map((s) => ({ ...s })),
    latencies: run.latencies.map((l) => ({ ...l })),
    correctness: run.correctness.map((c) => ({ ...c })),
    shadowReplayCells: run.shadowReplayCells?.map((c) => ({
      ...c,
      unresolvedMismatchFingerprints: [...c.unresolvedMismatchFingerprints],
    })),
    observedSegmentArrivals: run.observedSegmentArrivals ? { ...run.observedSegmentArrivals } : undefined,
  };
}

describe("P17-10 open-loop soak workload plan", () => {
  test("default plan covers all 10 segments, explicit sidecar mode, loopback policy, and pinned digests", () => {
    const plan = loadDefaultSoakPlan();
    const thresholds = loadDefaultThresholds();
    expect(validateSoakPlan(plan)).toEqual({ valid: true, errors: [] });
    expect(plan.segments.map((s) => s.id)).toEqual([...REQUIRED_SOAK_SEGMENTS]);
    expect(plan.sidecarMode).toBe("off");
    expect(validateSoakPlan({ ...plan, sidecarMode: "on" }).valid).toBe(true);
    expect(plan.upstreamPolicy.externalNetworkAllowed).toBe(false);
    expect(plan.upstreamPolicy.loopbackOnly).toBe(true);

    const d1 = computeSoakDigests({ plan, thresholds, buildInfo: DEFAULT_SYNTHETIC_BUILD_INFO });
    const d2 = computeSoakDigests({ plan, thresholds, buildInfo: DEFAULT_SYNTHETIC_BUILD_INFO });
    const dSidecarOn = computeSoakDigests({
      plan: { ...plan, sidecarMode: "on" },
      thresholds,
      buildInfo: DEFAULT_SYNTHETIC_BUILD_INFO,
    });
    expect(d1).toEqual(d2);
    expect(d1.planDigest).toMatch(/^[0-9a-f]{64}$/);
    expect(d1.thresholdsDigest).toMatch(/^[0-9a-f]{64}$/);
    expect(d1.buildDigest).toMatch(/^[0-9a-f]{64}$/);
    expect(d1.planDigest).not.toBe(dSidecarOn.planDigest);
    expect(d1.bundleDigest).not.toBe(dSidecarOn.bundleDigest);
  });

  test("seeded open-loop schedule is deterministic and flags under-achieved arrival rates", () => {
    const plan = loadDefaultSoakPlan();
    const scheduleA = generateOpenLoopSchedule(plan, { timeScale: 0.001, maxEventsPerSegment: 30 });
    const scheduleB = generateOpenLoopSchedule(plan, { timeScale: 0.001, maxEventsPerSegment: 30 });
    const scheduleOtherSeed = generateOpenLoopSchedule(
      { ...plan, seed: plan.seed + 7 },
      { timeScale: 0.001, maxEventsPerSegment: 30 },
    );
    expect(scheduleA).toEqual(scheduleB);
    expect(scheduleA.length).toBeGreaterThan(50);
    expect(scheduleA).not.toEqual(scheduleOtherSeed);

    const fullCounts: Partial<Record<(typeof REQUIRED_SOAK_SEGMENTS)[number], number>> = {};
    for (const seg of plan.segments) {
      const activeMs = seg.durationMs - (seg.postBurstRecoveryCooldownMs ?? 0);
      fullCounts[seg.id] = Math.round(seg.targetArrivalRateRps * (activeMs / 1000));
    }
    const okRates = evaluateArrivalRates(plan, fullCounts);
    expect(okRates.anyUnderAchieved).toBe(false);

    const degraded = { ...fullCounts, heavy_tools: Math.floor((fullCounts.heavy_tools ?? 0) * 0.7) };
    const flagged = evaluateArrivalRates(plan, degraded);
    expect(flagged.anyUnderAchieved).toBe(true);
    expect(flagged.underAchievedSegments).toEqual(["heavy_tools"]);

    const nanRate = evaluateArrivalRates(plan, { ...fullCounts, heavy_tools: Number.NaN });
    expect(nanRate.anyUnderAchieved).toBe(true);
    expect(nanRate.underAchievedSegments).toContain("heavy_tools");
    expect(() => evaluateArrivalRates(plan, fullCounts, { timeScale: Number.NaN })).toThrow(RangeError);
  });

  test("plan validation rejects missing segments, non-loopback upstreams, and Rust-only tuning env vars", () => {
    const plan = loadDefaultSoakPlan();
    const missingSeg = { ...plan, segments: plan.segments.filter((s) => s.id !== "remote_link") };
    expect(validateSoakPlan(missingSeg).valid).toBe(false);
    expect(validateSoakPlan(missingSeg).errors.some((e) => e.includes("remote_link"))).toBe(true);

    const externalUpstream = {
      ...plan,
      segments: plan.segments.map((s) =>
        s.id === "steady_stream" ? { ...s, upstreamEndpoint: "https://api.openai.com/v1/responses" } : s,
      ),
    };
    expect(validateSoakPlan(externalUpstream).valid).toBe(false);
    expect(validateSoakPlan(externalUpstream).errors.some((e) => e.includes("synthetic loopback"))).toBe(true);

    const rustEnvLeak = validateSoakPlan(plan, { OCX_RUST_TIMEOUT_MS: "5000", TOKIO_WORKER_THREADS: "16" });
    expect(rustEnvLeak.valid).toBe(false);
    expect(rustEnvLeak.errors.some((e) => e.includes("OCX_RUST_TIMEOUT_MS"))).toBe(true);
    expect(rustEnvLeak.errors.some((e) => e.includes("TOKIO_WORKER_THREADS"))).toBe(true);

    const asymmetricEngineEnv = validateSoakPlan({
      ...plan,
      engineEnv: {
        ts: { OPENCODEX_KEEPALIVE_MS: "30000" },
        rust: { OPENCODEX_KEEPALIVE_MS: "90000" },
      },
    });
    expect(asymmetricEngineEnv.valid).toBe(false);
    expect(asymmetricEngineEnv.errors.some((e) => e.includes("identical"))).toBe(true);
  });
});

describe("P17-11 statistical engine, invalidation, cross-run, and D14 report", () => {
  test("Theil-Sen slope and Sen 1968 CI are exact, outlier-resistant, zero-safe, and guard small N", () => {
    const linear = Array.from({ length: 24 }, (_, i) => ({ x: 6 + i * 0.25, y: 40 + 1.5 * i * 0.25 }));
    const resLinear = theilSenSlopeWithCi(linear);
    expect(resLinear.valid).toBe(true);
    expect(resLinear.slope).toBeCloseTo(1.5, 10);
    expect(resLinear.ciLower).toBeCloseTo(1.5, 10);
    expect(resLinear.ciUpper).toBeCloseTo(1.5, 10);

    const withOutliers = linear.map((pt, i) => (i === 5 ? { ...pt, y: pt.y + 400 } : i === 18 ? { ...pt, y: pt.y - 300 } : pt));
    const resOutlier = theilSenSlopeWithCi(withOutliers);
    expect(resOutlier.valid).toBe(true);
    expect(Math.abs(resOutlier.slope - 1.5)).toBeLessThan(0.05);

    const flat = Array.from({ length: 15 }, (_, i) => ({ x: 6 + i * 0.1, y: 42.0 }));
    const resFlat = theilSenSlopeWithCi(flat);
    expect(resFlat.valid).toBe(true);
    expect(resFlat.slope).toBe(0);
    expect(resFlat.ciLower).toBe(0);
    expect(resFlat.ciUpper).toBe(0);

    const tooSmall = Array.from({ length: 8 }, (_, i) => ({ x: 6 + i, y: 40 + i }));
    expect(theilSenSlopeWithCi(tooSmall).valid).toBe(false);
  });

  test("T-04 filters out pre-6h warmup drift and returns inconclusive when CI straddles 1.0 MiB/h", () => {
    const clean = buildCleanBaselineSoakRun();
    for (const s of clean.samples) {
      if (s.engine === "rust" && s.tsMs < 6 * 3_600_000) {
        s.rssBytes += Math.round((s.tsMs / 3_600_000) * 8 * MIB);
      }
    }
    const warmupIgnored = analyzeSoakRun(clean);
    expect(warmupIgnored.criteria["T-04"].verdict).toBe("pass");

    const straddle = buildCleanBaselineSoakRun();
    const prng = createSeededPrng(9911);
    const startMs = Math.min(...straddle.samples.filter((s) => s.engine === "rust").map((s) => s.tsMs));
    const cutoff = startMs + 6 * 3_600_000;
    for (const s of straddle.samples) {
      if (s.engine === "rust" && s.phase === "idle_final" && s.tsMs >= cutoff) {
        const hours = (s.tsMs - cutoff) / 3_600_000;
        const noise = (prng.nextFloat() - 0.5) * 1.4;
        s.rssBytes += Math.round((hours * 1.0 + noise) * MIB);
      }
    }
    const straddleRes = analyzeSoakRun(straddle);
    expect(straddleRes.theilSen.valid).toBe(true);
    expect(straddleRes.theilSen.ciLower).toBeLessThanOrEqual(1.0);
    expect(straddleRes.theilSen.ciUpper).toBeGreaterThan(1.0);
    expect(straddleRes.criteria["T-04"].verdict).toBe("inconclusive");
    expect(straddleRes.verdict).toBe("inconclusive");
  });

  test("circular time-block bootstrap p95 ratio CI is deterministic and separates pass vs fail", () => {
    const makeStream = (base: number, jitterSeed: number, blocks = 24) => {
      const prng = createSeededPrng(jitterSeed);
      const pts: Array<{ tsMs: number; value: number }> = [];
      for (let b = 0; b < blocks; b += 1) {
        for (let i = 0; i < 6; i += 1) {
          pts.push({ tsMs: b * 60_000 + i * 4000, value: base + prng.nextFloat() * 0.2 });
        }
      }
      return pts;
    };
    const tsPts = makeStream(10.0, 101);
    const rustFast = makeStream(9.5, 202);
    const rustSlow = makeStream(13.0, 303);

    const opts = { blockDurationMs: 60_000, minBlocks: 20, replicates: 2000, confidenceLevel: 0.95, seed: 42 };
    const passA = circularBlockBootstrapP95Ratio(rustFast, tsPts, opts);
    const passB = circularBlockBootstrapP95Ratio(rustFast, tsPts, opts);
    expect(passA).toEqual(passB);
    expect(passA.valid).toBe(true);
    expect(passA.ciUpper).toBeLessThanOrEqual(1.1);

    const failRes = circularBlockBootstrapP95Ratio(rustSlow, tsPts, opts);
    expect(failRes.valid).toBe(true);
    expect(failRes.ciLower).toBeGreaterThan(1.1);
  });

  test("T-07 and T-08 output inconclusive (never pass) when CI straddles 1.10 or time blocks are insufficient", () => {
    const run = buildCleanBaselineSoakRun();
    const prng = createSeededPrng(777);
    for (const l of run.latencies) {
      const blockIdx = Math.floor(l.tsMs / 60_000);
      if (l.kind === "request") {
        if (l.engine === "ts") {
          l.overheadMs = 10.0 + prng.nextFloat() * 0.05;
        } else {
          const swing = blockIdx < 2 ? 11.6 : 10.6;
          l.overheadMs = swing + prng.nextFloat() * 0.05;
        }
      } else {
        if (l.engine === "ts") {
          l.overheadMs = 1.0 + prng.nextFloat() * 0.005;
        } else {
          const swing = blockIdx < 2 ? 1.16 : 1.06;
          l.overheadMs = swing + prng.nextFloat() * 0.005;
        }
      }
    }
    const straddle = analyzeSoakRun(run);
    expect(straddle.requestLatency.valid).toBe(true);
    expect(straddle.requestLatency.ciLower).toBeLessThanOrEqual(1.1);
    expect(straddle.requestLatency.ciUpper).toBeGreaterThan(1.1);
    expect(straddle.criteria["T-07"].verdict).toBe("inconclusive");
    expect(straddle.chunkLatency.valid).toBe(true);
    expect(straddle.chunkLatency.ciLower).toBeLessThanOrEqual(1.1);
    expect(straddle.chunkLatency.ciUpper).toBeGreaterThan(1.1);
    expect(straddle.criteria["T-08"].verdict).toBe("inconclusive");
    expect(straddle.verdict).toBe("inconclusive");

    const fewBlocks = circularBlockBootstrapP95Ratio(
      Array.from({ length: 25 }, (_, i) => ({ tsMs: i * 1000, value: 1.0 })),
      Array.from({ length: 25 }, (_, i) => ({ tsMs: i * 1000, value: 1.0 })),
      { blockDurationMs: 60_000, minBlocks: 20, replicates: 2000, confidenceLevel: 0.95, seed: 1 },
    );
    expect(fewBlocks.valid).toBe(false);
    expect(fewBlocks.reason).toContain("insufficient_time_blocks");
  });

  test("all T-01..T-09 pass on clean baseline and fail individually when each criterion boundary is broken", () => {
    const baseline = buildCleanBaselineSoakRun();
    const cleanAnalysis = analyzeSoakRun(baseline);
    expect(cleanAnalysis.verdict).toBe("pass");
    for (const id of ["T-01", "T-02", "T-03", "T-04", "T-05", "T-06", "T-07", "T-08", "T-09"] as const) {
      expect(cleanAnalysis.criteria[id].verdict).toBe("pass");
    }

    const t02Fail = cloneRunForMutation(baseline);
    for (const s of t02Fail.samples) {
      if (s.engine === "rust" && s.phase === "steady") s.rssBytes = Math.round(92 * MIB);
    }
    expect(analyzeSoakRun(t02Fail).criteria["T-02"].verdict).toBe("fail");

    const t03Fail = cloneRunForMutation(baseline);
    const burst = t03Fail.samples.find((s) => s.engine === "rust" && s.phase === "burst")!;
    burst.rssBytes = Math.round(240 * MIB);
    expect(analyzeSoakRun(t03Fail).criteria["T-03"].verdict).toBe("fail");

    const t06ThreadsFail = cloneRunForMutation(baseline);
    for (const s of t06ThreadsFail.samples) {
      if (s.engine === "rust" && s.phase === "idle_final") s.threadCount += 4;
    }
    expect(analyzeSoakRun(t06ThreadsFail).criteria["T-06"].verdict).toBe("fail");

    const t09TerminalFail = cloneRunForMutation(baseline);
    const rustTurn = t09TerminalFail.correctness.find((c) => c.engine === "rust")!;
    rustTurn.terminalEventCount = 2;
    expect(analyzeSoakRun(t09TerminalFail).criteria["T-09"].verdict).toBe("fail");

    const t09NegativeFail = cloneRunForMutation(baseline);
    const negTurn = t09NegativeFail.correctness.find((c) => c.engine === "rust")!;
    negTurn.expectedUsageRows = -1;
    negTurn.actualUsageRows = -1;
    expect(analyzeSoakRun(t09NegativeFail).criteria["T-09"].verdict).toBe("fail");

    const t05OutsideWindow = cloneRunForMutation(baseline);
    for (const s of t05OutsideWindow.samples) {
      if (s.engine === "rust" && s.phase === "recovery") {
        s.phase = "steady";
        s.rssBytes += Math.round(40 * MIB);
      } else if (s.engine === "rust" && s.segment === "acp_sdk") {
        s.phase = "recovery";
      }
    }
    expect(analyzeSoakRun(t05OutsideWindow).criteria["T-05"].verdict).toBe("inconclusive");

    const omittedPhaseWarmup = cloneRunForMutation(baseline);
    for (const s of omittedPhaseWarmup.samples) {
      if (s.engine === "rust" && s.segment === "steady_stream") {
        delete s.phase;
        s.rssBytes = Math.round(180 * MIB);
      }
    }
    expect(analyzeSoakRun(omittedPhaseWarmup).criteria["T-02"].verdict).toBe("pass");
  });

  test("run invalidation marks missing samples, sampler interruption, host sleep gaps, and clock regressions INVALID", () => {
    const base = buildCleanBaselineSoakRun();

    const missingSample = cloneRunForMutation(base);
    missingSample.samples = missingSample.samples.filter((s) => !(s.engine === "ts" && s.seq === 50));
    expect(analyzeSoakRun(missingSample).verdict).toBe("INVALID");
    expect(detectRunInvalidation(missingSample).reasons.some((r) => r.includes("missing_sample"))).toBe(true);

    const sleepGap = cloneRunForMutation(base);
    for (const s of sleepGap.samples) {
      if (s.engine === "rust" && s.seq >= 80) s.tsMs += 45_000;
    }
    expect(analyzeSoakRun(sleepGap).verdict).toBe("INVALID");
    expect(detectRunInvalidation(sleepGap).reasons.some((r) => r.includes("host_sleep_gap"))).toBe(true);

    const clockBackward = cloneRunForMutation(base);
    const target = clockBackward.samples.find((s) => s.engine === "rust" && s.seq === 25)!;
    target.tsMs -= 15_000;
    expect(analyzeSoakRun(clockBackward).verdict).toBe("INVALID");
    expect(detectRunInvalidation(clockBackward).reasons.some((r) => r.includes("non_monotonic_timestamp"))).toBe(true);

    const corruptLatency = cloneRunForMutation(base);
    corruptLatency.latencies[0]!.overheadMs = Number.NaN;
    expect(analyzeSoakRun(corruptLatency).verdict).toBe("INVALID");
    expect(detectRunInvalidation(corruptLatency).reasons.some((r) => r.includes("invalid_latency_record"))).toBe(true);
  });

  test("cross-run AB/BA consistency passes on agreement, rejects non-crossover order, and never cherry-picks disagreements", () => {
    const cleanPair = buildCleanBaselineSoakPair();
    const okPair = analyzeSoakPair(cleanPair);
    expect(okPair.verdict).toBe("pass");
    expect(okPair.crossRunConsistent).toBe(true);

    const disagreePair = {
      run1: cleanPair.run1,
      run2: injectSeededFault(cleanPair.run2, "unclosed_idle_fd_leak"),
    };
    const disagreed = analyzeSoakPair(disagreePair);
    expect(disagreed.crossRunConsistent).toBe(false);
    expect(disagreed.verdict).toBe("inconclusive");
    expect(disagreed.criteriaSummary["T-06"].combinedVerdict).toBe("inconclusive");

    const sameOrder = analyzeSoakPair({
      run1: cleanPair.run1,
      run2: { ...cleanPair.run2, order: "ts-first" },
    });
    expect(sameOrder.verdict).toBe("INVALID");
    expect(sameOrder.crossRunConsistent).toBe(false);

    const asymmetricShadow = analyzeSoakPair({
      run1: cleanPair.run1,
      run2: { ...cleanPair.run2, shadowReplayCells: undefined },
    });
    expect(asymmetricShadow.crossRunConsistent).toBe(false);
    expect(asymmetricShadow.verdict).toBe("inconclusive");
  });

  test("shadow-replay cell completeness enforces zero-compared fail, unresolved-mismatch fail, and dropped>compared inconclusive", () => {
    const cfg = loadDefaultThresholds().shadowReplay;

    expect(evaluateShadowReplayCells([], cfg).verdict).toBe("fail");
    expect(
      evaluateShadowReplayCells(
        [{ cellId: "c1", protocol: "responses", provider: "openai", comparedTurns: 0, droppedTurns: 0, unresolvedMismatchFingerprints: [] }],
        cfg,
      ).verdict,
    ).toBe("fail");
    expect(
      evaluateShadowReplayCells(
        [{ cellId: "c2", protocol: "messages", provider: "anthropic", comparedTurns: 40, droppedTurns: 0, unresolvedMismatchFingerprints: ["down.events|/client/0|0|4|value"] }],
        cfg,
      ).verdict,
    ).toBe("fail");
    expect(
      evaluateShadowReplayCells(
        [{ cellId: "c3", protocol: "responses", provider: "gemini", comparedTurns: 10, droppedTurns: 11, unresolvedMismatchFingerprints: [] }],
        cfg,
      ).verdict,
    ).toBe("inconclusive");
    expect(
      evaluateShadowReplayCells(
        [{ cellId: "c4", protocol: "responses", provider: "openai", comparedTurns: 50, droppedTurns: 10, unresolvedMismatchFingerprints: [] }],
        cfg,
      ).verdict,
    ).toBe("pass");
    expect(
      evaluateShadowReplayCells(
        [{ cellId: "c5", protocol: "responses", provider: "openai", comparedTurns: Number.NaN, droppedTurns: Number.NaN, unresolvedMismatchFingerprints: [] }],
        cfg,
      ).verdict,
    ).toBe("fail");
    expect(
      evaluateShadowReplayCells(
        [{ cellId: "c6", protocol: "responses", provider: "openai", comparedTurns: 10, droppedTurns: -1, unresolvedMismatchFingerprints: [] }],
        cfg,
      ).verdict,
    ).toBe("fail");
  });

  test("D14 Markdown report generates from raw JSONL streams and passes verifyReportMatchesRawData", () => {
    const pair = buildCleanBaselineSoakPair();
    const rawJsonlPair = {
      run1: encodeSoakRunToJsonl(pair.run1),
      run2: encodeSoakRunToJsonl(pair.run2),
    };
    expect(parseSoakJsonl(rawJsonlPair.run1.samplesJsonl).length).toBe(pair.run1.samples.length);

    const reportMd = generateD14Report(rawJsonlPair);
    expect(reportMd).toContain("# D14 Soak & Shadow-Replay Evaluation Report");
    expect(reportMd).toContain("- overall_verdict: pass");
    expect(reportMd).toContain("## 3. Acceptance Criteria Matrix (T-01..T-09)");
    expect(reportMd).toContain("## 6. Shadow-Replay Cell Completeness");

    const verified = verifyReportMatchesRawData(reportMd, rawJsonlPair);
    expect(verified.ok).toBe(true);
    expect(verified.mismatches).toEqual([]);
  });

  test("verifyReportMatchesRawData detects hand-edited metrics, verdicts, weakened thresholds, and substituted raw data", () => {
    const pair = buildCleanBaselineSoakPair();
    const reportMd = generateD14Report(pair);

    const editedNumber = reportMd.replace("0.0000 MiB/h", "0.0001 MiB/h").replace(/\| T-02 \| ([^|]+) \| ([^|]+) \|/, "| T-02 | $1 | 0.1234x (10.00 / 81.00 MiB) |");
    const numberCheck = verifyReportMatchesRawData(editedNumber, pair);
    expect(numberCheck.ok).toBe(false);
    expect(numberCheck.mismatches.length).toBeGreaterThan(0);

    const editedVerdict = reportMd.replace("- overall_verdict: pass", "- overall_verdict: fail");
    expect(verifyReportMatchesRawData(editedVerdict, pair).ok).toBe(false);

    const substitutedPair = {
      run1: injectSeededFault(pair.run1, "orphaned_grandchild_pgrp"),
      run2: pair.run2,
    };
    const subCheck = verifyReportMatchesRawData(reportMd, substitutedPair);
    expect(subCheck.ok).toBe(false);
    expect(subCheck.mismatches.some((m) => m.includes("raw_data_sha256 mismatch"))).toBe(true);

    const weakened = {
      run1: { ...pair.run1, thresholds: { ...pair.run1.thresholds, t07MaxRequestOverheadP95Ratio: 1.5 } },
      run2: { ...pair.run2, thresholds: { ...pair.run2.thresholds, t07MaxRequestOverheadP95Ratio: 1.5 } },
    };
    const weakReport = generateD14Report(weakened);
    const weakCheck = verifyReportMatchesRawData(weakReport, weakened);
    expect(weakCheck.ok).toBe(false);
    expect(weakCheck.mismatches.some((m) => m.includes("t07 p95 ratio weakened"))).toBe(true);

    for (const override of [
      { hostSleepGapMs: 999_999_999 },
      { samplerMaxGapMultiplier: 1000 },
      { bootstrapBlockDurationMs: 1 },
      { t02MaxMemoryRatio: Number.NaN },
    ]) {
      const tampered = {
        run1: { ...pair.run1, thresholds: { ...pair.run1.thresholds, ...override } },
        run2: { ...pair.run2, thresholds: { ...pair.run2.thresholds, ...override } },
      };
      const tamperedReport = generateD14Report(tampered);
      expect(verifyReportMatchesRawData(tamperedReport, tampered).ok).toBe(false);
    }
  });
});

describe("P17-12 seeded fault verification and release-exclusion guard", () => {
  test("all 7 PRD 5.5 seeded faults trigger their exact expected failures and INVALID status", () => {
    const result = verifyAllSeededFaults();
    expect(result.baselinePassed).toBe(true);
    expect(result.outcomes.map((o) => o.faultId)).toEqual([...SEEDED_FAULT_IDS]);
    expect(result.allFaultsDetected).toBe(true);

    const byId = new Map(result.outcomes.map((o) => [o.faultId, o]));
    expect(byId.get("slow_memory_leak")?.actualFailedCriteria).toContain("T-04");
    expect(byId.get("post_burst_unfreed_buffer")?.actualFailedCriteria).toContain("T-05");
    expect(byId.get("orphaned_grandchild_pgrp")?.actualFailedCriteria).toContain("T-01");
    expect(byId.get("unclosed_idle_fd_leak")?.actualFailedCriteria).toContain("T-06");
    expect(byId.get("slow_relay_latency")?.actualFailedCriteria).toEqual(expect.arrayContaining(["T-07", "T-08"]));
    expect(byId.get("usage_and_dispatch_corruption")?.actualFailedCriteria).toContain("T-09");
    expect(byId.get("sampler_halt_gap")?.actualOverallVerdict).toBe("INVALID");
    expect(byId.get("sampler_halt_gap")?.invalidated).toBe(true);
  });

  test("release-exclusion guard passes on shipping release workflows/scripts/manifests and rejects fault leaks", () => {
    const audit = auditReleaseExclusionGuard(repoRoot());
    expect(audit.checkedFiles).toContain(".github/workflows/release.yml");
    expect(audit.checkedFiles).toContain(".github/workflows/release-ocx-child.yml");
    expect(audit.checkedFiles).toContain("package.json");
    expect(audit.checkedFiles).toContain("desktop/package.json");
    expect(audit.checkedFiles).toContain("desktop/scripts/build-local.ts");
    expect(audit.checkedFiles).toContain("native/Cargo.toml");
    expect(audit.clean).toBe(true);
    expect(audit.findings).toEqual([]);

    expect(
      scanReleaseContentForFaultLeak(".github/workflows/release.yml", "cargo build --release --features soak-faults").length,
    ).toBeGreaterThan(0);
    expect(
      scanReleaseContentForFaultLeak(".github/workflows/release.yml", "cargo build --release -F soak-faults").length,
    ).toBeGreaterThan(0);
    expect(
      scanReleaseContentForFaultLeak(".github/workflows/release.yml", "cargo build --release \\\n  --all-features").length,
    ).toBeGreaterThan(0);
    expect(
      scanReleaseContentForFaultLeak("scripts/build-standalone.ts", "OCX_SOAK_FAULT_INJECT=1").length,
    ).toBeGreaterThan(0);
    expect(
      scanReleaseContentForFaultLeak("native/ocx-host/Cargo.toml", '[features]\ndefault = ["soak-faults"]\n').length,
    ).toBeGreaterThan(0);
    expect(
      scanReleaseContentForFaultLeak(
        "desktop/src-tauri/Cargo.toml",
        '[dependencies]\nocx-host = { path = "../../native/ocx-host", features = ["soak-faults"] }\n',
      ).length,
    ).toBeGreaterThan(0);
    expect(
      scanReleaseContentForFaultLeak("package.json", JSON.stringify({ files: ["src", "native/ocx-e2e/soak"] })).length,
    ).toBeGreaterThan(0);
  });

  test("soak modules stay isolated from engine src/ and execute with zero real-network calls", () => {
    const soakDir = repoPath("native", "ocx-e2e", "soak");
    const tsFiles = readdirSync(soakDir).filter((name) => name.endsWith(".ts"));
    const p17Files = ["analyze.ts", "d14-report.ts", "faults.ts", "workload-plan.ts"];
    for (const file of p17Files) {
      expect(tsFiles).toContain(file);
    }

    for (const file of p17Files) {
      const source = readFileSync(join(soakDir, file), "utf8");
      for (const match of source.matchAll(/\b(?:from|import)\s*\(?\s*["']([^"'\n]+)["']/g)) {
        const spec = match[1]!;
        expect(spec.startsWith("node:") || spec.startsWith("./")).toBe(true);
      }
    }

    const originalFetch = globalThis.fetch;
    let fetchCalls = 0;
    globalThis.fetch = ((..._args: unknown[]) => {
      fetchCalls += 1;
      throw new Error("unexpected network fetch during soak simulation");
    }) as unknown as typeof fetch;
    try {
      const pair = buildCleanBaselineSoakPair();
      const reportMd = generateD14Report(pair);
      expect(verifyReportMatchesRawData(reportMd, pair).ok).toBe(true);
      expect(verifyAllSeededFaults(pair.run1).allFaultsDetected).toBe(true);
      expect(fetchCalls).toBe(0);
    } finally {
      globalThis.fetch = originalFetch;
    }
  });
});
