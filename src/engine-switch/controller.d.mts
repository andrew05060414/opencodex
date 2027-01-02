import type { EngineEndpoint, EngineId, EngineSwitchRecord } from "./journal.mjs";
import type { EngineSwitchPreflightResult, PreflightBlocker, SignedBundleInput } from "./preflight.mjs";

export interface EngineSwitchControllerOps {
  drain?: (endpoint: EngineEndpoint) => boolean | { ok: boolean; code?: string } | Promise<boolean | { ok: boolean; code?: string }>;
  stopEngine?: (endpoint: EngineEndpoint) => boolean | { ok: boolean; code?: string } | Promise<boolean | { ok: boolean; code?: string }>;
  resumeEngine?: (endpoint: EngineEndpoint) => boolean | { ok: boolean; code?: string } | Promise<boolean | { ok: boolean; code?: string }>;
  handoffOwnership?: (args: {
    home: string;
    targetEngine: EngineId;
    attempt: string;
    direction: "forward" | "rollback";
    onAfterEpochBump?: (epoch: number) => void | Promise<void>;
  }) => { ok: boolean; code?: string; writerEpoch?: number | null } | Promise<{ ok: boolean; code?: string; writerEpoch?: number | null }>;
  startEngine?: (endpoint: EngineEndpoint) => boolean | { ok: boolean; code?: string } | Promise<boolean | { ok: boolean; code?: string }>;
  probeProbation?: (endpoint: EngineEndpoint) => boolean | { ok: boolean; code?: string } | Promise<boolean | { ok: boolean; code?: string }>;
  probeHealth?: (endpoint: EngineEndpoint) => boolean | { ok: boolean } | Promise<boolean | { ok: boolean }>;
  faultHook?: (point: string, state: unknown) => void | Promise<void>;
}

export interface EngineSwitchRunResult {
  ok: boolean;
  outcome: "committed" | "rolled-back" | "cancelled" | "refused" | "recovery-required";
  record: EngineSwitchRecord | null;
  preflight?: EngineSwitchPreflightResult;
  blockers?: PreflightBlocker[];
  reason: string | null;
}

export declare function runEngineSwitch(options: {
  home: string;
  attempt?: string;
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
  extraBlockers?: PreflightBlocker[];
  ops?: EngineSwitchControllerOps;
  now?: () => number;
  lockOptions?: Record<string, unknown>;
  fs?: Record<string, unknown>;
}): Promise<EngineSwitchRunResult>;

export declare function rollbackEngineSwitch(options: {
  home: string;
  currentVersion?: string;
  from?: EngineEndpoint;
  to?: EngineEndpoint;
  bundle?: SignedBundleInput;
  binaryPath?: string;
  targetReads?: Record<string, [number, number]>;
  ops?: EngineSwitchControllerOps;
  now?: () => number;
  lockOptions?: Record<string, unknown>;
  fs?: Record<string, unknown>;
}): Promise<EngineSwitchRunResult>;
