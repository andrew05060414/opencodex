import type { EngineConfigBefore, EngineEndpoint, EngineId, EngineSwitchRecord } from "./journal.mjs";

export interface EngineRecoveryOps {
  stopEngine?: (endpoint: EngineEndpoint) => boolean | { ok: boolean } | Promise<boolean | { ok: boolean }>;
  startEngine?: (endpoint: EngineEndpoint) => boolean | { ok: boolean; code?: string } | Promise<boolean | { ok: boolean; code?: string }>;
  probeHealth?: (endpoint: EngineEndpoint) => boolean | { ok: boolean } | Promise<boolean | { ok: boolean }>;
  handoffOwnership?: (args: {
    home: string;
    targetEngine: EngineId;
    attempt: string;
    direction: "forward" | "rollback";
  }) => { ok: boolean; code?: string; writerEpoch?: number | null } | Promise<{ ok: boolean; code?: string; writerEpoch?: number | null }>;
  readCredentialOwner?: (home: string) =>
    | { ownerEngine: EngineId; writerEpoch: number }
    | null
    | Promise<{ ownerEngine: EngineId; writerEpoch: number } | null>;
  faultHook?: (point: string, record: EngineSwitchRecord) => void | Promise<void>;
}

export interface EngineRecoveryResult {
  ok: boolean;
  action: "noop" | "cancelled" | "committed" | "rolled-back" | "recovery-required" | "fail-closed";
  idempotent: boolean;
  record: EngineSwitchRecord | null;
  status?: string;
  reason: string;
}

export declare function applyConfigEnginePreservingUserEdits(options: {
  home: string;
  targetEngine: EngineId | null;
  configBefore?: EngineConfigBefore | null;
}): { changed: boolean; userEdited: boolean; sha256Before: string | null; sha256After: string | null };

export declare function recoverEngineSwitch(options: {
  home: string;
  ops?: EngineRecoveryOps;
  now?: () => number;
  lockOptions?: Record<string, unknown>;
  fs?: Record<string, unknown>;
}): Promise<EngineRecoveryResult>;
