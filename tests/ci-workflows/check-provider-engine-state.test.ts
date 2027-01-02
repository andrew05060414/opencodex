import { describe, expect, test } from "bun:test";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  auditProviderEngineState,
  CAPABILITY_CHECKLIST_ITEMS,
  findDuplicateJsonKeys,
  loadAuditInputsFromRoot,
  MIN_PHASE15_MANAGEMENT_ROUTES,
  type CapabilityChecklistItem,
  type EngineStateAuditInput,
  type RawEngineStateDoc,
  type RawManagementRoutesDoc,
  type RawRegistryDoc,
} from "../../scripts/check-provider-engine-state";
import { ADAPTER_REGISTRY } from "../../src/adapters/registry";
import { SUPPORTED_ADAPTERS } from "../../src/providers/registry/load";
import { repoPath, repoRoot } from "../helpers/repo-root";

function cloneInputs(): EngineStateAuditInput & {
  registry: RawRegistryDoc;
  capabilityMap: Record<string, string>;
  engineState: RawEngineStateDoc;
  managementRoutes: RawManagementRoutesDoc;
} {
  const base = loadAuditInputsFromRoot(repoRoot());
  return {
    ...base,
    registry: structuredClone(base.registry) as RawRegistryDoc,
    capabilityMap: structuredClone(base.capabilityMap) as Record<string, string>,
    engineState: structuredClone(base.engineState) as RawEngineStateDoc,
    managementRoutes: structuredClone(base.managementRoutes) as RawManagementRoutesDoc,
  };
}

function fullChecklist(): Record<CapabilityChecklistItem, boolean> {
  return Object.fromEntries(CAPABILITY_CHECKLIST_ITEMS.map(item => [item, true])) as Record<
    CapabilityChecklistItem,
    boolean
  >;
}

