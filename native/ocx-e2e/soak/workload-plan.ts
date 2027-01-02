import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";

export const REQUIRED_SOAK_SEGMENTS = [
  "idle_a",
  "steady_stream",
  "heavy_tools",
  "websocket",
  "large_payload",
  "failure_burst",
  "acp_sdk",
  "config_churn",
  "remote_link",
  "idle_b",
] as const;

export type SoakSegmentId = (typeof REQUIRED_SOAK_SEGMENTS)[number];
export type SidecarMode = "off" | "on";
export type SegmentPhase = "idle_initial" | "warmup" | "steady" | "burst" | "recovery" | "idle_final";

export interface SoakSegmentSpec {
  id: SoakSegmentId;
  kind: string;
  phase: SegmentPhase;
  durationMs: number;
  postBurstRecoveryCooldownMs?: number;
  targetArrivalRateRps: number;
  concurrencyCap: number;
  minAchievedRateRatio: number;
  payloadProfile: string;
  upstreamEndpoint: string;
}

export interface SoakUpstreamPolicy {
  externalNetworkAllowed: boolean;
  loopbackOnly: boolean;
  allowedHosts: string[];
}

export interface SoakWorkloadPlan {
  schemaVersion: 1;
  planId: string;
  seed: number;
  warmupHours: number;
  totalDurationHours: number;
  sidecarMode: SidecarMode;
  upstreamPolicy: SoakUpstreamPolicy;
  sharedEngineEnv: Record<string, string>;
  engineEnv?: {
    ts?: Record<string, string>;
    rust?: Record<string, string>;
  };
  segments: SoakSegmentSpec[];
}

export interface SoakBuildInfo {
  gitCommit: string;
  tsRuntimeVersion: string;
  rustBinarySha256: string;
  platform: string;
  arch: string;
}

export interface SoakPinnedDigests {
  planDigest: string;
  thresholdsDigest: string;
  buildDigest: string;
  bundleDigest: string;
}

export interface ScheduledArrival {
  index: number;
  segment: SoakSegmentId;
  offsetMs: number;
  payloadSeed: number;
}

export interface SegmentArrivalReport {
  segment: SoakSegmentId;
  durationMs: number;
  targetArrivalRateRps: number;
  expectedCount: number;
  achievedCount: number;
  achievedRateRps: number;
  ratio: number;
  minRequiredRatio: number;
  underAchieved: boolean;
}

export interface ArrivalRateSummary {
  segments: SegmentArrivalReport[];
  underAchievedSegments: SoakSegmentId[];
  anyUnderAchieved: boolean;
}

export interface PlanValidationResult {
  valid: boolean;
  errors: string[];
}

export interface SeededPrng {
  nextUint32(): number;
  nextFloat(): number;
  nextInt(maxExclusive: number): number;
  nextExponential(ratePerSecond: number): number;
}

const LOOPBACK_HOSTS = new Set(["127.0.0.1", "::1", "[::1]", "localhost"]);
const ALLOWED_PROTOCOLS = new Set(["http:", "ws:"]);

const RUST_ONLY_TUNING_ENV_PATTERNS: readonly RegExp[] = [
  /^OCX_RUST_/i,
  /^OPENCODEX_RUST_/i,
  /^RUST_PROXY_/i,
  /^OCX_HOST_(?:TIMEOUT|POOL|WORKER|KEEPALIVE|BUFFER|CONN|IDLE|RETRY|TUNING)/i,
  /^OCX_SOAK_RUST_/i,
  /^TOKIO_/i,
  /^HYPER_/i,
  /^REQWEST_/i,
];

function rotl32(x: number, k: number): number {
  return ((x << k) | (x >>> (32 - k))) >>> 0;
}

function splitMix32(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x9e3779b9) >>> 0;
    let z = state;
    z = Math.imul(z ^ (z >>> 16), 0x85ebca6b) >>> 0;
    z = Math.imul(z ^ (z >>> 13), 0xc2b2ae35) >>> 0;
    return (z ^ (z >>> 16)) >>> 0;
  };
}

