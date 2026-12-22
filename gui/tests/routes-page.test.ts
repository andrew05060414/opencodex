import { describe, expect, test } from "bun:test";
import {
  buildProviderDisplayLabels,
  cacheHitRate,
  comboDraftDirty,
  exclusionReasonKey,
  extractAttemptTransitions,
  findSameNameCandidates,
  formatContextTokens,
  moveArrayItem,
  pickDisplayQuotaWindows,
  quotaTone,
  resolveComboContextSummary,
  sanitizeComboIdFromModel,
  summarizeRequestBatch,
} from "../src/pages/routes/routes-helpers";
import type { RouteComboItem, RouteModelRow, RouteProviderInfo, RouteProviderQuota, RouteRequestRow } from "../src/pages/routes/routes-types";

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

  test("quotaTone maps remaining percentages and exhaustion accurately", () => {
    expect(quotaTone(72)).toBe("ok");
    expect(quotaTone(50)).toBe("warn");
    expect(quotaTone(20)).toBe("warn");
    expect(quotaTone(19)).toBe("bad");
    expect(quotaTone(80, true)).toBe("bad");
    expect(quotaTone(undefined)).toBe("unknown");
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

  test("cacheHitRate divides cache reads by total input including cache writes", () => {
    expect(cacheHitRate({ inputTokens: 10, cacheReadInputTokens: 80, cacheCreationInputTokens: 10 })).toBe(80);
    expect(cacheHitRate({ inputTokens: 100, cacheReadInputTokens: undefined, cacheCreationInputTokens: 0 })).toBeNull();
    expect(cacheHitRate({ inputTokens: 0, cacheReadInputTokens: 0, cacheCreationInputTokens: 0 })).toBeNull();
  });

  test("extractAttemptTransitions and summarizeRequestBatch surface failovers and errors", () => {
    const switchedRow: RouteRequestRow = {
      id: "r1",
      timestamp: 1000,
      requestedModel: "claude-opus-5-5",
      provider: "zed",
      model: "claude-opus-5-5",
      status: 200,
      attempts: [
        { provider: "openai", model: "claude-opus-5-5", status: 429 },
        { provider: "zed", model: "claude-opus-5-5", status: 200 },
      ],
      hasRouteDecision: true,
    };
    const errorRow: RouteRequestRow = {
      id: "r2",
      timestamp: 2000,
      requestedModel: "gpt-6.1-sol",
      provider: "openai",
      model: "gpt-6.1-sol",
      status: 502,
      attempts: [],
      hasRouteDecision: false,
    };
    const transitions = extractAttemptTransitions(switchedRow);
    expect(transitions.switched).toBe(true);
    expect(transitions.failedAttempts).toHaveLength(1);
    expect(transitions.failedAttempts[0]?.status).toBe(429);
    expect(summarizeRequestBatch([switchedRow, errorRow])).toEqual({ total: 2, switched: 1, errors: 1 });
  });

  test("findSameNameCandidates groups identical bare models across enabled providers and marks existing combos", () => {
    const providers: RouteProviderInfo[] = [
      { name: "anthropic", disabled: false, models: [] },
      { name: "antigravity", disabled: false, models: [] },
      { name: "offline-p", disabled: true, models: [] },
    ];
    const models: RouteModelRow[] = [
      { provider: "anthropic", id: "claude-opus-5-5", namespaced: "anthropic/claude-opus-5-5", disabled: false, contextWindow: 200_000 },
      { provider: "antigravity", id: "claude-opus-5-5", namespaced: "antigravity/claude-opus-5-5", disabled: false, contextWindow: 1_000_000 },
      { provider: "anthropic", id: "claude-sonnet-5-5", namespaced: "anthropic/claude-sonnet-5-5", disabled: false, contextWindow: 200_000 },
      { provider: "antigravity", id: "vendor/claude-sonnet-5-5", namespaced: "antigravity/vendor/claude-sonnet-5-5", disabled: false, contextWindow: 200_000 },
      { provider: "anthropic", id: "only-one", namespaced: "anthropic/only-one", disabled: false },
      { provider: "offline-p", id: "only-one", namespaced: "offline-p/only-one", disabled: false },
    ];
    const candidates = findSameNameCandidates(models, providers, [BASE_COMBO]);
    expect(candidates.map(c => c.modelId)).toEqual(["claude-sonnet-5-5", "claude-opus-5-5"]);
    expect(candidates[0]?.alreadyExists).toBe(false);
    expect(candidates[1]?.alreadyExists).toBe(true);
    expect(candidates[1]?.minContextWindow).toBe(200_000);
  });

  test("comboDraftDirty detects lastResort toggle and reorder", () => {
    const reordered: RouteComboItem = {
      ...BASE_COMBO,
      targets: moveArrayItem(BASE_COMBO.targets, 0, 1),
    };
    expect(comboDraftDirty(BASE_COMBO, reordered)).toBe(true);

    const toggled: RouteComboItem = {
      ...BASE_COMBO,
      targets: [
        { ...BASE_COMBO.targets[0]!, lastResort: true },
        { ...BASE_COMBO.targets[1]! },
      ],
    };
    expect(comboDraftDirty(BASE_COMBO, toggled)).toBe(true);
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
});
