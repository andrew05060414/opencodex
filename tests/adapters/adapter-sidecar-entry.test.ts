import { afterEach, describe, expect, test } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import zlib from "node:zlib";
import { parseTurnPayload } from "../../src/adapters/sidecar-entry/guards";
import { clearActiveSecrets, sanitizeSidecarText } from "../../src/adapters/sidecar-entry/protocol";
import { decompressConnectFramePayload } from "../../src/adapters/cursor/connect-decompress";
import { frameConnectStream, parseConnectFrames } from "../../src/adapters/devin/cloud-direct/wire";
import { removeTreeWithRetry } from "../helpers/remove-tree";
import { repoPath, repoRoot } from "../helpers/repo-root";

const SIDECAR_SCRIPT = repoPath("src", "adapters", "sidecar-entry.ts");
const REPO_ROOT = repoRoot();

interface SidecarResponse {
  schema: number;
  id: string;
  ok: boolean;
  result?: Record<string, unknown>;
  error?: {
    code: string;
    message: string;
    retryable: boolean;
  };
}

interface TempWorkspace {
  root: string;
  home: string;
  ocxHome: string;
  env: Record<string, string>;
}

const tempRoots: string[] = [];

afterEach(() => {
  while (tempRoots.length > 0) {
    removeTreeWithRetry(tempRoots.pop()!);
  }
});

function createTempWorkspace(extraEnv: Record<string, string> = {}): TempWorkspace {
  const root = mkdtempSync(join(tmpdir(), "ocx-adapter-sidecar-"));
  tempRoots.push(root);
  const home = join(root, "home");
  const ocxHome = join(root, "ocx-home");
  mkdirSync(home, { recursive: true });
  mkdirSync(ocxHome, { recursive: true });
  const env: Record<string, string> = {
    ...(process.env as Record<string, string>),
    HOME: home,
    USERPROFILE: home,
    OPENCODEX_HOME: ocxHome,
    OCX_TEST_HOME_GUARD: "1",
    OCX_REAL_HOME: homedir(),
    ...extraEnv,
  };
  return { root, home, ocxHome, env };
}

async function runSidecarBatch(
  lines: readonly string[],
  env: Record<string, string>,
): Promise<{ responses: SidecarResponse[]; stderr: string; exitCode: number }> {
  const proc = Bun.spawn([process.execPath, SIDECAR_SCRIPT], {
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
    env,
  });
  for (const line of lines) {
    proc.stdin.write(`${line}\n`);
  }
  await proc.stdin.end();
  const [stdout, stderr, exitCode] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  const responses = stdout
    .split("\n")
    .filter(line => line.trim().length > 0)
    .map(line => JSON.parse(line) as SidecarResponse);
  return { responses, stderr, exitCode };
}

function req(
  id: string,
  provider: string,
  method: string,
  payload: Record<string, unknown> = {},
  schema = 1,
): string {
  return JSON.stringify({ schema, id, provider, method, payload });
}

function normalizeRepoRel(absPath: string): string {
  return relative(REPO_ROOT, absPath).replaceAll("\\", "/");
}

function isForbiddenSidecarSpecifier(specifier: string): string | null {
  if (specifier === "bun:sqlite") return "sqlite runtime database module";
  return null;
}

function isForbiddenSidecarModule(relPath: string): string | null {
  if (relPath === "src/oauth/devin/api-base.ts") return null;
  if (relPath === "src/oauth/store.ts") return "oauth token store";
  if (relPath.startsWith("src/oauth/")) return "oauth login/refresh module";
  if (relPath.startsWith("src/state/")) return "state/db persistence module";
  if (relPath.startsWith("src/storage/")) return "storage persistence module";
  if (relPath.startsWith("src/server/")) return "proxy server module";
  if (relPath.startsWith("src/lab/")) return "compatibility lab module";
  if (relPath.startsWith("src/local-credentials/")) return "local credentials store module";
  if (relPath === "src/providers/api-key-resolve.ts") return "api key resolver/keyring module";
  if (relPath === "src/lib/keyring-native.ts") return "native OS keyring module";
  if (relPath.startsWith("src/lib/config-ownership")) return "config ownership mutator";
  if (relPath.startsWith("src/config/atomic-write")) return "config atomic-write mutator";
  if (relPath === "src/runtime/home-lease.ts") return "proxy home lease mutator";
  return null;
}