export function createSeededPrng(seed: number): SeededPrng {
  const nextInit = splitMix32(Math.trunc(seed));
  let s0 = nextInit();
  let s1 = nextInit();
  let s2 = nextInit();
  let s3 = nextInit();
  if ((s0 | s1 | s2 | s3) === 0) s0 = 1;

  const nextUint32 = (): number => {
    const result = Math.imul(rotl32(Math.imul(s1, 5) >>> 0, 7), 9) >>> 0;
    const t = (s1 << 9) >>> 0;
    s2 ^= s0;
    s3 ^= s1;
    s1 ^= s2;
    s0 ^= s3;
    s2 ^= t;
    s3 = rotl32(s3, 11);
    return result;
  };

  const nextFloat = (): number => nextUint32() / 0x100000000;

  const nextInt = (maxExclusive: number): number => {
    if (!Number.isInteger(maxExclusive) || maxExclusive <= 0) {
      throw new RangeError("maxExclusive must be a positive integer");
    }
    const limit = Math.floor(0x100000000 / maxExclusive) * maxExclusive;
    let value = nextUint32();
    while (value >= limit) value = nextUint32();
    return value % maxExclusive;
  };

  const nextExponential = (ratePerSecond: number): number => {
    if (!Number.isFinite(ratePerSecond) || ratePerSecond <= 0) {
      throw new RangeError("ratePerSecond must be a positive finite number");
    }
    const u = Math.max(nextFloat(), 1 / 0x100000000);
    return -Math.log(u) / ratePerSecond;
  };

  return { nextUint32, nextFloat, nextInt, nextExponential };
}

function canonicalizeValue(value: unknown): unknown {
  if (value === null || typeof value !== "object") return value;
  if (Array.isArray(value)) return value.map(canonicalizeValue);
  const record = value as Record<string, unknown>;
  const sorted: Record<string, unknown> = {};
  for (const key of Object.keys(record).sort()) {
    const entry = record[key];
    if (entry !== undefined) sorted[key] = canonicalizeValue(entry);
  }
  return sorted;
}

export function canonicalJson(value: unknown): string {
  return JSON.stringify(canonicalizeValue(value));
}

export function sha256Hex(input: string | Uint8Array): string {
  return createHash("sha256").update(input).digest("hex");
}

export function computeSoakDigests(input: {
  plan: SoakWorkloadPlan;
  thresholds: unknown;
  buildInfo: SoakBuildInfo;
}): SoakPinnedDigests {
  const planDigest = sha256Hex(canonicalJson(input.plan));
  const thresholdsDigest = sha256Hex(canonicalJson(input.thresholds));
  const buildDigest = sha256Hex(canonicalJson(input.buildInfo));
  const bundleDigest = sha256Hex(canonicalJson({ planDigest, thresholdsDigest, buildDigest }));
  return { planDigest, thresholdsDigest, buildDigest, bundleDigest };
}

export function isRustOnlyTuningEnvKey(key: string): boolean {
  return RUST_ONLY_TUNING_ENV_PATTERNS.some((pattern) => pattern.test(key));
}

function isSyntheticLoopbackEndpoint(rawUrl: string): boolean {
  let parsed: URL;
  try {
    parsed = new URL(rawUrl);
  } catch {
    return false;
  }
  if (!ALLOWED_PROTOCOLS.has(parsed.protocol)) return false;
  return LOOPBACK_HOSTS.has(parsed.hostname.toLowerCase());
}

function collectEnvViolations(
  env: Record<string, string | undefined>,
  sourceLabel: string,
  errors: string[],
): void {
  for (const [key, value] of Object.entries(env)) {
    if (value === undefined) continue;
    if (isRustOnlyTuningEnvKey(key)) {
      errors.push(`${sourceLabel} contains forbidden Rust-only tuning/timeout env var: ${key}`);
    }
  }
}

function validateEngineEnvSymmetry(plan: SoakWorkloadPlan, errors: string[]): void {
  if (!plan.engineEnv) return;
  const tsEnv = plan.engineEnv.ts ?? {};
  const rustEnv = plan.engineEnv.rust ?? {};
  collectEnvViolations(tsEnv, "plan.engineEnv.ts", errors);
  collectEnvViolations(rustEnv, "plan.engineEnv.rust", errors);
  if (canonicalJson(tsEnv) !== canonicalJson(rustEnv)) {
    errors.push("plan.engineEnv.ts and plan.engineEnv.rust must be identical so both engines are measured equally");
  }
}

