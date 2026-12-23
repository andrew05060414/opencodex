import { describe, expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { handleManagementAPI } from "../../src/server/management-api";
import { calculateCacheHitRate } from "../../src/usage/summary";
import type { OcxConfig } from "../../src/types";
import { loadRoutesSnapshot, saveRouteCombo } from "../src/pages/routes/routes-api";
import {
  buildProviderDisplayLabels,
  cacheHitRate,
  classifyNoWindowQuotaState,
  comboDraftDirty,
  defaultMergeSelectionKeys,
  exclusionReasonKey,
  extractAttemptTransitions,
  findDuplicateBatchComboIds,
  findSameNameCandidates,
  formatContextTokens,
  moveArrayItem,
  pickDisplayQuotaWindows,
  quotaTone,
  resolveComboContextSummary,
  sanitizeComboIdFromModel,
  summarizeRequestBatch,
} from "../src/pages/routes/routes-helpers";
import type {
  RouteComboItem,
  RouteModelRow,
  RouteProviderInfo,
  RouteProviderQuota,
  RouteRequestRow,
} from "../src/pages/routes/routes-types";

const BASE_COMBO: RouteComboItem = {
  id: "claude-opus-5-5",
  model: "combo/claude-opus-5-5",
  alias: null,
  nativeAlias: false,
  displayName: null,
  strategy: "failover",
  stickyLimit: 1,
  defaultEffort: null,
  imageInput: "auto",
  reasoningEffortMode: "strict",
  targets: [
    { provider: "anthropic", model: "claude-opus-5-5", lastResort: false },
    { provider: "antigravity", model: "claude-opus-5-5", lastResort: true },
  ],
};

describe("routes helpers", () => {
  test("formatContextTokens formats K and M units cleanly", () => {
    expect(formatContextTokens(undefined)).toBe("—");
    expect(formatContextTokens(0)).toBe("—");
    expect(formatContextTokens(200_000)).toBe("200K");
    expect(formatContextTokens(1_000_000)).toBe("1M");
    expect(formatContextTokens(1_050_000)).toBe("1.1M");
  });

  test("resolveComboContextSummary prefers reported window and falls back to minimum target window", () => {
    const models: RouteModelRow[] = [
      { provider: "anthropic", id: "claude-opus-5-5", namespaced: "anthropic/claude-opus-5-5", disabled: false, contextWindow: 200_000 },
      { provider: "antigravity", id: "claude-opus-5-5", namespaced: "antigravity/claude-opus-5-5", disabled: false, contextWindow: 1_000_000 },
    ];
    const providerMap = new Map<string, RouteProviderInfo>();

    const estimated = resolveComboContextSummary(BASE_COMBO, undefined, models, providerMap);
    expect(estimated.reported).toBe(200_000);
    expect(estimated.estimated).toBe(true);
    expect(estimated.perTarget).toEqual([200_000, 1_000_000]);

    const reported = resolveComboContextSummary(BASE_COMBO, { contextWindow: 180_000 }, models, providerMap);
    expect(reported.reported).toBe(180_000);
    expect(reported.estimated).toBe(false);
  });

  test("quotaTone and classifyNoWindowQuotaState distinguish unknown, exhausted, and metered", () => {
    expect(quotaTone(72)).toBe("ok");
    expect(quotaTone(50)).toBe("warn");
    expect(quotaTone(20)).toBe("warn");
    expect(quotaTone(19)).toBe("bad");
    expect(quotaTone(80, true)).toBe("bad");
    expect(quotaTone(undefined)).toBe("unknown");

    expect(classifyNoWindowQuotaState(undefined, false)).toBe("unknown");
    expect(classifyNoWindowQuotaState({
      provider: "a",
      accountCount: 1,
      availableAccounts: 0,
      routingState: "unknown",
      windows: [],
      hasMeteredHint: false,
    })).toBe("unknown");
    expect(classifyNoWindowQuotaState({
      provider: "a",
      accountCount: 1,
      availableAccounts: 0,
      routingState: "exhausted",
      windows: [],
      hasMeteredHint: false,
    })).toBe("exhausted");
    expect(classifyNoWindowQuotaState({
      provider: "api",
      accountCount: 0,
      availableAccounts: 0,
      routingState: "unknown",
      windows: [],
      hasMeteredHint: true,
    })).toBe("metered");
    expect(classifyNoWindowQuotaState(undefined, true)).toBe("metered");
  });

  test("pickDisplayQuotaWindows skips model-scoped windows and prioritizes weekly then 5h", () => {
    const quota: RouteProviderQuota = {
      provider: "anthropic",
      accountCount: 2,
      availableAccounts: 2,
      routingState: "available",
      hasMeteredHint: false,
      windows: [
        { id: "m", kind: "monthly", label: "30d", usedPercent: 10, remainingPercent: 90 },
        { id: "scoped", kind: "weekly", label: "opus", usedPercent: 5, remainingPercent: 95, scopeModel: "claude-opus" },
        { id: "h5", kind: "burst_5h", label: "5h", usedPercent: 40, remainingPercent: 60 },
        { id: "wk", kind: "weekly", label: "7d", usedPercent: 20, remainingPercent: 80 },
      ],
    };
    expect(pickDisplayQuotaWindows(quota).map(w => w.id)).toEqual(["wk", "h5"]);
  });

  test("cacheHitRate matches OpenCodex summary semantics (inputTokens already includes cache)", () => {
    expect(cacheHitRate({ inputTokens: 100_000, cacheReadInputTokens: 90_000 })).toBe(
      Math.round(calculateCacheHitRate(true, 100_000, 90_000)! * 100),
    );
    expect(cacheHitRate({ inputTokens: 100_000, cacheReadInputTokens: 90_000 })).toBe(90);
    expect(cacheHitRate({ inputTokens: 100, cacheReadInputTokens: undefined })).toBeNull();
    expect(cacheHitRate({ inputTokens: 0, cacheReadInputTokens: 0 })).toBeNull();
  });

  test("extractAttemptTransitions distinguishes switch, same-target retry, combo responder, and final failure", () => {
    const comboSwitchedRow: RouteRequestRow = {
      id: "r1",
      timestamp: 1000,
      requestedModel: "combo/free",
      provider: "combo",
      model: "combo/free",
      resolvedModel: "m2",
      status: 200,
      attempts: [
        { provider: "a", model: "m1", status: 429 },
        { provider: "b", model: "m2", status: 200 },
      ],
      hasRouteDecision: true,
    };
    const sameTargetRetryRow: RouteRequestRow = {
      id: "r2",
      timestamp: 1500,
      requestedModel: "m1",
      provider: "a",
      model: "m1",
      status: 200,
      attempts: [
        { provider: "a", model: "m1", status: 429 },
        { provider: "a", model: "m1", status: 200 },
      ],
      hasRouteDecision: true,
    };
    const singleFailedRow: RouteRequestRow = {
      id: "r3",
      timestamp: 2000,
      requestedModel: "m1",
      provider: "a",
      model: "m1",
      status: 503,
      terminalStatus: "failed",
      attempts: [{ provider: "a", model: "m1", status: 503 }],
      hasRouteDecision: false,
    };
    const comboDecisionFallbackRow: RouteRequestRow = {
      id: "r4",
      timestamp: 2500,
      requestedModel: "combo/free",
      provider: "combo",
      model: "combo/free",
      status: 200,
      attempts: [],
      hasRouteDecision: true,
    };

    const switched = extractAttemptTransitions(comboSwitchedRow);
    expect(switched.switched).toBe(true);
    expect(switched.retried).toBe(false);
    expect(switched.failed).toBe(false);
    expect(switched.finalProvider).toBe("b");
    expect(switched.finalModel).toBe("m2");
    expect(switched.transitions).toHaveLength(1);
    expect(switched.transitions[0]?.kind).toBe("switch");

    const retried = extractAttemptTransitions(sameTargetRetryRow);
    expect(retried.switched).toBe(false);
    expect(retried.retried).toBe(true);
    expect(retried.transitions).toHaveLength(1);
    expect(retried.transitions[0]?.kind).toBe("retry");

    const failed = extractAttemptTransitions(singleFailedRow);
    expect(failed.switched).toBe(false);
    expect(failed.retried).toBe(false);
    expect(failed.failed).toBe(true);
    expect(failed.transitions).toHaveLength(0);
    expect(failed.finalStatus).toBe(503);

    const viaDecision = extractAttemptTransitions(comboDecisionFallbackRow, {
      requestId: "r4",
      routeKind: "combo",
      selected: { provider: "b", model: "m2" },
      finalProvider: "b",
      finalModel: "m2",
      candidates: [],
      affinity: null,
      attempts: [],
      outcome: { status: 200 },
    });
    expect(viaDecision.finalProvider).toBe("b");
    expect(viaDecision.finalModel).toBe("m2");

    expect(summarizeRequestBatch([comboSwitchedRow, sameTargetRetryRow, singleFailedRow])).toEqual({
      total: 3,
      switched: 1,
      errors: 1,
    });
  });

  test("findSameNameCandidates and batch helpers detect existing combos and duplicate sanitized IDs", () => {
    const providers: RouteProviderInfo[] = [
      { name: "anthropic", disabled: false, models: [] },
      { name: "antigravity", disabled: false, models: [] },
      { name: "offline-p", disabled: true, models: [] },
    ];
    const models: RouteModelRow[] = [
      { provider: "anthropic", id: "claude-opus-5-5", namespaced: "anthropic/claude-opus-5-5", disabled: false, contextWindow: 200_000 },
      { provider: "antigravity", id: "claude-opus-5-5", namespaced: "antigravity/claude-opus-5-5", disabled: false, contextWindow: 1_000_000 },
      { provider: "anthropic", id: "test-free", namespaced: "anthropic/test-free", disabled: false },
      { provider: "antigravity", id: "test-free", namespaced: "antigravity/test-free", disabled: false },
      { provider: "anthropic", id: "test:free", namespaced: "anthropic/test:free", disabled: false },
      { provider: "antigravity", id: "test:free", namespaced: "antigravity/test:free", disabled: false },
      { provider: "anthropic", id: "only-one", namespaced: "anthropic/only-one", disabled: false },
      { provider: "offline-p", id: "only-one", namespaced: "offline-p/only-one", disabled: false },
    ];
    const candidates = findSameNameCandidates(models, providers, [BASE_COMBO]);
    expect(candidates.map(c => c.modelId)).toEqual(["test-free", "test:free", "claude-opus-5-5"]);
    expect(candidates[2]?.alreadyExists).toBe(true);
    expect(findDuplicateBatchComboIds(candidates)).toEqual(["test-free"]);
    expect(defaultMergeSelectionKeys(candidates)).toEqual(["test-free"]);
  });

  test("comboDraftDirty detects cooldown/policy clearing, lastResort toggle, and reorder", () => {
    const reordered: RouteComboItem = {
      ...BASE_COMBO,
      targets: moveArrayItem(BASE_COMBO.targets, 0, 1),
    };
    expect(comboDraftDirty(BASE_COMBO, reordered)).toBe(true);

    const withCooldown: RouteComboItem = {
      ...BASE_COMBO,
      waitForCooldownMs: 12_000,
      cooldownWaitPolicy: "before-last-resort",
    };
    expect(comboDraftDirty(withCooldown, { ...withCooldown, waitForCooldownMs: 0 })).toBe(true);
    expect(comboDraftDirty(withCooldown, { ...withCooldown, cooldownWaitPolicy: null })).toBe(true);
    expect(comboDraftDirty(BASE_COMBO, { ...BASE_COMBO, waitForCooldownMs: 0, cooldownWaitPolicy: null })).toBe(false);
    expect(comboDraftDirty(BASE_COMBO, { ...BASE_COMBO, stickyLimit: 7 })).toBe(false);
    expect(comboDraftDirty(
      { ...BASE_COMBO, strategy: "round-robin", stickyLimit: 1 },
      { ...BASE_COMBO, strategy: "round-robin", stickyLimit: 7 },
    )).toBe(true);

    expect(sanitizeComboIdFromModel("vendor/model name:1")).toBe("vendor-model-name-1");
    expect(exclusionReasonKey("cooldown")).toBe("routes.reason.cooldown");
    expect(exclusionReasonKey("unknown-future-code")).toBeNull();
  });

  test("buildProviderDisplayLabels disambiguates colliding provider names with their raw id", () => {
    const labels = buildProviderDisplayLabels(
      ["anthropic", "anthropic2", "google-antigravity"],
      id => (id.startsWith("anthropic") ? "Anthropic Claude" : "Google Antigravity"),
    );
    expect(labels).toEqual({
      anthropic: "Anthropic Claude (anthropic)",
      anthropic2: "Anthropic Claude (anthropic2)",
      "google-antigravity": "Google Antigravity",
    });
  });

  test("saveRouteCombo round-trips waitForCooldownMs=0 and cooldownWaitPolicy=null through handleManagementAPI", async () => {
    const prevHome = process.env.OPENCODEX_HOME;
    const prevFetch = globalThis.fetch;
    const tempHome = mkdtempSync(join(tmpdir(), "ocx-routes-roundtrip-"));
    try {
      process.env.OPENCODEX_HOME = tempHome;
      const cfg: OcxConfig = {
        port: 10100,
        defaultProvider: "a",
        providers: {
          a: { adapter: "openai-chat", baseUrl: "https://example.invalid/v1", apiKey: "dummy", models: ["m1"], liveModels: false },
          b: { adapter: "openai-chat", baseUrl: "https://example.invalid/v1", apiKey: "dummy", models: ["m2"], liveModels: false },
        },
        combos: {
          free: {
            strategy: "failover",
            waitForCooldownMs: 12_000,
            cooldownWaitPolicy: "before-last-resort",
            targets: [
              { provider: "a", model: "m1" },
              { provider: "b", model: "m2", lastResort: true },
            ],
          },
        },
      };
      writeFileSync(join(tempHome, "config.json"), JSON.stringify(cfg));
      globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
        const url = new URL(typeof input === "string" ? input : input instanceof URL ? input.href : input.url);
        if (url.pathname === "/api/quota-pool" || url.pathname === "/api/provider-quotas") {
          return Response.json({}, { status: 503 });
        }
        if (url.pathname === "/api/models") {
          return Response.json([
            { provider: "a", id: "m1", disabled: false },
            { provider: "b", id: "m2", disabled: false },
          ]);
        }
        if (url.pathname === "/api/providers") {
          return Response.json([
            { name: "a", adapter: "openai-chat", authMode: "oauth", disabled: false, models: ["m1"] },
            { name: "b", adapter: "openai-chat", hasApiKey: true, disabled: false, models: ["m2"] },
          ]);
        }
        const headers = new Headers(init?.headers);
        headers.set("Host", url.host);
        const res = await handleManagementAPI(new Request(url, { ...init, headers }), url, cfg, {});
        return res ?? Response.json({ error: "not found" }, { status: 404 });
      }) as typeof fetch;

      const before = await loadRoutesSnapshot("http://127.0.0.1");
      expect(before.combos[0]?.waitForCooldownMs).toBe(12_000);
      expect(before.combos[0]?.cooldownWaitPolicy).toBe("before-last-resort");
      // Both quota endpoints returned 503: never mislabel providers as metered.
      expect(before.quotas.a?.hasMeteredHint).toBe(false);
      expect(before.quotas.b?.hasMeteredHint).toBe(false);

      const cleared = await saveRouteCombo("http://127.0.0.1", {
        ...before.combos[0]!,
        waitForCooldownMs: 0,
        cooldownWaitPolicy: null,
        targets: before.combos[0]!.targets.map(target => ({ ...target, lastResort: false })),
      });
      expect(cleared).toEqual({ ok: true });

      const after = await loadRoutesSnapshot("http://127.0.0.1");
      expect(after.combos[0]?.waitForCooldownMs).toBeUndefined();
      expect(after.combos[0]?.cooldownWaitPolicy).toBeUndefined();
      expect(after.combos[0]?.targets[1]?.lastResort).toBeUndefined();
    } finally {
      globalThis.fetch = prevFetch;
      if (prevHome === undefined) delete process.env.OPENCODEX_HOME;
      else process.env.OPENCODEX_HOME = prevHome;
      rmSync(tempHome, { recursive: true, force: true });
    }
  });
});