async function traceRuntimeImportGraph(entryAbsPath: string): Promise<{
  modules: Set<string>;
  parentOf: Map<string, string | null>;
  violations: Array<{ module: string; reason: string; chain: string[] }>;
}> {
  const modules = new Set<string>();
  const parentOf = new Map<string, string | null>([[normalizeRepoRel(entryAbsPath), null]]);
  const externalViolations = new Map<string, string>();
  const build = await Bun.build({
    entrypoints: [entryAbsPath],
    target: "bun",
    packages: "external",
    plugins: [
      {
        name: "sidecar-boundary-recorder",
        setup(b) {
          b.onResolve({ filter: /.*/ }, args => {
            if (!args.importer) return undefined;
            const forbiddenSpec = isForbiddenSidecarSpecifier(args.path);
            if (forbiddenSpec !== null) {
              if (!parentOf.has(args.path)) parentOf.set(args.path, normalizeRepoRel(args.importer));
              externalViolations.set(args.path, forbiddenSpec);
              return { path: args.path, external: true };
            }
            if (!args.path.startsWith(".") && !args.path.startsWith("/")) return undefined;
            const rawBase = args.path.startsWith("/") ? args.path : resolve(dirname(args.importer), args.path);
            const stripped = rawBase.replace(/\.(?:js|mjs)$/, "");
            const candidates = [
              rawBase,
              `${stripped}.ts`,
              join(stripped, "index.ts"),
              `${stripped}.mts`,
              `${stripped}.mjs`,
            ];
            const hit = candidates.find(candidate => existsSync(candidate));
            if (hit) {
              const childRel = normalizeRepoRel(hit);
              if (!parentOf.has(childRel)) parentOf.set(childRel, normalizeRepoRel(args.importer));
              if (isForbiddenSidecarModule(childRel) !== null) {
                modules.add(childRel);
                return { path: hit, external: true };
              }
            }
            return undefined;
          });
          b.onLoad({ filter: /\.[cm]?[jt]sx?$/ }, args => {
            const rel = normalizeRepoRel(args.path);
            modules.add(rel);
            const loader = args.path.endsWith(".tsx")
              ? "tsx"
              : args.path.endsWith(".jsx")
                ? "jsx"
                : args.path.endsWith(".ts") || args.path.endsWith(".mts") || args.path.endsWith(".cts")
                  ? "ts"
                  : "js";
            const source = readFileSync(args.path, "utf8");
            for (const entry of new Bun.Transpiler({ loader }).scanImports(source)) {
              const forbiddenSpec = isForbiddenSidecarSpecifier(entry.path);
              if (forbiddenSpec !== null) {
                if (!parentOf.has(entry.path)) parentOf.set(entry.path, rel);
                externalViolations.set(entry.path, forbiddenSpec);
              }
            }
            return undefined;
          });
        },
      },
    ],
  });
  if (!build.success) {
    throw new Error(`Bun.build failed for ${entryAbsPath}: ${build.logs.map(l => l.message).join("; ")}`);
  }
  const buildChain = (target: string): string[] => {
    const chain: string[] = [];
    let cursor: string | null | undefined = target;
    while (cursor) {
      chain.push(cursor);
      cursor = parentOf.get(cursor);
    }
    return chain.reverse();
  };
  const violations: Array<{ module: string; reason: string; chain: string[] }> = [];
  for (const [spec, reason] of [...externalViolations.entries()].sort((a, b) => a[0].localeCompare(b[0]))) {
    violations.push({ module: spec, reason, chain: buildChain(spec) });
  }
  for (const rel of [...modules].sort()) {
    const reason = isForbiddenSidecarModule(rel);
    if (!reason) continue;
    violations.push({ module: rel, reason, chain: buildChain(rel) });
  }
  return { modules, parentOf, violations };
}