export function validateSoakPlan(
  plan: SoakWorkloadPlan,
  runtimeEnv: Record<string, string | undefined> = {},
): PlanValidationResult {
  const errors: string[] = [];

  if (plan.schemaVersion !== 1) errors.push(`unsupported schemaVersion: ${String(plan.schemaVersion)}`);
  if (!plan.planId || typeof plan.planId !== "string") errors.push("planId must be a non-empty string");
  if (!Number.isInteger(plan.seed)) errors.push("seed must be an integer");
  if (!Number.isFinite(plan.warmupHours) || plan.warmupHours < 6) {
    errors.push(`warmupHours must be >= 6 (got ${String(plan.warmupHours)})`);
  }
  if (!Number.isFinite(plan.totalDurationHours) || plan.totalDurationHours <= plan.warmupHours) {
    errors.push("totalDurationHours must exceed warmupHours");
  }
  if (plan.sidecarMode !== "off" && plan.sidecarMode !== "on") {
    errors.push(`sidecarMode must be "off" or "on" (got ${String(plan.sidecarMode)})`);
  }

  if (plan.upstreamPolicy.externalNetworkAllowed !== false) {
    errors.push("upstreamPolicy.externalNetworkAllowed must be false (synthetic local upstream only)");
  }
  if (plan.upstreamPolicy.loopbackOnly !== true) {
    errors.push("upstreamPolicy.loopbackOnly must be true");
  }
  for (const host of plan.upstreamPolicy.allowedHosts) {
    if (!LOOPBACK_HOSTS.has(host.toLowerCase())) {
      errors.push(`upstreamPolicy.allowedHosts contains non-loopback host: ${host}`);
    }
  }

  collectEnvViolations(plan.sharedEngineEnv, "plan.sharedEngineEnv", errors);
  collectEnvViolations(runtimeEnv, "runtimeEnv", errors);
  validateEngineEnvSymmetry(plan, errors);

  const seen = new Set<string>();
  let totalMs = 0;
  for (const seg of plan.segments) {
    if (seen.has(seg.id)) errors.push(`duplicate segment id: ${seg.id}`);
    seen.add(seg.id);
    if (!Number.isFinite(seg.durationMs) || seg.durationMs <= 0) {
      errors.push(`segment ${seg.id} durationMs must be positive`);
    }
    if (seg.postBurstRecoveryCooldownMs !== undefined) {
      if (
        !Number.isFinite(seg.postBurstRecoveryCooldownMs)
        || seg.postBurstRecoveryCooldownMs < 0
        || seg.postBurstRecoveryCooldownMs >= seg.durationMs
      ) {
        errors.push(`segment ${seg.id} postBurstRecoveryCooldownMs must be in [0, durationMs)`);
      }
    }
    if (seg.id === "large_payload") {
      const cooldown = seg.postBurstRecoveryCooldownMs;
      if (cooldown === undefined || !Number.isFinite(cooldown) || cooldown < 60_000 || cooldown > 600_000) {
        errors.push("segment large_payload must define postBurstRecoveryCooldownMs in [60000, 600000] for T-05");
      }
    }
    if (!Number.isFinite(seg.targetArrivalRateRps) || seg.targetArrivalRateRps < 0) {
      errors.push(`segment ${seg.id} targetArrivalRateRps must be >= 0`);
    }
    if (!Number.isInteger(seg.concurrencyCap) || seg.concurrencyCap < 1) {
      errors.push(`segment ${seg.id} concurrencyCap must be >= 1`);
    }
    if (!Number.isFinite(seg.minAchievedRateRatio) || seg.minAchievedRateRatio <= 0 || seg.minAchievedRateRatio > 1) {
      errors.push(`segment ${seg.id} minAchievedRateRatio must be in (0, 1]`);
    }
    if (!isSyntheticLoopbackEndpoint(seg.upstreamEndpoint)) {
      errors.push(`segment ${seg.id} upstreamEndpoint must be synthetic loopback http/ws URL: ${seg.upstreamEndpoint}`);
    }
    totalMs += seg.durationMs;
  }

  for (const requiredId of REQUIRED_SOAK_SEGMENTS) {
    if (!seen.has(requiredId)) errors.push(`missing required soak segment: ${requiredId}`);
  }

  const expectedTotalMs = plan.totalDurationHours * 3_600_000;
  if (Math.abs(totalMs - expectedTotalMs) > 1000) {
    errors.push(`segment durations sum to ${totalMs}ms, expected ${expectedTotalMs}ms`);
  }

  return { valid: errors.length === 0, errors };
}

