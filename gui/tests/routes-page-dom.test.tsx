import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { Window } from "happy-dom";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { act, createElement } from "react";
import type { Root } from "react-dom/client";
import { handleComboRoutes } from "../../src/server/management/combo-routes";
import { handleModelRoutes } from "../../src/server/management/model-routes";
import type { OcxConfig } from "../../src/types";
import { catalogConvergenceFactory } from "../../tests/helpers/catalog-convergence";
import { clearClientResourceStoresForTests } from "../src/client-resource";
import { en } from "../src/i18n/en";
import { I18nContext, interpolate } from "../src/i18n/shared";
import Routes from "../src/pages/Routes";
import { RouteMergeModal } from "../src/pages/routes/RouteMergeModal";
import { RouteModelRow } from "../src/pages/routes/RouteModelRow";
import { RouteRecentRequests } from "../src/pages/routes/RouteRecentRequests";
import { saveRouteCombo } from "../src/pages/routes/routes-api";
import type {
  RouteComboItem,
  RouteModelRow as RouteModelCatalogRow,
  RouteProviderInfo,
  RouteProviderQuota,
  SameNameCandidate,
} from "../src/pages/routes/routes-types";

const DOM_GLOBALS = ["document", "window", "HTMLElement", "HTMLInputElement", "Node", "IS_REACT_ACT_ENVIRONMENT"] as const;
let prevDescriptors: Record<(typeof DOM_GLOBALS)[number], PropertyDescriptor | undefined>;
let win: Window;
let root: Root | null = null;
let host: HTMLDivElement;
const originalFetch = globalThis.fetch;

beforeEach(async () => {
  win = new Window({ url: "http://127.0.0.1/" });
  prevDescriptors = Object.fromEntries(
    DOM_GLOBALS.map(k => [k, Object.getOwnPropertyDescriptor(globalThis, k)]),
  ) as typeof prevDescriptors;
  Object.defineProperties(globalThis, {
    document: { configurable: true, writable: true, value: win.document },
    window: { configurable: true, writable: true, value: win },
    HTMLElement: { configurable: true, writable: true, value: win.HTMLElement },
    HTMLInputElement: { configurable: true, writable: true, value: win.HTMLInputElement },
    Node: { configurable: true, writable: true, value: win.Node },
    IS_REACT_ACT_ENVIRONMENT: { configurable: true, writable: true, value: true },
  });
  host = win.document.createElement("div") as unknown as HTMLDivElement;
  win.document.body.appendChild(host as unknown as Node);
  const { createRoot } = await import("react-dom/client");
  root = createRoot(host);
});

afterEach(async () => {
  globalThis.fetch = originalFetch;
  if (root) {
    await act(async () => {
      root!.unmount();
    });
    root = null;
  }
  await win.happyDOM.close();
  for (const k of DOM_GLOBALS) {
    const desc = prevDescriptors?.[k];
    if (desc) Object.defineProperty(globalThis, k, desc);
    else Reflect.deleteProperty(globalThis, k);
  }
});

async function renderEl(node: ReturnType<typeof createElement>) {
  await act(async () => {
    root!.render(
      createElement(
        I18nContext.Provider,
        { value: { locale: "en", t: (k, v) => interpolate(en[k] ?? k, v) } },
        node,
      ),
    );
  });
}