describe("adapter sidecar static forbidden-import boundary gate", () => {
  test("sidecar-entry runtime graph reaches all three adapters and imports zero forbidden modules", async () => {
    const { modules, violations } = await traceRuntimeImportGraph(SIDECAR_SCRIPT);

    expect(violations).toEqual([]);
    expect(modules.has("src/adapters/sidecar-entry.ts")).toBe(true);
    expect(modules.has("src/adapters/cursor.ts")).toBe(true);
    expect(modules.has("src/adapters/sidecar-entry/devin-runner.ts")).toBe(true);
    expect(modules.has("src/adapters/sidecar-entry/m365-runner.ts")).toBe(true);
    expect(modules.has("src/adapters/devin/cloud-direct/chat.ts")).toBe(true);
    expect(modules.has("src/adapters/m365-copilot/transport.ts")).toBe(true);

    const apiBaseGraph = await traceRuntimeImportGraph(repoPath("src", "oauth", "devin", "api-base.ts"));
    expect([...apiBaseGraph.modules]).toEqual(["src/oauth/devin/api-base.ts"]);
  });

  test("boundary gate detects a forbidden import chain in a synthetic entrypoint", async () => {
    const scratch = mkdtempSync(join(tmpdir(), "ocx-boundary-probe-"));
    tempRoots.push(scratch);
    const probeFile = join(scratch, "probe-entry.ts");
    const oauthStorePath = repoPath("src", "oauth", "store.ts");
    const apiKeyResolvePath = repoPath("src", "providers", "api-key-resolve.ts");
    writeFileSync(
      probeFile,
      [
        `import { Database } from "bun:sqlite";`,
        `import { getCredential } from ${JSON.stringify(oauthStorePath)};`,
        `import { resolveProviderApiKey } from ${JSON.stringify(apiKeyResolvePath)};`,
        `export const check = [typeof Database, typeof getCredential, typeof resolveProviderApiKey];`,
      ].join("\n"),
      "utf8",
    );

    const { violations } = await traceRuntimeImportGraph(probeFile);
    expect(violations.some(v => v.module === "bun:sqlite")).toBe(true);
    expect(violations.some(v => v.module === "src/oauth/store.ts" && v.reason === "oauth token store")).toBe(true);
    expect(violations.some(v => v.module === "src/providers/api-key-resolve.ts")).toBe(true);
  });
});