export function generateOpenLoopSchedule(
  plan: SoakWorkloadPlan,
  options: { timeScale?: number; maxEventsPerSegment?: number } = {},
): ScheduledArrival[] {
  const timeScale = options.timeScale ?? 1;
  const maxEventsPerSegment = options.maxEventsPerSegment ?? Number.POSITIVE_INFINITY;
  if (!Number.isFinite(timeScale) || timeScale <= 0) {
    throw new RangeError("timeScale must be a positive finite number");
  }

  const prng = createSeededPrng(plan.seed);
  const arrivals: ScheduledArrival[] = [];
  let cursorMs = 0;
  let index = 0;

  for (const segment of plan.segments) {
    const segDurationMs = segment.durationMs * timeScale;
    const activeDurationMs = Math.max(0, segment.durationMs - (segment.postBurstRecoveryCooldownMs ?? 0)) * timeScale;
    if (segment.targetArrivalRateRps > 0 && activeDurationMs > 0) {
      let localMs = 0;
      let count = 0;
      while (count < maxEventsPerSegment) {
        const deltaMs = prng.nextExponential(segment.targetArrivalRateRps) * 1000;
        localMs += deltaMs;
        if (localMs >= activeDurationMs) break;
        arrivals.push({
          index,
          segment: segment.id,
          offsetMs: Number((cursorMs + localMs).toFixed(3)),
          payloadSeed: prng.nextUint32(),
        });
        index += 1;
        count += 1;
      }
    }
    cursorMs += segDurationMs;
  }

  return arrivals;
}

export function evaluateArrivalRates(
  plan: SoakWorkloadPlan,
  achievedCounts: Partial<Record<SoakSegmentId, number>>,
  options: { timeScale?: number } = {},
): ArrivalRateSummary {
  const timeScale = options.timeScale ?? 1;
  if (!Number.isFinite(timeScale) || timeScale <= 0) {
    throw new RangeError("timeScale must be a positive finite number");
  }
  const segments: SegmentArrivalReport[] = [];
  const underAchievedSegments: SoakSegmentId[] = [];

  for (const seg of plan.segments) {
    const activeMs = Math.max(0, seg.durationMs - (seg.postBurstRecoveryCooldownMs ?? 0));
    const durationMs = activeMs * timeScale;
    const durationSec = durationMs / 1000;
    const expectedCount = Math.round(seg.targetArrivalRateRps * durationSec);
    const rawCount = achievedCounts[seg.id];
    const invalidCount = rawCount !== undefined && (!Number.isFinite(rawCount) || rawCount < 0);
    const achievedCount = invalidCount ? 0 : (rawCount ?? 0);
    const achievedRateRps = durationSec > 0 ? achievedCount / durationSec : 0;
    const ratio = invalidCount
      ? 0
      : seg.targetArrivalRateRps === 0
        ? 1
        : achievedRateRps / seg.targetArrivalRateRps;
    const underAchieved = invalidCount || (seg.targetArrivalRateRps > 0 && ratio < seg.minAchievedRateRatio);
    if (underAchieved) underAchievedSegments.push(seg.id);
    segments.push({
      segment: seg.id,
      durationMs,
      targetArrivalRateRps: seg.targetArrivalRateRps,
      expectedCount,
      achievedCount,
      achievedRateRps,
      ratio,
      minRequiredRatio: seg.minAchievedRateRatio,
      underAchieved,
    });
  }

  return {
    segments,
    underAchievedSegments,
    anyUnderAchieved: underAchievedSegments.length > 0,
  };
}

export function loadDefaultSoakPlan(planPath = join(import.meta.dir, "plan.json")): SoakWorkloadPlan {
  const raw = readFileSync(planPath, "utf8");
  const plan = JSON.parse(raw) as SoakWorkloadPlan;
  const validation = validateSoakPlan(plan);
  if (!validation.valid) {
    throw new Error(`Invalid soak plan: ${validation.errors.join("; ")}`);
  }
  return plan;
}
