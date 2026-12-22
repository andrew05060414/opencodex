import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { Window } from "happy-dom";
import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { en } from "../src/i18n/en";
import { I18nContext, interpolate } from "../src/i18n/shared";
import { RouteMergeModal } from "../src/pages/routes/RouteMergeModal";
import { RouteModelRow } from "../src/pages/routes/RouteModelRow";
import { RouteRecentRequests } from "../src/pages/routes/RouteRecentRequests";
import type {
  RouteComboItem,
  RouteModelRow as RouteModelCatalogRow,
  RouteProviderInfo,
  RouteProviderQuota,
  SameNameCandidate,
} from "../src/pages/routes/routes-types";

const DOM_GLOBALS = ["document", "window", "HTMLElement", "Node", "IS_REACT_ACT_ENVIRONMENT"] as const;
let prevDescriptors: Record<(typeof DOM_GLOBALS)[number], PropertyDescriptor | undefined>;
let win: Window;
let root: Root | null = null;
let host: HTMLDivElement;
const originalFetch = globalThis.fetch;

beforeEach(() => {
  win = new Window({ url: "http://127.0.0.1/" });
  prevDescriptors = Object.fromEntries(
    DOM_GLOBALS.map(k => [k, Object.getOwnPropertyDescriptor(globalThis, k)]),
  ) as typeof prevDescriptors;
  Object.defineProperties(globalThis, {
    document: { configurable: true, writable: true, value: win.document },
    window: { configurable: true, writable: true, value: win },
    HTMLElement: { configurable: true, writable: true, value: win.HTMLElement },
    Node: { configurable: true, writable: true, value: win.Node },
    IS_REACT_ACT_ENVIRONMENT: { configurable: true, writable: true, value: true },
  });
  host = win.document.createElement("div") as unknown as HTMLDivElement;
  win.document.body.appendChild(host as unknown as Node);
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
});