describe("check-provider-engine-state", () => {
  test("passes on the committed repository data and CLI exits 0", () => {
    const report = auditProviderEngineState(loadAuditInputsFromRoot(repoRoot()));
    expect(report.ok, report.errors.join("\n")).toBe(true);
    expect(report.providerCount).toBe(132);
    expect(report.capabilityFieldCount).toBe(108);
    expect(report.adapterCount).toBe(Object.keys(ADAPTER_REGISTRY).length);
    expect(report.phase15RouteCount).toBeGreaterThanOrEqual(MIN_PHASE15_MANAGEMENT_ROUTES);
    expect(report.countsByEngineState).toEqual({ ts: 132, "rust-internal": 0, "rust-ready": 0, retired: 0 });
    expect(report.countsByExecutionPath["key-only"]).toBe(1);
    expect(report.countsByExecutionPath.cli).toBe(11);
    expect(report.countsByExecutionPath["bun-adapter"]).toBe(120);

    const cli = Bun.spawnSync([process.execPath, repoPath("scripts/check-provider-engine-state.ts"), "--json"], {
      stdout: "pipe",
      stderr: "pipe",
    });
    expect(cli.exitCode, cli.stderr.toString()).toBe(0);
    const parsed = JSON.parse(cli.stdout.toString()) as { ok: boolean; providerCount: number };
    expect(parsed.ok).toBe(true);
    expect(parsed.providerCount).toBe(132);
  });

  test("accepts a structured rust-ready promotion with all 11 checklist items true and golden/PR evidence", () => {
    const input = cloneInputs();
    input.engineState.providers.deepseek = {
      executionPath: "rust",
      engineState: "rust-ready",
      checklist: fullChecklist(),
      evidence: {
        golden: "native/ocx-e2e/cases/responses/responses.r01_gated_stream",
        pr: "PR-10784",
      },
    };
    input.engineState.providers["mimo-free"] = {
      executionPath: "retired",
      engineState: "retired",
    };
    const report = auditProviderEngineState(input);
    expect(report.ok, report.errors.join("\n")).toBe(true);
    expect(report.countsByEngineState["rust-ready"]).toBe(1);
    expect(report.countsByEngineState.retired).toBe(1);
    expect(report.countsByExecutionPath.rust).toBe(1);
    expect(report.countsByExecutionPath.retired).toBe(1);
  });

  test("rejects missing, extra, or invalid provider engine-state entries and path/state mismatches", () => {
    const missing = cloneInputs();
    delete missing.engineState.providers.openai;
    expect(auditProviderEngineState(missing).ok).toBe(false);
    expect(auditProviderEngineState(missing).errors.some(e => e.includes('missing provider "openai"'))).toBe(true);

    const extra = cloneInputs();
    extra.engineState.providers["ghost-provider"] = "ts";
    expect(auditProviderEngineState(extra).ok).toBe(false);
    expect(auditProviderEngineState(extra).errors.some(e => e.includes('unknown provider "ghost-provider"'))).toBe(true);

    const wrongDefault = cloneInputs();
    wrongDefault.engineState.defaultEngine = "rust";
    expect(auditProviderEngineState(wrongDefault).ok).toBe(false);

    const bareRustReady = cloneInputs();
    bareRustReady.engineState.providers.deepseek = "rust-ready";
    expect(auditProviderEngineState(bareRustReady).ok).toBe(false);

    const cliAsRust = cloneInputs();
    cliAsRust.engineState.providers["claude-cli"] = {
      executionPath: "rust",
      engineState: "rust-ready",
      checklist: fullChecklist(),
      evidence: ["native/ocx-e2e/cases/acp/run.ts"],
    };
    const cliReport = auditProviderEngineState(cliAsRust);
    expect(cliReport.ok).toBe(false);
    expect(cliReport.errors.some(e => e.includes('incompatible with adapter "claude-cli"'))).toBe(true);

    const nonDeprecatedRetired = cloneInputs();
    nonDeprecatedRetired.engineState.providers.openai = {
      executionPath: "retired",
      engineState: "retired",
    };
    expect(auditProviderEngineState(nonDeprecatedRetired).ok).toBe(false);

    const statePathDisagreement = cloneInputs();
    statePathDisagreement.engineState.providers.deepseek = {
      executionPath: "bun-adapter",
      engineState: "rust-ready",
      checklist: fullChecklist(),
      evidence: ["native/ocx-e2e/cases/responses/responses.r01_gated_stream"],
    };
    expect(auditProviderEngineState(statePathDisagreement).ok).toBe(false);

    const rustPathOnTsState = cloneInputs();
    rustPathOnTsState.engineState.providers.deepseek = {
      executionPath: "rust",
      engineState: "ts",
    };
    const rustOnTsReport = auditProviderEngineState(rustPathOnTsState);
    expect(rustOnTsReport.ok).toBe(false);
    expect(rustOnTsReport.errors.some(e => e.includes("disagree on rust execution"))).toBe(true);

    const nonObjectRow = cloneInputs();
    (nonObjectRow.registry.providers as unknown[]).push(null);
    const nonObjReport = auditProviderEngineState(nonObjectRow);
    expect(nonObjReport.ok).toBe(false);
    expect(nonObjReport.errors.some(e => e.includes("must be an object"))).toBe(true);
  });

  test("rejects any rust-ready entry missing even one of the 11 checklist items or golden/PR evidence", () => {
    for (const item of CAPABILITY_CHECKLIST_ITEMS) {
      const falseItem = cloneInputs();
      const checklist = fullChecklist();
      checklist[item] = false;
      falseItem.engineState.providers.deepseek = {
        executionPath: "rust",
        engineState: "rust-ready",
        checklist,
        evidence: { golden: "native/ocx-e2e/cases/responses/responses.r01_gated_stream", pr: "PR-10784" },
      };
      const report = auditProviderEngineState(falseItem);
      expect(report.ok).toBe(false);
      expect(report.errors.some(e => e.includes(`"${item}"`))).toBe(true);
    }

    const noEvidence = cloneInputs();
    noEvidence.engineState.providers.deepseek = {
      executionPath: "rust",
      engineState: "rust-ready",
      checklist: fullChecklist(),
    };
    expect(auditProviderEngineState(noEvidence).ok).toBe(false);
    expect(auditProviderEngineState(noEvidence).errors.some(e => e.includes("evidence"))).toBe(true);

    const internalNoEvidence = cloneInputs();
    internalNoEvidence.engineState.providers.deepseek = {
      executionPath: "rust",
      engineState: "rust-internal",
      evidence: [],
    };
    expect(auditProviderEngineState(internalNoEvidence).ok).toBe(false);

    const malformedEvidence = cloneInputs();
    malformedEvidence.engineState.providers.deepseek = {
      executionPath: "rust",
      engineState: "rust-ready",
      checklist: fullChecklist(),
      evidence: { golden: "", pr: "PR-10784" },
    };
    expect(auditProviderEngineState(malformedEvidence).ok).toBe(false);

    const duplicateKeyErrors = findDuplicateJsonKeys(
      '{"schemaVersion":1,"defaultEngine":"ts","providers":{"deepseek":"rust-ready","deepseek":"ts"}}',
      "engine-state.v1.json",
    );
    expect(duplicateKeyErrors.length).toBe(1);
    expect(duplicateKeyErrors[0]).toContain("providers.deepseek");
  });

  test("rejects unmapped request-shaping fields and silent capability-map gaps", () => {
    const missingMapKey = cloneInputs();
    delete missingMapKey.capabilityMap.parallelToolCalls;
    const missingReport = auditProviderEngineState(missingMapKey);
    expect(missingReport.ok).toBe(false);
    expect(missingReport.errors.some(e => e.includes("parallelToolCalls"))).toBe(true);

    const extraMapKey = cloneInputs();
    extraMapKey.capabilityMap.undocumentedQuirk = "provider.undocumentedQuirk";
    const extraReport = auditProviderEngineState(extraMapKey);
    expect(extraReport.ok).toBe(false);
    expect(extraReport.errors.some(e => e.includes("undocumentedQuirk"))).toBe(true);

    const unmappedFieldOnRow = cloneInputs();
    unmappedFieldOnRow.registry.providers[0]!.silentFallbackFlag = true;
    const fieldReport = auditProviderEngineState(unmappedFieldOnRow);
    expect(fieldReport.ok).toBe(false);
    expect(fieldReport.errors.some(e => e.includes("silentFallbackFlag"))).toBe(true);

    const missingRequires = cloneInputs();
    const xai = missingRequires.registry.providers.find(row => row.id === "xai")!;
    xai.requires = (xai.requires ?? []).filter(cap => cap !== "provider.parallelToolCalls");
    const reqReport = auditProviderEngineState(missingRequires);
    expect(reqReport.ok).toBe(false);
    expect(reqReport.errors.some(e => e.includes("provider.parallelToolCalls"))).toBe(true);
  });

  test("rejects premature TS adapter deletion", () => {
    const input = cloneInputs();
    const shrunkAdapters = { ...ADAPTER_REGISTRY } as Record<string, { create?: unknown }>;
    delete shrunkAdapters["openai-chat"];
    input.liveAdapters = shrunkAdapters;
    const report = auditProviderEngineState(input);
    expect(report.ok).toBe(false);
    expect(report.errors.some(e => e.includes('TS adapter "openai-chat" was prematurely deleted'))).toBe(true);

    const shrunkSupported = cloneInputs();
    const nextSupported = { ...SUPPORTED_ADAPTERS } as Record<string, boolean>;
    delete nextSupported.anthropic;
    shrunkSupported.supportedAdapters = nextSupported;
    const supReport = auditProviderEngineState(shrunkSupported);
    expect(supReport.ok).toBe(false);
    expect(supReport.errors.some(e => e.includes("anthropic"))).toBe(true);
  });

  test("rejects unaccounted Phase 15 management routes and unreasoned 501 responses", () => {
    const unreasoned501 = cloneInputs();
    const firstP15 = unreasoned501.managementRoutes.routes.find(route => route.phase === "15")!;
    firstP15.engine = "501";
    const report501 = auditProviderEngineState(unreasoned501);
    expect(report501.ok).toBe(false);
    expect(report501.errors.some(e => e.includes("501 route"))).toBe(true);

    const exempt501Bypass = cloneInputs();
    const exemptP15 = exempt501Bypass.managementRoutes.routes.find(route => route.phase === "15" && route.exempt?.why)!;
    exemptP15.engine = "501";
    const exempt501Report = auditProviderEngineState(exempt501Bypass);
    expect(exempt501Report.ok).toBe(false);
    expect(exempt501Report.errors.some(e => e.includes("501 route"))).toBe(true);

    const bogusEngineWithStatus501 = cloneInputs();
    const bogusTarget = bogusEngineWithStatus501.managementRoutes.routes.find(route => route.phase === "15")!;
    bogusTarget.engine = "bogus";
    bogusTarget.status = 501;
    bogusTarget.reason = "not enough";
    expect(auditProviderEngineState(bogusEngineWithStatus501).ok).toBe(false);

    const reasoned501 = cloneInputs();
    const reasonedTarget = reasoned501.managementRoutes.routes.find(route => route.phase === "15")!;
    reasonedTarget.engine = "501";
    reasonedTarget.reason = "Deferred to Rust host follow-up";
    expect(auditProviderEngineState(reasoned501).ok).toBe(true);

    const unknownEngine = cloneInputs();
    const badEngineTarget = unknownEngine.managementRoutes.routes.find(route => route.phase === "15")!;
    badEngineTarget.engine = "untracked";
    expect(auditProviderEngineState(unknownEngine).ok).toBe(false);

    const truncatedRoutes = cloneInputs();
    truncatedRoutes.managementRoutes.routes = truncatedRoutes.managementRoutes.routes.filter(route => route.phase !== "15");
    const truncReport = auditProviderEngineState(truncatedRoutes);
    expect(truncReport.ok).toBe(false);
    expect(truncReport.errors.some(e => e.includes(`at least ${MIN_PHASE15_MANAGEMENT_ROUTES}`))).toBe(true);
  });

  test("CLI exits non-zero when pointed at a mutated fixture root", () => {
    const scratch = mkdtempSync(join(tmpdir(), "ocx-engine-state-audit-"));
    try {
      mkdirSync(join(scratch, "data/providers"), { recursive: true });
      mkdirSync(join(scratch, "contracts"), { recursive: true });
      cpSync(repoPath("data/providers/registry.v1.json"), join(scratch, "data/providers/registry.v1.json"));
      cpSync(repoPath("data/providers/capability-map.json"), join(scratch, "data/providers/capability-map.json"));
      cpSync(repoPath("contracts/management-routes.json"), join(scratch, "contracts/management-routes.json"));
      const mutated = JSON.parse(readFileSync(repoPath("data/providers/engine-state.v1.json"), "utf8")) as RawEngineStateDoc;
      mutated.providers.deepseek = { executionPath: "rust", engineState: "rust-ready" };
      writeFileSync(join(scratch, "data/providers/engine-state.v1.json"), JSON.stringify(mutated, null, 2));

      const cli = Bun.spawnSync(
        [process.execPath, repoPath("scripts/check-provider-engine-state.ts"), "--root", scratch],
        { stdout: "pipe", stderr: "pipe" },
      );
      expect(cli.exitCode).toBe(1);
      expect(cli.stderr.toString()).toContain("provider deepseek: rust-ready requires a complete 11-item checklist");
    } finally {
      rmSync(scratch, { recursive: true, force: true });
    }
  });
});