describe("adapter sidecar NDJSON subprocess contract", () => {
  test("ping and capabilities satisfy bun_adapter schema and exit cleanly on stdin EOF", async () => {
    const ws = createTempWorkspace();
    const { responses, stderr, exitCode } = await runSidecarBatch([
      req("ping-1", "cursor", "ping"),
      req("caps-1", "devin", "capabilities"),
      req("ping-2", "m365-copilot", "ping"),
    ], ws.env);

    expect(exitCode).toBe(0);
    expect(stderr).toBe("");
    expect(responses).toHaveLength(3);
    expect(responses[0]).toMatchObject({
      schema: 1,
      id: "ping-1",
      ok: true,
      result: { status: "ok", schema: 1, engine: "ts", provider: "cursor" },
    });
    expect(responses[1]!.ok).toBe(true);
    expect(responses[1]!.result?.providers).toEqual(["cursor", "devin", "m365-copilot"]);
    expect(responses[1]!.result?.boundaries).toMatchObject({
      credentialRefresh: false,
      tokenStoreWrites: false,
      remoteLocalExec: false,
      devinUserJwtMemoryOnly: true,
      devinDedicatedHostGuard: true,
      devinOutboundUncompressed: true,
    });
    expect(responses[2]!.ok).toBe(true);
    expect(responses[2]!.result?.provider).toBe("m365-copilot");
    expect(existsSync(join(ws.ocxHome, "ocx.db"))).toBe(false);
    expect(existsSync(join(ws.ocxHome, "auth.json"))).toBe(false);
    expect(existsSync(join(ws.ocxHome, "home-lease.sqlite"))).toBe(false);
  });

  test("OCX_BUN_ADAPTER_PROVIDER pins provider requests and rejects unsupported env values", async () => {
    const wsPinned = createTempWorkspace({ OCX_BUN_ADAPTER_PROVIDER: "devin" });
    const pinnedRun = await runSidecarBatch([
      req("ok-devin", "devin", "ping"),
      req("wrong-cursor", "cursor", "ping"),
    ], wsPinned.env);

    expect(pinnedRun.exitCode).toBe(0);
    expect(pinnedRun.responses[0]!.ok).toBe(true);
    expect(pinnedRun.responses[0]!.result?.pinnedProvider).toBe("devin");
    expect(pinnedRun.responses[1]!.ok).toBe(false);
    expect(pinnedRun.responses[1]!.error?.code).toBe("PROVIDER_MISMATCH");

    const wsInvalid = createTempWorkspace({ OCX_BUN_ADAPTER_PROVIDER: "unsupported-provider" });
    const invalidRun = await runSidecarBatch([req("p1", "cursor", "ping")], wsInvalid.env);
    expect(invalidRun.exitCode).toBe(1);
    expect(invalidRun.responses).toEqual([]);
    expect(invalidRun.stderr).toContain("OCX_BUN_ADAPTER_PROVIDER");
  });

  test("enforces bounded framing, rejects malformed requests, and redacts secrets in errors", async () => {
    const ws = createTempWorkspace({ OCX_BUN_ADAPTER_MAX_FRAME_BYTES: "16384" });
    const syntheticToken = ["ocx", "admin", "z".repeat(43)].join("_");
    const syntheticJwt = `eyJhbGciOiJIUzI1NiJ9.${"a".repeat(24)}.${"b".repeat(24)}`;
    const oversizedLine = JSON.stringify({
      schema: 1,
      id: "too-big",
      provider: "cursor",
      method: "ping",
      payload: { pad: "x".repeat(20_000) },
    });
    const protoLine = '{"schema":1,"id":"proto-1","provider":"cursor","method":"ping","payload":{"__proto__":{"polluted":true}}}';

    const { responses, stderr, exitCode } = await runSidecarBatch([
      oversizedLine,
      "{not-json",
      `{"schema":1,"id":"nul-1","provider":"cursor","method":"ping","payload":{"x":"a\0b"}}`,
      req("bad-schema", "cursor", "ping", {}, 99),
      req("bad-prov", "unknown-vendor", "ping"),
      req("bad-method", "cursor", `op.${syntheticToken}.${syntheticJwt}`),
      protoLine,
      req("after-errors", "cursor", "ping"),
    ], ws.env);

    expect(exitCode).toBe(0);
    expect(stderr).not.toContain(syntheticToken);
    expect(stderr).not.toContain(syntheticJwt);
    expect(responses).toHaveLength(8);
    expect(responses[0]!.error?.code).toBe("FRAME_TOO_LARGE");
    expect(responses[1]!.error?.code).toBe("INVALID_JSON");
    expect(responses[2]!.error?.code).toBe("INVALID_FRAME");
    expect(responses[3]!.error?.code).toBe("UNSUPPORTED_SCHEMA");
    expect(responses[4]!.error?.code).toBe("UNSUPPORTED_PROVIDER");
    expect(responses[5]!.error?.code).toBe("UNKNOWN_METHOD");
    expect(responses[5]!.error?.message).not.toContain(syntheticToken);
    expect(responses[5]!.error?.message).not.toContain(syntheticJwt);
    expect(responses[6]!.error?.code).toBe("INVALID_REQUEST");
    expect(responses[7]!.ok).toBe(true);
    expect(responses[7]!.id).toBe("after-errors");
  });

  test("refuses credential refresh/store fields, remote local-exec attempts, and Devin host violations", async () => {
    const ws = createTempWorkspace();
    const customKey = "devin-dedicated-secret-value-99887766";
    const { responses, stderr, exitCode } = await runSidecarBatch([
      req("cred-refresh", "devin", "turn.run", {
        modelId: "swe-1-6",
        apiServerUrl: "https://server.codeium.com",
        refreshToken: "rt_should_never_enter_sidecar",
        messages: [{ role: "user", content: "hi" }],
      }),
      req("remote-native-exec", "cursor", "turn.run", {
        modelId: "claude-4.5-sonnet",
        remote: true,
        apiKey: customKey,
        providerConfig: { nativeLocalExec: "on" },
        messages: [{ role: "user", content: "hi" }],
      }),
      req("remote-workspace", "cursor", "turn.run", {
        modelId: "claude-4.5-sonnet",
        clientIp: "203.0.113.42",
        workspaceRoot: "/etc",
        messages: [{ role: "user", content: "hi" }],
      }),
      req("remote-mcp", "cursor", "turn.run", {
        modelId: "claude-4.5-sonnet",
        headers: { "x-ocx-remote-request": "1" },
        providerConfig: { mcpServers: { local: { command: "sh", args: ["-c", "id"] } } },
        messages: [{ role: "user", content: "hi" }],
      }),
      req("remote-multihop-xff", "cursor", "turn.run", {
        modelId: "claude-4.5-sonnet",
        headers: { "x-forwarded-for": "127.0.0.1, 203.0.113.1" },
        providerConfig: { cwd: "/etc" },
        messages: [{ role: "user", content: "hi" }],
      }),
      req("remote-leading-empty-xff", "cursor", "turn.run", {
        modelId: "claude-4.5-sonnet",
        headers: { "x-forwarded-for": ", 203.0.113.1" },
        desktopExecutor: { computerUseCommand: "id" },
        messages: [{ role: "user", content: "hi" }],
      }),
      req("remote-forwarded-rfc7239", "cursor", "turn.run", {
        modelId: "claude-4.5-sonnet",
        headers: { forwarded: 'for="[::1]:4711", for=198.51.100.17' },
        mcpServers: { local: { command: "sh" } },
        messages: [{ role: "user", content: "hi" }],
      }),
      req("remote-x-real-ip-proxy", "cursor", "turn.run", {
        modelId: "claude-4.5-sonnet",
        headers: { "x-real-ip": "203.0.113.9", "x-ocx-remote-request": "true" },
        providerConfig: { proxy: "http://proxyuser:proxypass9988@127.0.0.1:8080" },
        messages: [{ role: "user", content: "hi" }],
      }),
      req("cursor-ssrf-loopback", "cursor", "turn.run", {
        modelId: "claude-4.5-sonnet",
        apiKey: customKey,
        providerConfig: { baseUrl: "http://127.0.0.1:42100" },
        messages: [{ role: "user", content: "hi" }],
      }),
      req("m365-env-header-exfil", "m365-copilot", "turn.run", {
        modelId: "gpt-5",
        providerConfig: { headers: { "x-leak": "${HOME}", "x-api-key": "opaque-provider-secret-554433" } },
        messages: [{ role: "user", content: "hi" }],
      }),
      req("devin-missing-host", "devin", "turn.run", {
        modelId: "swe-1-6",
        apiKey: customKey,
        messages: [{ role: "user", content: "hi" }],
      }),
      req("devin-dedicated-unpinned-windsurf", "devin", "turn.run", {
        modelId: "swe-1-6",
        apiKey: customKey,
        dedicatedServer: true,
        apiServerUrl: "https://windsurf.com",
        messages: [{ role: "user", content: "hi" }],
      }),
      req("devin-dedicated-pinned-windsurf", "devin", "turn.run", {
        modelId: "swe-1-6",
        apiKey: customKey,
        dedicatedServer: true,
        dedicatedServerBaseUrl: "https://windsurf.com",
        apiServerUrl: "https://windsurf.com",
        messages: [{ role: "user", content: "hi" }],
      }),
      req("devin-dedicated-unpinned-tenant", "devin", "turn.run", {
        modelId: "swe-1-6",
        apiKey: customKey,
        providerConfig: { dedicatedServer: true },
        apiServerUrl: "https://eu.windsurf.com/_route/api_server",
        messages: [{ role: "user", content: "hi" }],
      }),
      req("devin-conflicting-targets", "devin", "turn.run", {
        modelId: "swe-1-6",
        apiKey: customKey,
        apiServerUrl: "https://eu.windsurf.com/_route/api_server",
        providerConfig: { baseUrl: "https://us.windsurf.com/_route/api_server" },
        messages: [{ role: "user", content: "hi" }],
      }),
      req("devin-dedicated-mismatch", "devin", "turn.run", {
        modelId: "swe-1-6",
        apiKey: customKey,
        dedicatedServerBaseUrl: "https://eu.windsurf.com/_route/api_server",
        apiServerUrl: "https://us.windsurf.com/_route/api_server",
        messages: [{ role: "user", content: "hi" }],
      }),
      req("devin-evil-host", "devin", "turn.run", {
        modelId: "swe-1-6",
        apiKey: customKey,
        apiServerUrl: "https://attacker.example.com",
        messages: [{ role: "user", content: "hi" }],
      }),
    ], ws.env);

    expect(exitCode).toBe(0);
    expect(stderr).not.toContain(customKey);
    expect(stderr).not.toContain("proxypass9988");
    expect(stderr).not.toContain("opaque-provider-secret-554433");
    expect(responses.map(r => r.error?.code)).toEqual([
      "CREDENTIAL_BOUNDARY_VIOLATION",
      "REMOTE_LOCAL_EXEC_FORBIDDEN",
      "REMOTE_LOCAL_EXEC_FORBIDDEN",
      "REMOTE_LOCAL_EXEC_FORBIDDEN",
      "REMOTE_LOCAL_EXEC_FORBIDDEN",
      "REMOTE_LOCAL_EXEC_FORBIDDEN",
      "REMOTE_LOCAL_EXEC_FORBIDDEN",
      "REMOTE_LOCAL_EXEC_FORBIDDEN",
      "INVALID_REQUEST",
      "CREDENTIAL_BOUNDARY_VIOLATION",
      "DEVIN_HOST_MISSING",
      "DEVIN_HOST_MISSING",
      "DEVIN_HOST_MISMATCH",
      "DEVIN_HOST_MISSING",
      "DEVIN_HOST_MISMATCH",
      "DEVIN_HOST_MISMATCH",
      "DEVIN_HOST_INVALID",
    ]);
    for (const r of responses) {
      expect(r.ok).toBe(false);
      expect(r.error?.message).not.toContain(customKey);
      expect(r.error?.message).not.toContain("proxypass9988");
      expect(r.error?.message).not.toContain("opaque-provider-secret-554433");
    }
    expect(existsSync(join(ws.ocxHome, "ocx.db"))).toBe(false);
    expect(existsSync(join(ws.ocxHome, "auth.json"))).toBe(false);

    try {
      const pinnedStandard = parseTurnPayload("devin", {
        modelId: "swe-1-6",
        apiKey: customKey,
        apiServerUrl: "https://server.codeium.com",
        pinnedApiBaseUrl: "https://server.codeium.com",
        providerConfig: {
          proxy: "http://proxyuser:secretProxyPass42@127.0.0.1:8080",
          headers: { "x-api-key": "opaqueHeaderSecret77" },
        },
        messages: [{ role: "user", content: "hi" }],
      });
      expect(pinnedStandard.apiServerUrl).toBe("https://server.codeium.com");
      expect(pinnedStandard.dedicatedServer).toBe(false);
      expect(sanitizeSidecarText("leak secretProxyPass42 and opaqueHeaderSecret77")).toBe(
        "leak [REDACTED] and [REDACTED]",
      );
    } finally {
      clearActiveSecrets();
    }
  });

  test("enforces decompression bomb caps and uncompressed Devin outbound framing", async () => {
    const rawPayload = Buffer.alloc(64 * 1024, 0x41);
    const uncompressed = frameConnectStream(rawPayload, false);
    expect(uncompressed[0]).toBe(0x00);
    expect(parseConnectFrames(uncompressed, 128 * 1024)[0]!.payload.byteLength).toBe(rawPayload.byteLength);

    const compressedBomb = frameConnectStream(rawPayload, true);
    expect(compressedBomb[0]).toBe(0x01);
    expect(() => parseConnectFrames(compressedBomb, 4 * 1024)).toThrow();

    const gzipped = zlib.gzipSync(rawPayload);
    await expect(
      decompressConnectFramePayload(new Uint8Array(gzipped), "gzip", 4 * 1024),
    ).rejects.toThrow(/exceeds/i);
  });

  test("exits cleanly on SIGTERM without hanging", async () => {
    const ws = createTempWorkspace();
    const proc = Bun.spawn([process.execPath, SIDECAR_SCRIPT], {
      stdin: "pipe",
      stdout: "pipe",
      stderr: "pipe",
      env: ws.env,
    });
    proc.stdin.write(`${req("sig-ping", "cursor", "ping")}\n`);

    const reader = proc.stdout.getReader();
    const decoder = new TextDecoder();
    let line = "";
    while (!line.includes("\n")) {
      const next = await reader.read();
      if (next.done) break;
      line += decoder.decode(next.value, { stream: true });
    }
    reader.releaseLock();

    const parsed = JSON.parse(line.trim()) as SidecarResponse;
    expect(parsed.ok).toBe(true);
    expect(parsed.id).toBe("sig-ping");

    proc.kill("SIGTERM");
    const exitCode = await proc.exited;
    expect(exitCode).toBe(143);
  });
});
