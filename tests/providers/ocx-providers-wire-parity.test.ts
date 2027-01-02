import { beforeAll, describe, expect, test } from "bun:test";
import { join, resolve } from "node:path";
import { createAnthropicAdapter } from "../../src/adapters/anthropic";
import { enforceAnthropicImageLimits } from "../../src/adapters/anthropic-image-guard";
import { mergeAnthropicUsage, usageFromAnthropic } from "../../src/adapters/anthropic-wire";
import { createAzureAdapter } from "../../src/adapters/azure";
import { createOpenAIChatAdapter } from "../../src/adapters/openai-chat";
import { createResponsesPassthroughAdapter } from "../../src/adapters/openai-responses/passthrough";
import { createTranslatorBudget } from "../../src/lib/translator-budget";
import { catalog } from "../../src/providers/registry/catalog";
import {
  isNanoGptChatResponsesUrl,
  NANOGPT_AUTO_COMPRESSION_MIN_BYTES,
} from "../../src/server/responses/request-compression";
import type { OcxParsedRequest, OcxProviderConfig } from "../../src/types";
import { repoPath } from "../helpers/repo-root";
import { rustToolchainEnv } from "../helpers/rust-toolchain-env";

const cargo = rustToolchainEnv("cargo");
const skipped = !process.env.CI && cargo.bin === null;

const GROUP_A_43_ROWS = [
  "cline", "orcarouter", "packycode", "groq", "cerebras", "deepinfra", "hyperbolic",
  "atlara", "opendesign-go", "together", "fireworks", "firepass", "huggingface",
  "synthetic", "siliconflow", "qwen-cloud", "tencent-coding-plan", "qianfan", "alibaba",
  "parallel", "zenmux", "litellm", "opper", "runapi", "modelflare", "aistupidlevel",
  "abliteratedllm", "notholy", "modapi", "nodecode", "nodehelix", "openlux", "kilo",
  "mimo", "cloudflare-workers-ai", "gitlab-duo", "stepfun",
  "ollama", "vllm", "lm-studio", "rapid-mlx", "aimlapi", "vercel-ai-gateway",
] as const;

const GROUP_C1_8_ROWS = [
  "openai-apikey", "meta-model", "omlx", "zai", "zhipu-bigmodel-responses",
  "volcengine-coding-plan", "volcengine-agent-plan", "subq",
] as const;

const GROUP_F1_4_ROWS = [
  "anthropic-apikey", "umans", "xiaomi", "cloudflare-ai-gateway",
] as const;

function lowerHeaders(headers: Record<string, string>): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(headers)) out[k.toLowerCase()] = v;
  return out;
}

function makeMinimalPngBase64(width: number, height: number): string {
  const buf = new Uint8Array(29);
  buf.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a], 0);
  const view = new DataView(buf.buffer);
  view.setUint32(8, 13, false);
  buf.set([0x49, 0x48, 0x44, 0x52], 12);
  view.setUint32(16, width, false);
  view.setUint32(20, height, false);
  buf.set([8, 2, 0, 0, 0], 24);
  return Buffer.from(buf).toString("base64");
}

