import { afterEach, beforeEach, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { getConfigPath, saveConfig } from "../../src/config";
import { handleManagementAPI } from "../../src/server/management-api";
import type { OcxConfig } from "../../src/types";
import { catalogConvergenceFactory } from "../helpers/catalog-convergence";
import { ManagementRequest } from "../helpers/management-auth";
import { createTempHome, type TempHome } from "../helpers/temp-home";

let home: TempHome;
let previousClaudeConfigDir: string | undefined;
beforeEach(() => {
  home = createTempHome("ocx-combo-create-race-");
  previousClaudeConfigDir = process.env.CLAUDE_CONFIG_DIR;
  process.env.CLAUDE_CONFIG_DIR = home.path("claude");
});
afterEach(() => {
  if (previousClaudeConfigDir === undefined) delete process.env.CLAUDE_CONFIG_DIR;
  else process.env.CLAUDE_CONFIG_DIR = previousClaudeConfigDir;
  home.remove();
});

function putCombo(config: OcxConfig, body: unknown): Promise<Response | null> {
  const req = new ManagementRequest("http://localhost/api/combos", {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  return handleManagementAPI(req, new URL(req.url), config, {
    createManagementConvergeCodex: catalogConvergenceFactory(),
  });
}

test("concurrent createOnly PUTs for one id: one 200, one 409 combo_exists, first save kept", async () => {
  const config: OcxConfig = {
    port: 10100,
    defaultProvider: "a",
    providers: {
      a: { adapter: "openai-chat", baseUrl: "https://a.example/v1", apiKey: "ka", models: ["m1"], liveModels: false },
      b: { adapter: "openai-chat", baseUrl: "https://b.example/v1", apiKey: "kb", models: ["m2"], liveModels: false },
    },
    combos: {},
  };
  saveConfig(config);

  // Both requests are in flight before either commits, as two dashboard tabs would be.
  const [first, second] = await Promise.all([
    putCombo(config, { id: "race", createOnly: true, combo: { strategy: "failover", targets: [{ provider: "a", model: "m1" }] } }),
    putCombo(config, {
      id: "race",
      createOnly: true,
      combo: { strategy: "round-robin", stickyLimit: 7, targets: [{ provider: "b", model: "m2" }] },
    }),
  ]);

  expect([first?.status, second?.status]).toEqual([200, 409]);
  expect(await second!.json()).toMatchObject({ code: "combo_exists", field: "id" });
  const kept = { strategy: "failover", targets: [{ provider: "a", model: "m1" }] };
  expect(config.combos?.race).toMatchObject(kept);
  expect(JSON.parse(readFileSync(getConfigPath(), "utf8")).combos.race).toMatchObject(kept);
  // Two config writes; Windows disk flushes can exceed bun's 5s default.
}, 20_000);
