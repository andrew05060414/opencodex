export type EngineId = "ts" | "rust";
export type EngineLaunchTarget = "from" | "to" | "none";

export type EngineSwitchPhase =
  | "planned"
  | "checked"
  | "draining"
  | "stopping"
  | "stopped"
  | "handing-over"
  | "starting"
  | "probation"
  | "committing"
  | "committed"
  | "rolling-back"
  | "rolled-back"
  | "cancelled"
  | "recovery-required";

export interface EngineEndpoint {
  engine: EngineId;
  version: string;
  buildSha?: string;
  binarySha256?: string;
}

export interface EngineConfigBefore {
  engine: EngineId | null;
  sha256: string | null;
  present: boolean;
}

export interface EngineSwitchRecord {
  schema: 1;
  kind: "engine";
  attempt: string;
  revision: number;
  phase: EngineSwitchPhase;
  from: EngineEndpoint;
  to: EngineEndpoint;
  launch: EngineLaunchTarget;
  candidateStarts: number;
  rollbacksUsed: number;
  heldBuilds: string[];
  configBefore: EngineConfigBefore;
  snapshotId?: string;
  ownerEpochBefore?: number;
  ownerEpochAfter?: number;
  startedAt?: number;
  updatedAt?: number;
  reasonCode?: string;
  failureCode?: string;
  rollbackReason?: string;
  recoveredAt?: number;
}

export type EngineSwitchJournalRead =
  | { status: "absent"; path: string }
  | { status: "known"; path: string; raw: Uint8Array; value: EngineSwitchRecord }
  | { status: "unknown"; path: string; raw: Uint8Array; value: Record<string, unknown> }
  | { status: "malformed"; path: string; raw?: Uint8Array; value?: Record<string, unknown>; error?: unknown }
  | { status: "unreadable"; path: string; error?: unknown };

export interface ActivationLockHandle {
  readonly path: string;
  readonly home: string;
  readonly kind: "update" | "engine";
  readonly token: string;
  readonly record: Record<string, unknown>;
  assertHeld(): void;
  release(): void;
}

export declare const ENGINE_SWITCH_RESERVE_BYTES: number;
export declare const TERMINAL_ENGINE_SWITCH_STATES: readonly EngineSwitchPhase[];

export declare function endpointHoldKeys(endpoint: EngineEndpoint | null | undefined): string[];
export declare function allocateEngineSwitchReserve(home: string, bytes?: number, fsOps?: Record<string, unknown>): { path: string; bytes: number };
export declare function releaseEngineSwitchReserve(home: string, fsOps?: Record<string, unknown>): boolean;
export declare function readEngineSwitchJournal(options: { home: string; fs?: Record<string, unknown> }): EngineSwitchJournalRead;
export declare function readActiveUpdateJournalStatus(options: { home: string; fs?: Record<string, unknown> }): {
  active: boolean;
  status: string;
  phase: string | null;
  attempt?: string;
};
export declare function acquireEngineSwitchLock(options: {
  home: string;
  now?: () => number;
  leaseMs?: number;
  processIdentity?: unknown;
  fs?: Record<string, unknown>;
  processAlive?: (pid: number) => boolean;
  ownScope?: unknown;
}): ActivationLockHandle;
export declare function inspectEngineSwitchLock(options: {
  home: string;
  now?: () => number;
  processAlive?: (pid: number) => boolean;
  ownScope?: unknown;
}): { status: string; path: string; record: Record<string, unknown> | null; remainingMs?: number | null; claims?: string[]; reason?: string };
export declare function createEngineSwitchRecord(options: {
  attempt?: string;
  revision?: number;
  phase?: EngineSwitchPhase;
  from: EngineEndpoint;
  to: EngineEndpoint;
  launch?: EngineLaunchTarget;
  candidateStarts?: number;
  rollbacksUsed?: number;
  heldBuilds?: string[];
  configBefore: EngineConfigBefore;
  startedAt?: number;
  updatedAt?: number;
  snapshotId?: string;
  ownerEpochBefore?: number;
  reasonCode?: string;
}): EngineSwitchRecord;
export declare function beginEngineSwitchJournal(options: {
  home: string;
  record: EngineSwitchRecord;
  lock: ActivationLockHandle;
  allowReplaceRecovery?: boolean;
  fs?: Record<string, unknown>;
}): EngineSwitchRecord;
export declare function transitionEngineSwitchJournal(options: {
  home: string;
  expectedAttempt: string;
  expectedRevision: number;
  nextPhase?: EngineSwitchPhase;
  patch?: Partial<EngineSwitchRecord>;
  lock: ActivationLockHandle;
  now?: () => number;
  fs?: Record<string, unknown>;
}): EngineSwitchRecord;
export declare function assertRegularNonLink(path: string, label: string): { path: string; stat: import("node:fs").Stats };
