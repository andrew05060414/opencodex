/**
 * Types for the standalone Routes cockpit page (`#routes`).
 *
 * Kept separate from `combo-workspace-data.ts` so the existing Combos tab stays untouched
 * while this page exposes additional existing backend fields (`lastResort`, `cooldownMs`,
 * `waitForCooldownMs`, `cooldownWaitPolicy`, `metered`) and quota-pool details.
 */
import type { ComboEffort, ComboStrategy } from "../../combo-workspace-data";

export type RouteComboStrategy = ComboStrategy;
export type RouteCooldownWaitPolicy = "before-last-resort";

export interface RouteComboTarget {
  provider: string;
  model: string;
  weight?: number;
  reasoningEfforts?: ComboEffort[];
  modelProfile?: string;
  lastResort?: boolean;
  metered?: boolean;
  /** UI-only stable key for React lists and drag reordering; never sent to the API. */
  clientKey?: string;
}

export interface RouteComboItem {
  id: string;
  model: string;
  alias: string | null;
  nativeAlias: boolean;
  displayName: string | null;
  description?: string;
  strategy: RouteComboStrategy;
  stickyLimit: number;
  cooldownMs?: number;
  waitForCooldownMs?: number;
  cooldownWaitPolicy?: RouteCooldownWaitPolicy | null;
  allowMeteredTargets?: boolean;
  defaultEffort: ComboEffort | null;
  defaultEffortMode?: "fallback" | "force";
  imageInput: "auto" | "disabled";
  reasoningEffortMode: "strict" | "adaptive";
  decisionProvider?: string | null;
  decisionModel?: string | null;
  decisionTimeoutMs?: number | null;
  sessionPin?: { ttlMs: number } | null;
  targets: RouteComboTarget[];
}

export interface RouteProviderInfo {
  name: string;
  adapter?: string;
  baseUrl?: string;
  disabled: boolean;
  hasApiKey?: boolean;
  authMode?: string;
  defaultModel?: string;
  models: string[];
  contextWindow?: number;
  modelContextWindows?: Record<string, number>;
}

export interface RouteModelRow {
  provider: string;
  id: string;
  namespaced: string;
  disabled: boolean;
  displayName?: string;
  contextWindow?: number;
  native?: boolean;
}

export interface RouteQuotaWindow {
  id: string;
  kind: "burst_5h" | "daily" | "weekly" | "monthly" | "credits" | "custom";
  label: string;
  usedPercent?: number;
  remainingPercent?: number;
  resetsAt?: string;
  exhausted?: boolean;
  scopeModel?: string;
}

export interface RouteProviderQuota {
  provider: string;
  accountCount: number;
  availableAccounts: number;
  routingState: "available" | "exhausted" | "unknown";
  windows: RouteQuotaWindow[];
  hasMeteredHint: boolean;
}

export interface RoutesSnapshot {
  combos: RouteComboItem[];
  providers: RouteProviderInfo[];
  models: RouteModelRow[];
  quotas: Record<string, RouteProviderQuota>;
  comboCatalogState: Record<string, { inCatalog: boolean; disabled: boolean; contextWindow?: number; displayName?: string }>;
  generatedAt: number;
}

export interface RouteRequestAttempt {
  provider?: string;
  model?: string;
  status?: number;
  errorCode?: string;
  durationMs?: number;
  firstOutputMs?: number;
  usage?: {
    inputTokens?: number;
    outputTokens?: number;
    cacheReadInputTokens?: number;
    cachedInputTokens?: number;
    cacheCreationInputTokens?: number;
  };
}

export interface RouteRequestRow {
  id: string;
  timestamp: number;
  requestedModel: string;
  provider: string;
  model: string;
  resolvedModel?: string;
  surface?: string;
  apiKeyId?: string;
  status?: number;
  terminalStatus?: string;
  closeReason?: string;
  errorCode?: string;
  durationMs?: number;
  firstOutputMs?: number;
  inputTokens?: number;
  outputTokens?: number;
  cacheReadInputTokens?: number;
  cacheCreationInputTokens?: number;
  protocolTrace?: unknown;
  attempts: RouteRequestAttempt[];
  hasRouteDecision: boolean;
}

export interface RouteRequestFeed {
  source: "history" | "logs";
  entries: RouteRequestRow[];
  indexedRows?: number;
  generatedAt: number;
}

export interface RouteDecisionExclusion {
  code: string;
  detail?: string;
}

export interface RouteDecisionCandidate {
  provider?: string;
  model?: string;
  selected?: boolean;
  exclusions?: RouteDecisionExclusion[];
  health?: {
    cooldownUntilMs?: number;
    successRate?: number;
    failures?: number;
    recentLatencyMs?: number;
  };
  quota?: {
    known?: boolean;
    headroom?: number;
    exhausted?: boolean;
    resetAtMs?: number;
  };
}

export interface RouteDecisionDetail {
  requestId: string;
  routeKind: string | null;
  selected: { provider: string; model: string } | null;
  finalProvider: string;
  finalModel: string;
  candidates: RouteDecisionCandidate[];
  affinity: { move: string; reason: string | null } | null;
  attempts: RouteRequestAttempt[];
  outcome: {
    status?: number;
    terminalStatus?: string;
    closeReason?: string;
    errorCode?: string;
    durationMs?: number;
  };
}

export interface SameNameCandidate {
  modelId: string;
  suggestedComboId: string;
  providers: Array<{
    provider: string;
    model: string;
    contextWindow?: number;
    adapter?: string;
  }>;
  minContextWindow?: number;
  alreadyExists: boolean;
}