describe("Routes cockpit DOM behavior", () => {
  test("RouteModelRow & RouteChannelEditor hide stickyLimit on failover and distinguish unknown/exhausted/metered quota", async () => {
    const providers: RouteProviderInfo[] = [
      { name: "a", authMode: "oauth", disabled: false, models: ["m1"] },
      { name: "b", hasApiKey: true, disabled: false, models: ["m2"] },
      { name: "c", authMode: "oauth", disabled: false, models: ["m3"] },
    ];
    const models: RouteModelCatalogRow[] = [
      { provider: "a", id: "m1", namespaced: "a/m1", disabled: false, contextWindow: 200_000 },
      { provider: "b", id: "m2", namespaced: "b/m2", disabled: false, contextWindow: 200_000 },
      { provider: "c", id: "m3", namespaced: "c/m3", disabled: false, contextWindow: 200_000 },
    ];
    const quotas: Record<string, RouteProviderQuota> = {
      a: { provider: "a", accountCount: 0, availableAccounts: 0, routingState: "unknown", windows: [], hasMeteredHint: false },
      b: { provider: "b", accountCount: 0, availableAccounts: 0, routingState: "unknown", windows: [], hasMeteredHint: true },
      c: { provider: "c", accountCount: 1, availableAccounts: 0, routingState: "exhausted", windows: [], hasMeteredHint: false },
    };
    const combo: RouteComboItem = {
      id: "free",
      model: "combo/free",
      alias: null,
      nativeAlias: false,
      displayName: null,
      strategy: "failover",
      stickyLimit: 1,
      defaultEffort: null,
      imageInput: "auto",
      reasoningEffortMode: "strict",
      targets: [
        { provider: "a", model: "m1", lastResort: false },
        { provider: "b", model: "m2", lastResort: false },
        { provider: "c", model: "m3", lastResort: true },
      ],
    };

    await renderEl(createElement(RouteModelRow, {
      combo,
      providers,
      models,
      quotas,
      expanded: true,
      saving: false,
      toggling: false,
      onToggleExpand: () => {},
      onChangeStrategy: () => {},
      onToggleEnabled: () => {},
      onSaveCombo: async () => ({ ok: true }),
      onDeleteCombo: async () => ({ ok: true }),
    }));

    const quotaLine = host.querySelector(".routes-model-quota-line")?.textContent ?? "";
    expect(quotaLine).toContain("A Quota unknown");
    expect(quotaLine).toContain("B Pay-as-you-go");
    expect(quotaLine).toContain("C 1 accts Exhausted");

    const moreBtn = Array.from(host.querySelectorAll("button")).find(b => b.textContent?.includes("More settings"));
    expect(moreBtn).toBeDefined();
    await act(async () => {
      moreBtn!.click();
    });
    expect(host.querySelector(".routes-more-settings")?.textContent).not.toContain("Sticky requests per batch");

    await renderEl(createElement(RouteModelRow, {
      combo: { ...combo, strategy: "round-robin" },
      providers,
      models,
      quotas,
      expanded: true,
      saving: false,
      toggling: false,
      onToggleExpand: () => {},
      onChangeStrategy: () => {},
      onToggleEnabled: () => {},
      onSaveCombo: async () => ({ ok: true }),
      onDeleteCombo: async () => ({ ok: true }),
    }));
    const moreBtnRr = Array.from(host.querySelectorAll("button")).find(b => b.textContent?.includes("More settings"));
    await act(async () => {
      moreBtnRr!.click();
    });
    expect(host.querySelector(".routes-more-settings")?.textContent).toContain("Sticky requests per batch");
  });

  test("RouteRecentRequests shows physical responder, distinguishes retry vs switch vs 503 failure, and fixes context total", async () => {
    const usage = { inputTokens: 100_000, cacheReadInputTokens: 90_000, cacheCreationInputTokens: 4_000, outputTokens: 340 };
    const entries = [
      {
        requestId: "r1",
        timestamp: Date.now(),
        provider: "a",
        model: "m1",
        status: 503,
        terminalStatus: "failed",
        attempts: [{ provider: "a", model: "m1", status: 503 }],
      },
      {
        requestId: "r2",
        timestamp: Date.now(),
        provider: "a",
        model: "m1",
        status: 200,
        usage,
        attempts: [
          { provider: "a", model: "m1", status: 429 },
          { provider: "a", model: "m1", status: 200 },
        ],
      },
      {
        requestId: "r3",
        timestamp: Date.now(),
        requestedModel: "combo/free",
        provider: "combo",
        model: "combo/free",
        resolvedModel: "m2",
        status: 200,
        usage,
        attempts: [
          { provider: "a", model: "m1", status: 429 },
          { provider: "b", model: "m2", status: 200 },
        ],
      },
    ];
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = new URL(typeof input === "string" ? input : input instanceof URL ? input.href : input.url);
      if (url.pathname === "/api/request-history") return Response.json({ entries });
      if (url.pathname.endsWith("/r3/route-decision")) {
        return Response.json({ summary: { finalProvider: "b", finalModel: "m2" } });
      }
      return Response.json({ summary: { finalProvider: "a", finalModel: "m1" } });
    }) as typeof fetch;

    await renderEl(createElement(RouteRecentRequests, {
      apiBase: "http://127.0.0.1",
      combos: [],
      comboCatalogState: {},
      models: [{ provider: "a", id: "m1", namespaced: "a/m1", disabled: false, contextWindow: 200_000 }],
      providers: [
        { name: "a", disabled: false, models: ["m1"] },
        { name: "b", disabled: false, models: ["m2"] },
      ],
    }));

    const summary = host.querySelector(".routes-requests-summary")?.textContent ?? "";
    expect(summary).toContain("3 recent · 1 switched · 1 errors");

    const rows = host.querySelectorAll("tr.routes-req-row");
    expect(rows.length).toBe(3);
    // Keyboard trigger button exists inside each row.
    expect(rows[0]?.querySelector("button.routes-req-trigger")?.getAttribute("aria-expanded")).toBe("false");

    // Single 503 failure: no "trying next channel" and no "Answered by".
    await act(async () => {
      (rows[0] as HTMLElement).click();
      await Bun.sleep(10);
    });
    const story503 = host.querySelector(".routes-story-panel")?.textContent ?? "";
    expect(story503).toContain("Request failed on A · m1 (503).");
    expect(story503).not.toContain("trying next channel");
    expect(story503).not.toContain("Answered by");

    // Same-target retry: context occupancy is 100K / 200K (50%), not 194K (97%).
    await act(async () => {
      (rows[1] as HTMLElement).click();
      await Bun.sleep(10);
    });
    const storyRetry = host.querySelector(".routes-story-panel")?.textContent ?? "";
    expect(storyRetry).toContain("retrying same channel");
    expect(storyRetry).toContain("100K / 200K (50%)");

    // Combo failover: table row and story show physical responder B · m2, never combo/free.
    expect(rows[2]?.textContent).toContain("A 429 → B · m2");
    expect(rows[2]?.textContent).not.toContain("combo · combo/free");
    await act(async () => {
      (rows[2] as HTMLElement).click();
      await Bun.sleep(10);
    });
    const storyCombo = host.querySelector(".routes-story-panel")?.textContent ?? "";
    expect(storyCombo).toContain("Answered by B · m2");
    expect(storyCombo).not.toContain("Answered by Combo");
  });

  test("RouteMergeModal blocks overwriting existing routes, detects duplicate batch IDs, and skips succeeded items on retry", async () => {
    const providers: RouteProviderInfo[] = [
      { name: "a", disabled: false, models: ["m1", "m2", "test-free", "test:free", "free"] },
      { name: "b", disabled: false, models: ["m1", "m2", "test-free", "test:free", "free"] },
    ];
    const candidates: SameNameCandidate[] = [
      { modelId: "m1", suggestedComboId: "m1", providers: [{ provider: "a", model: "m1" }, { provider: "b", model: "m1" }], alreadyExists: false },
      { modelId: "m2", suggestedComboId: "m2", providers: [{ provider: "a", model: "m2" }, { provider: "b", model: "m2" }], alreadyExists: false },
      { modelId: "test-free", suggestedComboId: "test-free", providers: [{ provider: "a", model: "test-free" }, { provider: "b", model: "test-free" }], alreadyExists: false },
      { modelId: "test:free", suggestedComboId: "test-free", providers: [{ provider: "a", model: "test:free" }, { provider: "b", model: "test:free" }], alreadyExists: false },
      { modelId: "free", suggestedComboId: "free", providers: [{ provider: "a", model: "free" }, { provider: "b", model: "free" }], alreadyExists: true },
    ];
    const calls: string[][] = [];
    let attempt = 0;

    await renderEl(createElement(RouteMergeModal, {
      candidates,
      providers,
      existingIds: new Set(["free"]),
      onClose: () => {},
      onCreate: async items => {
        attempt += 1;
        calls.push(items.map(i => i.id));
        if (attempt === 1) {
          return { created: 2, createdIds: ["m1", "test-free"], failed: [{ id: "m2", error: "temporary failure" }] };
        }
        return { created: items.length, createdIds: items.map(i => i.id), failed: [] };
      },
    }));

    const checkboxes = Array.from(host.querySelectorAll<HTMLInputElement>("input[type=checkbox]"));
    // Existing item `free` is unchecked and disabled; colliding `test:free` is not auto-selected.
    expect(checkboxes.map(cb => [cb.checked, cb.disabled])).toEqual([
      [true, false],
      [true, false],
      [true, false],
      [false, false],
      [false, true],
    ]);

    // Checking colliding `test:free` triggers duplicate-ID alert and disables submit.
    await act(async () => {
      checkboxes[3]!.click();
    });
    expect(host.querySelector("[role=alert]")?.textContent).toContain("test-free");
    const submitBtn = host.querySelector<HTMLButtonElement>(".routes-modal-foot button:last-child")!;
    expect(submitBtn.disabled).toBe(true);

    // Uncheck `test:free` so batch is valid, then submit (partial failure: m1 & test-free succeed, m2 fails).
    await act(async () => {
      checkboxes[3]!.click();
    });
    expect(submitBtn.disabled).toBe(false);
    await act(async () => {
      submitBtn.click();
    });
    expect(calls).toEqual([["m1", "m2", "test-free"]]);

    // Retry must skip already-succeeded `m1` and `test-free` and only submit `m2`.
    await act(async () => {
      submitBtn.click();
    });
    expect(calls).toEqual([["m1", "m2", "test-free"], ["m2"]]);
  });

  test("Routes page rejects concurrent creates from another client in both merge and single create without overwriting, while preserving edits", async () => {
    clearClientResourceStoresForTests();
    const prevHome = process.env.OPENCODEX_HOME;
    const tempHome = mkdtempSync(join(tmpdir(), "ocx-routes-stale-"));
    try {
      process.env.OPENCODEX_HOME = tempHome;
      const modelIds = ["m1", "m2", "test-free", "test:free", "free"];
      const cfg: OcxConfig = {
        port: 10100,
        defaultProvider: "a",
        providers: {
          a: { adapter: "openai-chat", baseUrl: "https://example.invalid/v1", apiKey: "dummy", models: modelIds, liveModels: false },
          b: { adapter: "openai-chat", baseUrl: "https://example.invalid/v1", apiKey: "dummy", models: modelIds, liveModels: false },
        },
        combos: {
          free: {
            strategy: "failover",
            targets: [{ provider: "a", model: "m1" }, { provider: "b", model: "m2" }],
          },
        },
      };
      writeFileSync(join(tempHome, "config.json"), JSON.stringify(cfg));
      const providersDto = ["a", "b"].map(name => ({ name, models: modelIds, authMode: "oauth", disabled: false }));
      const modelsDto = providersDto.flatMap(p => p.models.map(id => ({ id, provider: p.name, disabled: false })));
      const converge = catalogConvergenceFactory()();

      globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
        const url = new URL(typeof input === "string" ? input : input instanceof URL ? input.href : input.url);
        if (url.pathname === "/api/providers") return Response.json(providersDto);
        if (url.pathname === "/api/models") return Response.json(modelsDto);
        if (url.pathname === "/api/request-history") return Response.json({ entries: [] });
        if (url.pathname === "/api/logs") return Response.json({ logs: [] });
        if (url.pathname === "/api/provider-quotas" || url.pathname === "/api/quota-pool") {
          return Response.json({}, { status: 503 });
        }
        const ctx = {
          req: new Request(url, init),
          url,
          config: cfg,
          deps: {},
          principal: "loopback-dashboard" as const,
          convergeCodexCatalog: converge,
          syncClaudeAgentDefsBestEffort: async () => {},
        };
        if (url.pathname === "/api/combos") {
          return (await handleComboRoutes(ctx)) ?? Response.json({ error: "not found" }, { status: 404 });
        }
        if (url.pathname === "/api/model-visibility") {
          return (await handleModelRoutes(ctx)) ?? Response.json({ error: "not found" }, { status: 404 });
        }
        return Response.json({ error: "unexpected" }, { status: 404 });
      }) as typeof fetch;

      await renderEl(createElement(Routes, { apiBase: "http://127.0.0.1" }));
      await act(async () => {
        await Bun.sleep(60);
      });

      // 1. Open merge modal: m1, m2, test-free are selected.
      const toolbarButtons = host.querySelectorAll<HTMLButtonElement>(".routes-toolbar-actions button");
      await act(async () => {
        toolbarButtons[1]!.click();
        await Bun.sleep(20);
      });
      const initialCheckedIds = Array.from(host.querySelectorAll(".routes-merge-item input:checked"))
        .map(el => el.closest("li")?.querySelector("code")?.textContent);
      expect(initialCheckedIds).toEqual(["combo/m1", "combo/m2", "combo/test-free"]);

      // Another client creates `m1` first with custom config.
      const concurrent = await saveRouteCombo("http://127.0.0.1", {
        id: "m1",
        model: "combo/m1",
        alias: null,
        nativeAlias: false,
        displayName: null,
        strategy: "round-robin",
        stickyLimit: 7,
        defaultEffort: null,
        imageInput: "auto",
        reasoningEffortMode: "strict",
        targets: [
          { provider: "b", model: "m2", lastResort: false },
          { provider: "a", model: "m1", lastResort: false },
        ],
      });
      expect(concurrent).toEqual({ ok: true });

      // Submitting the stale merge modal must preserve `m1`, create `m2` & `test-free`, refresh, and report partial error.
      const mergeSubmit = host.querySelector<HTMLButtonElement>(".routes-modal-foot button:last-child")!;
      await act(async () => {
        mergeSubmit.click();
        await Bun.sleep(100);
      });
      expect(cfg.combos?.m1?.strategy).toBe("round-robin");
      expect(cfg.combos?.m1?.stickyLimit).toBe(7);
      expect(cfg.combos?.m1?.targets?.map(t => `${t.provider}/${t.model}`)).toEqual(["b/m2", "a/m1"]);
      expect(cfg.combos?.m2).toBeDefined();
      expect(cfg.combos?.["test-free"]).toBeDefined();
      const mergeAlert = host.querySelector(".routes-modal [role=alert]")?.textContent ?? "";
      expect(mergeAlert).toContain("Created 2, failed 1:");
      expect(mergeAlert).toContain("m1");
      expect(host.textContent).not.toContain("Created 3 routes.");
      // Close merge modal and verify refreshed list includes `m1`, `m2`, `test-free`.
      await act(async () => {
        host.querySelector<HTMLButtonElement>(".routes-modal-foot button:first-child")!.click();
        await Bun.sleep(30);
      });
      expect(host.textContent).toContain("combo/m1");
      expect(host.textContent).toContain("combo/m2");

      // 2. Single create modal: another client creates `solo` after modal opens.
      await act(async () => {
        toolbarButtons[2]!.click();
        await Bun.sleep(20);
      });
      const idInput = host.querySelector<HTMLInputElement>(".routes-create-form input[type=text]")!;
      const valueSetter = Object.getOwnPropertyDescriptor(win.HTMLInputElement.prototype, "value")!.set!;
      await act(async () => {
        valueSetter.call(idInput, "solo");
        idInput.dispatchEvent(new win.Event("input", { bubbles: true }) as unknown as Event);
      });
      expect(idInput.value).toBe("solo");
      const externalSolo = await saveRouteCombo("http://127.0.0.1", {
        id: "solo",
        model: "combo/solo",
        alias: null,
        nativeAlias: false,
        displayName: null,
        strategy: "round-robin",
        stickyLimit: 5,
        defaultEffort: null,
        imageInput: "auto",
        reasoningEffortMode: "strict",
        targets: [{ provider: "b", model: "m2", lastResort: false }],
      });
      expect(externalSolo).toEqual({ ok: true });

      const createSubmit = host.querySelector<HTMLButtonElement>(".routes-modal-foot button:last-child")!;
      await act(async () => {
        createSubmit.click();
        await Bun.sleep(100);
      });
      expect(cfg.combos?.solo?.strategy).toBe("round-robin");
      expect(cfg.combos?.solo?.stickyLimit).toBe(5);
      expect(host.querySelector(".routes-modal [role=alert]")?.textContent).toContain("already exists");
      await act(async () => {
        host.querySelector<HTMLButtonElement>(".routes-modal-foot button:first-child")!.click();
        await Bun.sleep(30);
      });
      expect(host.textContent).toContain("combo/solo");

      // 3. Normal edit on existing route `m1` still works without createOnly rejection.
      const normalEdit = await saveRouteCombo("http://127.0.0.1", {
        id: "m1",
        model: "combo/m1",
        alias: null,
        nativeAlias: false,
        displayName: null,
        strategy: "failover",
        stickyLimit: 1,
        defaultEffort: null,
        imageInput: "auto",
        reasoningEffortMode: "strict",
        targets: [{ provider: "b", model: "m2", lastResort: false }],
      });
      expect(normalEdit).toEqual({ ok: true });
      expect(cfg.combos?.m1?.strategy).toBe("failover");
    } finally {
      clearClientResourceStoresForTests();
      if (prevHome === undefined) delete process.env.OPENCODEX_HOME;
      else process.env.OPENCODEX_HOME = prevHome;
      rmSync(tempHome, { recursive: true, force: true });
    }
  });
});