describe.skipIf(skipped)("ocx-providers differential wire parity against live TS adapters", () => {
  let parityBin = "";

  const runBatch = (commands: readonly string[]): string[] => {
    const result = Bun.spawnSync([parityBin], {
      stdin: Buffer.from(commands.join("\n") + "\n", "utf8"),
      stdout: "pipe",
      stderr: "pipe",
      timeout: 30_000,
    });
    expect(result.exitCode, result.stderr.toString()).toBe(0);
    const lines = result.stdout.toString().replace(/\r\n/g, "\n").split("\n");
    expect(lines.pop()).toBe("");
    return lines;
  };

  beforeAll(() => {
    expect(cargo.bin, cargo.describe()).not.toBeNull();
    const manifest = repoPath("native", "ocx-providers", "Cargo.toml");
    const build = Bun.spawnSync(
      [cargo.bin!, "build", "--locked", "--manifest-path", manifest, "--example", "wire_parity"],
      {
        env: { ...cargo.env, CARGO_INCREMENTAL: "0" },
        stdout: "pipe",
        stderr: "pipe",
        timeout: 120_000,
      },
    );
    expect(build.exitCode, `${build.stderr.toString()}\n${cargo.describe()}`).toBe(0);
    const targetDir = process.env.CARGO_TARGET_DIR?.trim();
    const root = targetDir ? resolve(targetDir) : repoPath("native", "target");
    const suffix = process.platform === "win32" ? ".exe" : "";
    parityBin = join(root, "debug", "examples", `wire_parity${suffix}`);
  }, 120_000);

  test("P15-29 OpenAI-Chat matches live TS across all 43 Group A rows, vercel routing, synthetic row, orcarouter-oauth & nanogpt", async () => {
    type ChatCase = {
      label: string;
      providerName: string;
      registryEntryId?: string;
      provider: OcxProviderConfig;
      parsed: OcxParsedRequest;
    };

    const cases: ChatCase[] = GROUP_A_43_ROWS.map(id => {
      const entry = catalog.entries.find(e => e.id === id);
      expect(entry, `missing ${id}`).toBeDefined();
      const baseUrl = entry!.baseUrl
        .replace("{account-id}", "acct123")
        .replace("{account_id}", "acct123")
        .replace("{gateway}", "gw1");
      const modelId = entry!.defaultModel ?? entry!.models?.[0] ?? "test-model";
      const provider: OcxProviderConfig = {
        adapter: "openai-chat",
        baseUrl,
        authMode: entry!.authKind,
        ...(entry!.authKind !== "local" ? { apiKey: "sk-parity-test" } : {}),
        ...(entry!.staticHeaders ? { headers: { ...entry!.staticHeaders } } : {}),
        ...(entry!.singleLeadingSystemMessage ? { singleLeadingSystemMessage: true } : {}),
        ...(id === "vercel-ai-gateway"
          ? { vercelGatewayRouting: { order: ["openai", "azure"], sort: "ttft" } }
          : {}),
      };
      const parsed: OcxParsedRequest = {
        modelId,
        stream: true,
        context: {
          systemPrompt: ["You are Codex, a coding agent based on GPT-5.\nBe concise."],
          messages: [{ role: "user", content: "Hello", timestamp: 1 }],
        },
        options: { maxOutputTokens: 512, temperature: 0.3 },
      };
      return { label: id, providerName: id, registryEntryId: id, provider, parsed };
    });

    // Synthetic brand-new row (not in registry)
    cases.push({
      label: "synthetic-plain-row",
      providerName: "synthetic-plain-row",
      provider: {
        adapter: "openai-chat",
        baseUrl: "https://api.synthetic-row.example.test/v1",
        authMode: "key",
        apiKey: "sk-synth",
      },
      parsed: {
        modelId: "synth-70b",
        stream: false,
        context: {
          systemPrompt: ["Sys"],
          messages: [{ role: "user", content: "Ping", timestamp: 1 }],
        },
        options: { maxOutputTokens: 256 },
      },
    });

    const outputs = runBatch(cases.map(c => `CHAT_BUILD\t${JSON.stringify(c)}`));
    expect(outputs).toHaveLength(cases.length);

    for (let i = 0; i < cases.length; i += 1) {
      const c = cases[i]!;
      const line = outputs[i]!;
      expect(line.startsWith("OK\t"), `${c.label}: ${line}`).toBe(true);
      const rustPlan = JSON.parse(line.slice(3)) as {
        url: string;
        headers: Record<string, string>;
        body: Record<string, unknown>;
      };

      const tsReq = await createOpenAIChatAdapter(c.provider).buildRequest(c.parsed);
      expect(rustPlan.url, c.label).toBe(tsReq.url);
      expect(lowerHeaders(rustPlan.headers), c.label).toEqual(lowerHeaders(tsReq.headers));
      expect(rustPlan.body, c.label).toEqual(JSON.parse(tsReq.body));
    }

    // NanoGPT >4 MiB gzip policy parity against live TS request-compression constants
    const largeBody = "a".repeat(4 * 1024 * 1024 + 128);
    const nanoCase = {
      providerName: "nanogpt",
      registryEntryId: "nanogpt",
      provider: {
        adapter: "openai-chat",
        baseUrl: "https://nano-gpt.com/api/v1",
        authMode: "key",
        apiKey: "nano-key",
      },
      parsed: {
        modelId: "gpt-5",
        stream: true,
        context: { messages: [{ role: "user", content: largeBody, timestamp: 1 }] },
        options: {},
      },
    };
    const [nanoOut] = runBatch([`CHAT_BUILD\t${JSON.stringify(nanoCase)}`]);
    expect(nanoOut!.startsWith("OK\t")).toBe(true);
    const nanoRust = JSON.parse(nanoOut!.slice(3)) as { url: string; compression: string; body: unknown };
    expect(isNanoGptChatResponsesUrl(nanoRust.url)).toBe(true);
    expect(Buffer.byteLength(JSON.stringify(nanoRust.body), "utf8")).toBeGreaterThanOrEqual(
      NANOGPT_AUTO_COMPRESSION_MIN_BYTES,
    );
    expect(nanoRust.compression).toBe("background:gzip");

    // orcarouter-oauth 401 single-retry policy metadata
    const [orcaOut] = runBatch([
      `CHAT_BUILD\t${JSON.stringify({
        providerName: "orcarouter-oauth",
        registryEntryId: "orcarouter-oauth",
        provider: {
          adapter: "openai-chat",
          baseUrl: "https://api.orcarouter.com/v1",
          authMode: "oauth",
          apiKey: "orca-key",
        },
        parsed: {
          modelId: "deepseek/deepseek-chat",
          stream: true,
          context: { messages: [{ role: "user", content: "hi", timestamp: 1 }] },
          options: {},
        },
      })}`,
    ]);
    expect(orcaOut!.startsWith("OK\t")).toBe(true);
    const orcaRust = JSON.parse(orcaOut!.slice(3)) as { authRetry401: Record<string, unknown> };
    expect(orcaRust.authRetry401).toEqual({
      providerId: "orcarouter-oauth",
      maxRetries: 1,
      durableKeyTerminal: true,
      reconnectCommand: "ocx login orcarouter-oauth",
    });
  });

  test("P15-33 OpenAI-Responses & Azure match live TS across all 8 Group C1 rows + azure-openai", async () => {
    type RespCase = {
      label: string;
      providerName: string;
      registryEntryId: string;
      provider: OcxProviderConfig;
      parsed: OcxParsedRequest;
    };

    const cases: RespCase[] = [...GROUP_C1_8_ROWS, "azure-openai"].map(id => {
      const entry = catalog.entries.find(e => e.id === id);
      expect(entry, `missing ${id}`).toBeDefined();
      const baseUrl = entry!.baseUrl.replace("{resource}", "parity-res");
      const modelId = entry!.defaultModel ?? entry!.models?.[0] ?? "gpt-5";
      const provider: OcxProviderConfig = {
        adapter: entry!.adapter,
        baseUrl,
        authMode: entry!.authKind,
        ...(entry!.authKind !== "local" ? { apiKey: "resp-parity-key" } : {}),
        ...(entry!.responsesPath ? { responsesPath: entry!.responsesPath } : {}),
        ...(entry!.statelessResponses ? { statelessResponses: true } : {}),
        ...(entry!.requiresAdjacentResponsesToolResults ? { requiresAdjacentResponsesToolResults: true } : {}),
        ...(entry!.requiresPairedResponsesToolResults ? { requiresPairedResponsesToolResults: true } : {}),
        ...(entry!.dropResponsesReasoningItems ? { dropResponsesReasoningItems: true } : {}),
        ...(entry!.preserveResponsesReasoningContent ? { preserveResponsesReasoningContent: true } : {}),
        ...(entry!.supportsServiceTier !== undefined ? { supportsServiceTier: entry!.supportsServiceTier } : {}),
        ...(id === "azure-openai" ? { minMaxOutputTokens: 128 } : {}),
      };
      const rawBody: Record<string, unknown> = {
        model: modelId,
        stream: true,
        store: true,
        max_output_tokens: 64,
        include: ["output.encrypted_content"],
        reasoning: { effort: "high", summary: "none", enabled: true },
        input: [
          {
            type: "reasoning",
            status: "completed",
            summary: [],
            content: [{ type: "reasoning_text", text: "step" }],
            encrypted_content: "ocxr1:fake",
          },
          { type: "function_call", call_id: "c1", name: "read", arguments: "{}" },
          { type: "function_call", call_id: "c2", name: "write", arguments: "{}" },
          { type: "message", role: "user", content: [{ type: "input_text", text: "hi" }] },
          { type: "function_call_output", call_id: "c1", output: "ok" },
        ],
      };
      const parsed: OcxParsedRequest = {
        modelId,
        stream: true,
        context: { messages: [{ role: "user", content: "hi", timestamp: 1 }] },
        options: {},
        _rawBody: rawBody,
      };
      return { label: id, providerName: id, registryEntryId: id, provider, parsed };
    });

    const outputs = runBatch(cases.map(c => `RESPONSES_BUILD\t${JSON.stringify(c)}`));
    expect(outputs).toHaveLength(cases.length);

    for (let i = 0; i < cases.length; i += 1) {
      const c = cases[i]!;
      const line = outputs[i]!;
      expect(line.startsWith("OK\t"), `${c.label}: ${line}`).toBe(true);
      const rustPlan = JSON.parse(line.slice(3)) as {
        url: string;
        headers: Record<string, string>;
        body: Record<string, unknown>;
      };

      const adapter = c.label === "azure-openai"
        ? createAzureAdapter(c.provider)
        : createResponsesPassthroughAdapter(c.provider);
      const tsReq = await adapter.buildRequest(c.parsed, {
        headers: new Headers(),
        translatorBudget: createTranslatorBudget(),
      });
      const tsBody = JSON.parse(tsReq.body) as Record<string, unknown>;

      expect(rustPlan.url, c.label).toBe(tsReq.url);
      expect(lowerHeaders(rustPlan.headers), c.label).toEqual(lowerHeaders(tsReq.headers));
      expect(rustPlan.body.model, c.label).toBe(tsBody.model);
      expect(rustPlan.body.store, c.label).toBe(tsBody.store);
      expect(rustPlan.body.max_output_tokens, c.label).toBe(tsBody.max_output_tokens);
      expect(rustPlan.body.include, c.label).toEqual(tsBody.include);
      expect(rustPlan.body.reasoning, c.label).toEqual(tsBody.reasoning);
      expect(rustPlan.body.input, c.label).toEqual(tsBody.input);
    }
  });

  test("P15-34 Anthropic Messages matches live TS across all 4 Group F1 rows, usage & image guard", async () => {
    type AnthCase = {
      label: string;
      providerName: string;
      registryEntryId: string;
      provider: OcxProviderConfig;
      parsed: OcxParsedRequest;
    };

    const cases: AnthCase[] = GROUP_F1_4_ROWS.map(id => {
      const entry = catalog.entries.find(e => e.id === id);
      expect(entry, `missing ${id}`).toBeDefined();
      const baseUrl = entry!.baseUrl
        .replace("{account-id}", "acct-9")
        .replace("{gateway}", "gw-9");
      const modelId = entry!.defaultModel ?? "claude-sonnet-4-5";
      const provider: OcxProviderConfig = {
        adapter: "anthropic",
        baseUrl,
        authMode: "key",
        apiKey: "ant-parity-key",
        ...(entry!.escapeBuiltinToolNames ? { escapeBuiltinToolNames: true } : {}),
        ...(entry!.thinkingToggleModels ? { thinkingToggleModels: [...entry!.thinkingToggleModels] } : {}),
        ...(entry!.defaultMaxOutputTokens ? { defaultMaxOutputTokens: entry!.defaultMaxOutputTokens } : {}),
        ...(entry!.modelMaxOutputTokens ? { modelMaxOutputTokens: { ...entry!.modelMaxOutputTokens } } : {}),
        ...(entry!.modelCapabilities ? { modelCapabilities: entry!.modelCapabilities } : {}),
        ...(entry!.fastWire ? { fastWire: entry!.fastWire } : {}),
      };
      const parsed: OcxParsedRequest = {
        modelId,
        stream: true,
        context: {
          systemPrompt: ["You are Codex, a coding agent based on GPT-5.\nFollow instructions."],
          messages: [
            { role: "user", content: "Inspect workspace.", timestamp: 1 },
            {
              role: "assistant",
              content: [
                {
                  type: "thinking",
                  thinking: "Checking files.",
                  signature: "EqQBCgIYAhIM1234567890abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
                },
                { type: "toolCall", id: "toolu_1", name: "Bash", arguments: { cmd: "ls" } },
              ],
              timestamp: 2,
            },
            { role: "toolResult", toolCallId: "toolu_1", toolName: "Bash", content: "ok", isError: false, timestamp: 3 },
          ],
          tools: [
            {
              name: "Bash",
              description: "Run shell command",
              parameters: { type: "object", properties: { cmd: { type: "string" } } },
            },
          ],
        },
        options: { reasoning: "high", toolChoice: "auto" },
      };
      return { label: id, providerName: id, registryEntryId: id, provider, parsed };
    });

    const outputs = runBatch(cases.map(c => `ANTHROPIC_BUILD\t${JSON.stringify(c)}`));
    expect(outputs).toHaveLength(cases.length);

    for (let i = 0; i < cases.length; i += 1) {
      const c = cases[i]!;
      const line = outputs[i]!;
      expect(line.startsWith("OK\t"), `${c.label}: ${line}`).toBe(true);
      const rustPlan = JSON.parse(line.slice(3)) as {
        url: string;
        headers: Record<string, string>;
        body: Record<string, unknown>;
      };

      const tsReq = await createAnthropicAdapter(c.provider).buildRequest(c.parsed);
      expect(rustPlan.url, c.label).toBe(tsReq.url);
      expect(lowerHeaders(rustPlan.headers), c.label).toEqual(lowerHeaders(tsReq.headers));
      expect(rustPlan.body, c.label).toEqual(JSON.parse(tsReq.body));
    }

    // Cumulative usage normalization parity
    const startUsage = {
      input_tokens: 120,
      cache_read_input_tokens: 30,
      cache_creation_input_tokens: 10,
      cache_creation: { ephemeral_1h_input_tokens: 8 },
      output_tokens: 1,
    };
    const deltaUsage = {
      output_tokens: 44,
      output_tokens_details: { thinking_tokens: 11 },
    };
    const [usageOut] = runBatch([
      `ANTHROPIC_USAGE\t${JSON.stringify(startUsage)}\t${JSON.stringify(deltaUsage)}`,
    ]);
    expect(usageOut!.startsWith("OK\t")).toBe(true);
    const tsMerged = mergeAnthropicUsage(startUsage, deltaUsage);
    const tsUsage = usageFromAnthropic(tsMerged);
    expect(JSON.parse(usageOut!.slice(3))).toEqual({
      inputTokens: tsUsage!.inputTokens,
      outputTokens: tsUsage!.outputTokens,
      cachedInputTokens: tsUsage!.cachedInputTokens,
      cacheReadInputTokens: tsUsage!.cacheReadInputTokens,
      cacheCreationInputTokens: tsUsage!.cacheCreationInputTokens,
      cacheCreation1hInputTokens: tsUsage!.cacheCreation1hInputTokens,
      reasoningOutputTokens: tsUsage!.reasoningOutputTokens,
    });

    // Image constraint guard parity (>8000px replacement)
    const oversizedPng = makeMinimalPngBase64(8001, 200);
    const validPng = makeMinimalPngBase64(640, 480);
    const rawMsgs = [
      {
        role: "user",
        content: [
          { type: "image", source: { type: "base64", media_type: "image/png", data: oversizedPng } },
          { type: "image", source: { type: "base64", media_type: "image/png", data: validPng } },
        ],
      },
    ];
    const tsMsgs = structuredClone(rawMsgs);
    enforceAnthropicImageLimits(tsMsgs, { stableHistory: false });
    const [imgOut] = runBatch([`ANTHROPIC_IMAGE_GUARD\t${JSON.stringify(rawMsgs)}\tfalse`]);
    expect(imgOut!.startsWith("OK\t")).toBe(true);
    expect(JSON.parse(imgOut!.slice(3))).toEqual(tsMsgs);
  });
});
