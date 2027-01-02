import type { EngineConfigBefore, EngineEndpoint, EngineId } from "./journal.mjs";

export interface SignedBundleInput {
  manifestBytes: Uint8Array | string;
  signatureBase64: string;
  publicKeyPem: string;
}

export interface PreflightBlocker {
  id: string;
  kind: string;
  message: string;
}

export interface EngineSwitchSnapshotVerification {
  ok: boolean;
  reason: string | null;
  dir: string;
  manifest?: {
    schema: 1;
    attempt: string;
    createdAt: number;
    entries: Array<{ filename: string; present: boolean; sha256: string | null; size: number }>;
  };
}

export interface EngineSwitchPreflightResult {
  ok: boolean;
  engineChannel: "internal" | "public";
  from: EngineEndpoint;
  to: EngineEndpoint;
  heldBuilds: string[];
  configBefore: EngineConfigBefore | null;
  freeBytes: number | null;
  reserve: { path: string; bytes: number } | null;
  snapshot: EngineSwitchSnapshotVerification | null;
  homeHashBefore: string;
  homeHashAfter: string;
  blockers: PreflightBlocker[];
}

export declare function verifySignedBundleManifest(options?: Partial<SignedBundleInput> & {
  expectedPlatform?: string;
  expectedArch?: string;
}): { ok: boolean; engineChannel: "internal" | "public"; reason: string | null; manifest: Record<string, unknown> | null };

export declare function evaluateEngineChannelGate(options?: {
  targetEngine: EngineId;
  bundle?: SignedBundleInput;
  expectedPlatform?: string;
  expectedArch?: string;
}): { allowed: boolean; engineChannel: "internal" | "public"; reason: string | null; manifest: Record<string, unknown> | null };

export declare function readConfigBeforeSnapshot(home: string): EngineConfigBefore;
export declare function engineSwitchSnapshotDir(home: string, attempt: string): string;

export declare function runEngineSwitchPreflight(options: {
  home: string;
  attempt?: string;
  allowPlannedAttempt?: string;
  from: EngineEndpoint;
  to: EngineEndpoint;
  bundle?: SignedBundleInput;
  binaryPath?: string;
  targetReads?: Record<string, [number, number]>;
  targetPlatform?: string;
  targetArch?: string;
  forceHeld?: boolean;
  minDiskBytes?: number;
  reserveBytes?: number;
  availableDiskBytes?: number;
  createArtifacts?: boolean;
  extraBlockers?: PreflightBlocker[];
  fs?: Record<string, unknown>;
}): EngineSwitchPreflightResult;
