#!/usr/bin/env bun
import { existsSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { ADAPTER_REGISTRY } from "../src/adapters/registry";
import { PROVIDER_REGISTRY } from "../src/providers/registry";
import { loadProviderRegistry, SUPPORTED_ADAPTERS } from "../src/providers/registry/load";
import { REGISTRY_FIELD_MODEL_ID_ROLES } from "../src/providers/registry/model-ids";

export const EXECUTION_PATHS = ["rust", "cli", "bun-adapter", "key-only", "retired"] as const;
export type ExecutionPath = (typeof EXECUTION_PATHS)[number];

export const ENGINE_STATES = ["ts", "rust-internal", "rust-ready", "retired"] as const;
export type ProviderEngineState = (typeof ENGINE_STATES)[number];

export const CAPABILITY_CHECKLIST_ITEMS = [
  "requestShaping", "streamingSse", "toolCalling", "reasoning", "errorClassification",
  "usageSettlement", "authAndRefresh", "poolAndCooldown", "transportAndTls",
  "cancellationAndDrain", "goldenParity",
] as const;
export type CapabilityChecklistItem = (typeof CAPABILITY_CHECKLIST_ITEMS)[number];

export const MIN_PHASE15_MANAGEMENT_ROUTES = 83;

const EXECUTION_PATH_SET = new Set<string>(EXECUTION_PATHS);
const ENGINE_STATE_SET = new Set<string>(ENGINE_STATES);
const CHECKLIST_SET = new Set<string>(CAPABILITY_CHECKLIST_ITEMS);
const METADATA_ROW_KEYS = new Set(["requires", "evidence", "metadata"]);

export const CLI_ADAPTERS = new Set<string>([
  "agy-acp", "vibe-acp", "claude-cli", "step-cli", "codebuddy",
  "qoder", "codex-app-server", "grok-acp", "cursor-acp",
]);

export const RUST_PORTABLE_ADAPTERS = new Set<string>([
  "openai-chat", "openai-responses", "anthropic", "google", "azure", "azure-openai", "ollama-native",
]);

export const BUN_ONLY_ADAPTERS = new Set<string>([
  "m365-copilot", "workbuddy-ai", "command-code", "kiro", "cursor",
  "devin", "zed", "mimo-free", "dsh-account",
]);

export interface StructuredEngineStateEntry {
  executionPath: ExecutionPath;
  engineState: ProviderEngineState;
  checklist?: Partial<Record<CapabilityChecklistItem, boolean>>;
  evidence?: string[] | { golden?: string; pr?: string };
}

export type RawEngineStateEntry = string | StructuredEngineStateEntry;

export interface RawRegistryRow {
  id: string;
  adapter: string;
  credentialOnly?: boolean;
  deprecated?: string;
  destinationAliases?: Array<{ adapter: string; baseUrl: string }>;
  requires?: string[];
  [key: string]: unknown;
}

export interface RawRegistryDoc {
  schemaVersion: number;
  providers: RawRegistryRow[];
}

export interface RawEngineStateDoc {
  schemaVersion: number;
  defaultEngine: string;
  providers: Record<string, unknown>;
}

export interface RawManagementRouteEntry {
  method: string;
  path: string;
  module: string;
  phase: string;
  auth: string;
  engine: string;
  status?: number;
  reason?: string;
  blockerId?: string;
  pending?: string[];
  exempt?: { reason?: string; why?: string };
}

export interface RawManagementRoutesDoc {
  schemaVersion: number;
  routes: RawManagementRouteEntry[];
}

export interface ResolvedProviderAuditRow {
  id: string;
  adapter: string;
  executionPath: ExecutionPath;
  engineState: ProviderEngineState;
}

export interface EngineStateAuditInput {
  registry: unknown;
  capabilityMap: unknown;
  engineState: unknown;
  managementRoutes: unknown;
  rawJsonErrors?: readonly string[];
  liveProviderIds?: readonly string[];
  liveAdapters?: Readonly<Record<string, { create?: unknown }>>;
  supportedAdapters?: Readonly<Record<string, boolean>>;
  knownRegistryFields?: readonly string[];
  repoRoot?: string;
}

export interface EngineStateAuditReport {
  ok: boolean;
  errors: string[];
  providerCount: number;
  capabilityFieldCount: number;
  adapterCount: number;
  phase15RouteCount: number;
  rows: ResolvedProviderAuditRow[];
  countsByExecutionPath: Record<ExecutionPath, number>;
  countsByEngineState: Record<ProviderEngineState, number>;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function nonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

export function expectedBaseExecutionPath(row: RawRegistryRow): ExecutionPath | null {
  if (row.credentialOnly === true && row.adapter === "jev-decision") return "key-only";
  if (CLI_ADAPTERS.has(row.adapter)) return "cli";
  if (RUST_PORTABLE_ADAPTERS.has(row.adapter) || BUN_ONLY_ADAPTERS.has(row.adapter)) return "bun-adapter";
  return null;
}

function isExecutionPathCompatible(row: RawRegistryRow, path: ExecutionPath): boolean {
  if (path === "retired") return nonEmptyString(row.deprecated);
  if (row.credentialOnly === true && row.adapter === "jev-decision") return path === "key-only";
  if (row.credentialOnly === true) return false;
  if (CLI_ADAPTERS.has(row.adapter)) return path === "cli";
  if (RUST_PORTABLE_ADAPTERS.has(row.adapter)) return path === "rust" || path === "bun-adapter";
  if (BUN_ONLY_ADAPTERS.has(row.adapter)) return path === "bun-adapter";
  return false;
}

function hasValidEvidence(evidence: unknown): boolean {
  if (Array.isArray(evidence)) {
    return evidence.length > 0 && evidence.every(item => nonEmptyString(item));
  }
  if (isRecord(evidence)) {
    const keys = Object.keys(evidence);
    if (keys.length === 0 || keys.some(k => k !== "golden" && k !== "pr")) return false;
    return keys.every(k => nonEmptyString(evidence[k]));
  }
  return false;
}

function validateChecklist(providerId: string, checklist: unknown, errors: string[]): void {
  if (!isRecord(checklist)) {
    errors.push(`provider ${providerId}: rust-ready requires a complete 11-item checklist object`);
    return;
  }
  for (const key of Object.keys(checklist)) {
    if (!CHECKLIST_SET.has(key)) {
      errors.push(`provider ${providerId}: unknown checklist key "${key}"`);
    }
  }
  for (const item of CAPABILITY_CHECKLIST_ITEMS) {
    if (checklist[item] !== true) {
      errors.push(`provider ${providerId}: rust-ready checklist item "${item}" must be true`);
    }
  }
}

function auditSingleEngineEntry(
  row: RawRegistryRow,
  rawEntry: unknown,
  errors: string[],
): ResolvedProviderAuditRow | null {
  if (typeof rawEntry === "string") {
    if (!ENGINE_STATE_SET.has(rawEntry)) {
      errors.push(`provider ${row.id}: invalid engineState "${rawEntry}"`);
      return null;
    }
    if (rawEntry === "rust-ready" || rawEntry === "rust-internal") {
      errors.push(`provider ${row.id}: bare string "${rawEntry}" lacks structured executionPath, checklist, and evidence`);
      return null;
    }
    if (rawEntry === "retired") {
      if (!nonEmptyString(row.deprecated)) {
        errors.push(`provider ${row.id}: engineState "retired" requires deprecated registry metadata`);
        return null;
      }
      return { id: row.id, adapter: row.adapter, executionPath: "retired", engineState: "retired" };
    }
    const derivedPath = expectedBaseExecutionPath(row);
    if (!derivedPath) {
      errors.push(`provider ${row.id}: adapter "${row.adapter}" has no mapped execution path (silent fallback rejected)`);
      return null;
    }
    return { id: row.id, adapter: row.adapter, executionPath: derivedPath, engineState: "ts" };
  }

  if (!isRecord(rawEntry)) {
    errors.push(`provider ${row.id}: engine-state entry must be a string or structured object`);
    return null;
  }

  const allowedKeys = new Set(["executionPath", "engineState", "checklist", "evidence"]);
  for (const key of Object.keys(rawEntry)) {
    if (!allowedKeys.has(key)) {
      errors.push(`provider ${row.id}: unknown engine-state field "${key}"`);
    }
  }

  const execPath = rawEntry.executionPath;
  const engState = rawEntry.engineState;
  if (typeof execPath !== "string" || !EXECUTION_PATH_SET.has(execPath)) {
    errors.push(`provider ${row.id}: invalid or missing executionPath "${String(execPath)}"`);
    return null;
  }
  if (typeof engState !== "string" || !ENGINE_STATE_SET.has(engState)) {
    errors.push(`provider ${row.id}: invalid or missing engineState "${String(engState)}"`);
    return null;
  }
  const typedPath = execPath as ExecutionPath;
  const typedState = engState as ProviderEngineState;

  if (!isExecutionPathCompatible(row, typedPath)) {
    errors.push(`provider ${row.id}: executionPath "${typedPath}" is incompatible with adapter "${row.adapter}"`);
  }
  if ((typedState === "retired") !== (typedPath === "retired")) {
    errors.push(`provider ${row.id}: engineState "${typedState}" and executionPath "${typedPath}" disagree on retirement`);
  }
  const isRustState = typedState === "rust-ready" || typedState === "rust-internal";
  if (isRustState !== (typedPath === "rust")) {
    errors.push(`provider ${row.id}: engineState "${typedState}" and executionPath "${typedPath}" disagree on rust execution`);
  }
  if (typedState === "rust-ready") {
    validateChecklist(row.id, rawEntry.checklist, errors);
    if (!hasValidEvidence(rawEntry.evidence)) {
      errors.push(`provider ${row.id}: rust-ready requires non-empty golden/PR evidence`);
    }
  } else if (typedState === "rust-internal" && !hasValidEvidence(rawEntry.evidence)) {
    errors.push(`provider ${row.id}: rust-internal requires non-empty golden/PR evidence`);
  }

  return { id: row.id, adapter: row.adapter, executionPath: typedPath, engineState: typedState };
}

function auditCapabilityMap(
  rawCapMap: unknown,
  knownFields: readonly string[],
  rows: readonly RawRegistryRow[],
  errors: string[],
): Record<string, string> | null {
  if (!isRecord(rawCapMap)) {
    errors.push("capability-map.json must be a JSON object");
    return null;
  }
  const capMap: Record<string, string> = {};
  for (const [k, v] of Object.entries(rawCapMap)) {
    if (typeof v !== "string") {
      errors.push(`capability-map.json: value for "${k}" must be a string`);
    } else {
      capMap[k] = v;
    }
  }
  const knownSet = new Set(knownFields);
  for (const field of new Set([...knownFields, ...Object.keys(capMap)])) {
    const expected = `provider.${field}`;
    if (!knownSet.has(field)) {
      errors.push(`capability-map.json: unmapped engine field "${field}"`);
    } else if (capMap[field] !== expected) {
      errors.push(`capability-map.json: field "${field}" must map to "${expected}" (got "${String(capMap[field])}")`);
    }
  }
  for (const row of rows) {
    const reqs = new Set(Array.isArray(row.requires) ? row.requires : []);
    for (const key of Object.keys(row)) {
      if (METADATA_ROW_KEYS.has(key)) continue;
      if (!Object.hasOwn(capMap, key)) {
        errors.push(`registry.v1.json: provider ${row.id} uses unmapped request-shaping field "${key}"`);
      } else if (!reqs.has(capMap[key]!)) {
        errors.push(`registry.v1.json: provider ${row.id} omits required capability "${capMap[key]}" for field "${key}"`);
      }
    }
  }
  return capMap;
}

function auditAdapters(
  rows: readonly RawRegistryRow[],
  liveAdapters: Readonly<Record<string, { create?: unknown }>>,
  supportedAdapters: Readonly<Record<string, boolean>>,
  errors: string[],
): number {
  const classifiedAdapters = new Set<string>([
    ...CLI_ADAPTERS,
    ...RUST_PORTABLE_ADAPTERS,
    ...BUN_ONLY_ADAPTERS,
  ]);
  const liveIds = new Set(Object.keys(liveAdapters));
  const supportedIds = new Set(Object.keys(supportedAdapters));

  for (const adapter of supportedIds) {
    if (!liveIds.has(adapter)) {
      errors.push(`TS adapter "${adapter}" was prematurely deleted from ADAPTER_REGISTRY`);
    } else if (typeof liveAdapters[adapter]?.create !== "function") {
      errors.push(`TS adapter "${adapter}" is missing a callable create() factory`);
    }
    if (!classifiedAdapters.has(adapter)) {
      errors.push(`TS adapter "${adapter}" has no execution-path classification`);
    }
  }
  for (const adapter of liveIds) {
    if (!supportedIds.has(adapter)) {
      errors.push(`ADAPTER_REGISTRY entry "${adapter}" is missing from SUPPORTED_ADAPTERS`);
    }
  }
  for (const adapter of classifiedAdapters) {
    if (!liveIds.has(adapter)) {
      errors.push(`expected TS adapter "${adapter}" was prematurely deleted from ADAPTER_REGISTRY`);
    }
  }
  for (const row of rows) {
    const decisionOnly = row.adapter === "jev-decision" && row.id === "jev" && row.credentialOnly === true;
    if (!decisionOnly && !liveIds.has(row.adapter)) {
      errors.push(`provider ${row.id}: adapter "${row.adapter}" missing from ADAPTER_REGISTRY`);
    }
    for (const alias of row.destinationAliases ?? []) {
      if (!liveIds.has(alias.adapter)) {
        errors.push(`provider ${row.id}: destinationAlias adapter "${alias.adapter}" missing from ADAPTER_REGISTRY`);
      }
    }
  }
  return liveIds.size;
}

function auditPhase15ManagementRoutes(
  rawRoutesDoc: unknown,
  repoRoot: string | undefined,
  errors: string[],
): number {
  if (!isRecord(rawRoutesDoc) || rawRoutesDoc.schemaVersion !== 1 || !Array.isArray(rawRoutesDoc.routes)) {
    errors.push("contracts/management-routes.json must be a schemaVersion 1 object with a routes array");
    return 0;
  }
  const seen = new Set<string>();
  let phase15Count = 0;
  const implementedEngines = new Set(["ts", "both"]);

  for (let i = 0; i < rawRoutesDoc.routes.length; i += 1) {
    const route = rawRoutesDoc.routes[i] as Partial<RawManagementRouteEntry>;
    if (!isRecord(route) || !nonEmptyString(route.method) || !nonEmptyString(route.path)) {
      errors.push(`management-routes.json: routes[${i}] missing method or path`);
      continue;
    }
    const key = `${route.method} ${route.path}`;
    if (seen.has(key)) errors.push(`management-routes.json: duplicate route ${key}`);
    seen.add(key);

    if (route.phase !== "15") continue;
    phase15Count += 1;

    if (!nonEmptyString(route.module) || !nonEmptyString(route.auth)) {
      errors.push(`management-routes.json: route ${key} missing module or auth`);
    } else if (repoRoot && existsSync(join(repoRoot, "src")) && !existsSync(join(repoRoot, "src", `${route.module}.ts`))) {
      errors.push(`management-routes.json: route ${key} handler src/${route.module}.ts was deleted`);
    }

    if (route.exempt !== undefined) {
      if (!isRecord(route.exempt) || !nonEmptyString(route.exempt.reason) || !nonEmptyString(route.exempt.why)) {
        errors.push(`management-routes.json: route ${key} exempt metadata must include non-empty reason and why`);
      }
    }

    const engine = route.engine;
    if (route.status === 501 && engine !== "501") {
      errors.push(`management-routes.json: route ${key} sets status 501 with non-501 engine "${String(engine)}"`);
    }
    if (engine === "501") {
      const hasReason = nonEmptyString(route.reason) || nonEmptyString(route.blockerId);
      if (!hasReason) {
        errors.push(`management-routes.json: 501 route ${key} requires an explicit reason or blockerId`);
      }
    } else if (engine === "partial") {
      const validPending = Array.isArray(route.pending)
        && route.pending.length > 0
        && route.pending.every(item => nonEmptyString(item));
      if (!validPending) {
        errors.push(`management-routes.json: partial route ${key} requires non-empty pending reasons`);
      }
    } else if (engine === "blocked") {
      if (!nonEmptyString(route.blockerId)) {
        errors.push(`management-routes.json: blocked route ${key} requires blockerId`);
      }
    } else if (!implementedEngines.has(String(engine))) {
      errors.push(`management-routes.json: route ${key} has unaccounted engine "${String(engine)}"`);
    }
  }

  if (phase15Count < MIN_PHASE15_MANAGEMENT_ROUTES) {
    errors.push(
      `management-routes.json: expected at least ${MIN_PHASE15_MANAGEMENT_ROUTES} phase-15 routes (found ${phase15Count})`,
    );
  }
  return phase15Count;
}

export function findDuplicateJsonKeys(source: string, label: string): string[] {
  const duplicates: string[] = [];
  let idx = 0;
  const len = source.length;
  const skipWs = (): void => { while (idx < len && /\s/.test(source[idx]!)) idx += 1; };
  const readString = (): string => {
    const start = idx;
    idx += 1;
    while (idx < len) {
      const ch = source[idx]!;
      if (ch === "\\") { idx += 2; continue; }
      if (ch === "\"") { idx += 1; return JSON.parse(source.slice(start, idx)) as string; }
      idx += 1;
    }
    throw new Error(`${label}: unterminated string`);
  };
  const parseValue = (path: string): void => {
    skipWs();
    const ch = source[idx];
    if (ch === "{") {
      idx += 1;
      const seen = new Set<string>();
      skipWs();
      if (source[idx] === "}") { idx += 1; return; }
      while (idx < len) {
        skipWs();
        const key = readString();
        const childPath = path ? `${path}.${key}` : key;
        if (seen.has(key)) duplicates.push(`${label}: duplicate JSON key "${childPath}"`);
        seen.add(key);
        skipWs();
        idx += 1;
        parseValue(childPath);
        skipWs();
        if (source[idx] === ",") { idx += 1; continue; }
        if (source[idx] === "}") idx += 1;
        return;
      }
    } else if (ch === "[") {
      idx += 1;
      skipWs();
      if (source[idx] === "]") { idx += 1; return; }
      for (let i = 0; idx < len; i += 1) {
        parseValue(`${path}[${i}]`);
        skipWs();
        if (source[idx] === ",") { idx += 1; continue; }
        if (source[idx] === "]") idx += 1;
        return;
      }
    } else if (ch === "\"") {
      readString();
    } else {
      while (idx < len && !/[\s,\]}]/.test(source[idx]!)) idx += 1;
    }
  };
  parseValue("");
  return duplicates;
}

export function auditProviderEngineState(input: EngineStateAuditInput): EngineStateAuditReport {
  const errors: string[] = [...(input.rawJsonErrors ?? [])];
  const countsByExecutionPath: Record<ExecutionPath, number> = { rust: 0, cli: 0, "bun-adapter": 0, "key-only": 0, retired: 0 };
  const countsByEngineState: Record<ProviderEngineState, number> = { ts: 0, "rust-internal": 0, "rust-ready": 0, retired: 0 };
  const resolvedRows: ResolvedProviderAuditRow[] = [];

  if (!isRecord(input.registry) || input.registry.schemaVersion !== 1 || !Array.isArray(input.registry.providers)) {
    errors.push("registry.v1.json must be a schemaVersion 1 object with a providers array");
  }
  if (!isRecord(input.engineState) || input.engineState.schemaVersion !== 1 || !isRecord(input.engineState.providers)) {
    errors.push("engine-state.v1.json must be a schemaVersion 1 object with a providers map");
  } else if (input.engineState.defaultEngine !== "ts") {
    errors.push(`engine-state.v1.json: defaultEngine must remain "ts" (got "${String(input.engineState.defaultEngine)}")`);
  }

  const rawRows: RawRegistryRow[] = [];
  if (isRecord(input.registry) && Array.isArray(input.registry.providers)) {
    for (let i = 0; i < input.registry.providers.length; i += 1) {
      const candidate = input.registry.providers[i];
      if (!isRecord(candidate) || !nonEmptyString(candidate.id) || !nonEmptyString(candidate.adapter)) {
        errors.push(`registry.v1.json: providers[${i}] must be an object with non-empty id and adapter`);
        continue;
      }
      rawRows.push(candidate as RawRegistryRow);
    }
  }
  const knownFields = input.knownRegistryFields ?? Object.keys(REGISTRY_FIELD_MODEL_ID_ROLES);
  const capMap = auditCapabilityMap(input.capabilityMap, knownFields, rawRows, errors);

  if (capMap && isRecord(input.registry)) {
    try {
      const loaded = loadProviderRegistry(input.registry, capMap);
      if (loaded.unavailable.size > 0) {
        for (const [id, err] of loaded.unavailable) {
          errors.push(`provider ${id}: unavailable capability (${err.missing})`);
        }
      }
    } catch (error) {
      errors.push(`loadProviderRegistry failed: ${error instanceof Error ? error.message : String(error)}`);
    }
  }

  const liveAdapters = input.liveAdapters ?? ADAPTER_REGISTRY;
  const supportedAdapters = input.supportedAdapters ?? SUPPORTED_ADAPTERS;
  const adapterCount = auditAdapters(rawRows, liveAdapters, supportedAdapters, errors);

  const registryIds = rawRows.map(row => row.id);
  const liveProviderIds = input.liveProviderIds ?? PROVIDER_REGISTRY.map(entry => entry.id);
  const registryIdSet = new Set<string>();
  for (const id of registryIds) {
    if (registryIdSet.has(id)) errors.push(`registry.v1.json: duplicate provider id "${id}"`);
    registryIdSet.add(id);
  }
  const liveIdSet = new Set(liveProviderIds);
  for (const id of registryIds) {
    if (!liveIdSet.has(id)) errors.push(`PROVIDER_REGISTRY is missing provider "${id}" from registry.v1.json`);
  }
  for (const id of liveProviderIds) {
    if (!registryIdSet.has(id)) errors.push(`registry.v1.json is missing provider "${id}" from PROVIDER_REGISTRY`);
  }

  if (isRecord(input.engineState) && isRecord(input.engineState.providers)) {
    const stateProviders = input.engineState.providers;
    for (const id of Object.keys(stateProviders)) {
      if (!registryIdSet.has(id)) {
        errors.push(`engine-state.v1.json: unknown provider "${id}" absent from registry.v1.json`);
      }
    }
    for (const row of rawRows) {
      if (!Object.hasOwn(stateProviders, row.id)) {
        errors.push(`engine-state.v1.json: missing provider "${row.id}"`);
        continue;
      }
      const resolved = auditSingleEngineEntry(row, stateProviders[row.id], errors);
      if (resolved) {
        resolvedRows.push(resolved);
        countsByExecutionPath[resolved.executionPath] += 1;
        countsByEngineState[resolved.engineState] += 1;
      }
    }
  }

  const phase15RouteCount = auditPhase15ManagementRoutes(input.managementRoutes, input.repoRoot, errors);

  return {
    ok: errors.length === 0,
    errors,
    providerCount: rawRows.length,
    capabilityFieldCount: capMap ? Object.keys(capMap).length : 0,
    adapterCount,
    phase15RouteCount,
    rows: resolvedRows,
    countsByExecutionPath,
    countsByEngineState,
  };
}

export function loadAuditInputsFromRoot(repoRoot: string): EngineStateAuditInput {
  const rawJsonErrors: string[] = [];
  const readCheckedJson = (rel: string, checkDuplicates: boolean): unknown => {
    const raw = readFileSync(join(repoRoot, rel), "utf8");
    if (checkDuplicates) {
      rawJsonErrors.push(...findDuplicateJsonKeys(raw, rel));
    }
    return JSON.parse(raw);
  };
  return {
    registry: readCheckedJson("data/providers/registry.v1.json", false),
    capabilityMap: readCheckedJson("data/providers/capability-map.json", true),
    engineState: readCheckedJson("data/providers/engine-state.v1.json", true),
    managementRoutes: readCheckedJson("contracts/management-routes.json", false),
    rawJsonErrors,
    repoRoot,
  };
}

export function formatAuditReport(report: EngineStateAuditReport): string {
  if (report.ok) {
    return [
      `provider-engine-state audit passed: ${report.providerCount} providers, `
        + `${report.capabilityFieldCount} capability fields, ${report.adapterCount} TS adapters intact, `
        + `${report.phase15RouteCount} phase-15 management routes accounted for.`,
      `  executionPath: ${JSON.stringify(report.countsByExecutionPath)}`,
      `  engineState: ${JSON.stringify(report.countsByEngineState)}`,
    ].join("\n");
  }
  return [
    `provider-engine-state audit failed with ${report.errors.length} error(s):`,
    ...report.errors.map(err => `  - ${err}`),
  ].join("\n");
}

function main(): void {
  const { values } = parseArgs({
    args: process.argv.slice(2),
    options: {
      root: { type: "string" },
      json: { type: "boolean" },
    },
  });
  const root = resolve(values.root ?? join(import.meta.dir, ".."));
  const report = auditProviderEngineState(loadAuditInputsFromRoot(root));
  if (values.json) {
    console.log(JSON.stringify(report, null, 2));
  } else {
    (report.ok ? console.log : console.error)(formatAuditReport(report));
  }
  if (!report.ok) process.exitCode = 1;
}

if (import.meta.main) {
  main();
}
