import { isIP } from "node:net";
import { SENSITIVE_KEY_PATTERN } from "../../lib/redact";
import { validateDevinApiBaseUrl } from "../../oauth/devin/api-base";
import { M365_COPILOT_BASE_URL } from "../../providers/m365-copilot-models";
import { isProviderHeaderReference } from "../../providers/provider-header-resolve";
import type { OcxMessage, OcxParsedRequest, OcxProviderConfig, OcxTool } from "../../types";
import {
  findForbiddenCredentialKey,
  isPlainRecord,
  registerActiveSecret,
  type SidecarErrorCode,
  type SidecarProvider,
} from "./protocol";

const CURSOR_FIXED_BASE_URL = "https://api2.cursor.sh";

const DEVIN_PUBLIC_MULTI_TENANT_HOSTS = new Set([
  "server.codeium.com",
  "server-staging.codeium.com",
  "server-beta.codeium.com",
  "windsurf.com",
]);

const REMOTE_WORKSPACE_KEYS = [
  "localWorkspacePath",
  "workspaceRoot",
  "workspaceDir",
  "cwd",
  "gitDir",
  "gitRoot",
  "repoPath",
  "allowLocalExec",
] as const;

export class SidecarGuardError extends Error {
  constructor(
    readonly code: SidecarErrorCode,
    message: string,
    readonly retryable = false,
  ) {
    super(message);
    this.name = "SidecarGuardError";
  }
}

export interface SidecarTurnInput {
  readonly providerName: SidecarProvider;
  readonly provider: OcxProviderConfig;
  readonly parsed: OcxParsedRequest;
  readonly headers: Headers;
  readonly remote: boolean;
  readonly apiServerUrl?: string;
  readonly dedicatedServer: boolean;
  readonly dedicatedServerBaseUrl?: string;
}

function isSingleLoopbackHost(rawHop: string): boolean {
  let candidate = rawHop.trim().toLowerCase();
  if (!candidate) return false;
  if (candidate.startsWith('"') && candidate.endsWith('"') && candidate.length >= 2) {
    candidate = candidate.slice(1, -1).trim();
    if (!candidate) return false;
  }
  if (candidate.startsWith("[")) {
    const close = candidate.indexOf("]");
    if (close <= 1) return false;
    const after = candidate.slice(close + 1);
    if (after.length > 0 && !/^:\d{1,5}$/.test(after)) return false;
    candidate = candidate.slice(1, close);
  } else {
    const colonCount = candidate.split(":").length - 1;
    if (colonCount === 1) {
      const idx = candidate.lastIndexOf(":");
      if (!/^\d{1,5}$/.test(candidate.slice(idx + 1))) return false;
      candidate = candidate.slice(0, idx);
    }
  }
  if (candidate === "localhost" || candidate === "::1" || candidate === "0:0:0:0:0:0:0:1") {
    return true;
  }
  if (candidate.startsWith("::ffff:")) {
    const mapped = candidate.slice("::ffff:".length);
    return isIP(mapped) === 4 && mapped.startsWith("127.");
  }
  return isIP(candidate) === 4 && candidate.startsWith("127.");
}

function isLoopbackAddressList(raw: string): boolean {
  if (!raw.trim()) return false;
  const hops = raw.split(",");
  return hops.length > 0 && hops.every(hop => isSingleLoopbackHost(hop));
}

function isLoopbackForwardedHeader(raw: string): boolean {
  if (!raw.trim()) return false;
  let seenFor = false;
  for (const element of raw.split(",")) {
    for (const param of element.split(";")) {
      const eq = param.indexOf("=");
      if (eq === -1) continue;
      if (param.slice(0, eq).trim().toLowerCase() !== "for") continue;
      seenFor = true;
      if (!isSingleLoopbackHost(param.slice(eq + 1).trim())) return false;
    }
  }
  return seenFor;
}

function isRemoteSidecarRequest(payload: Record<string, unknown>, headers: Headers): boolean {
  if (payload.remote === true || payload.isRemote === true) return true;
  if (payload.requestScope === "remote" || payload.origin === "remote") return true;
  const remoteFlag = headers.get("x-ocx-remote-request")?.trim().toLowerCase();
  if (remoteFlag === "1" || remoteFlag === "true" || remoteFlag === "yes") return true;
  for (const field of ["clientIp", "remoteAddress", "forwardedFor", "realIp"] as const) {
    const val = payload[field];
    if (typeof val === "string" && val.length > 0 && !isLoopbackAddressList(val)) return true;
  }
  if (headers.has("x-forwarded-for") && !isLoopbackAddressList(headers.get("x-forwarded-for") ?? "")) {
    return true;
  }
  if (headers.has("x-real-ip") && !isLoopbackAddressList(headers.get("x-real-ip") ?? "")) {
    return true;
  }
  if (headers.has("forwarded") && !isLoopbackForwardedHeader(headers.get("forwarded") ?? "")) {
    return true;
  }
  return false;
}

function hasEnabledDesktopExecutor(container: Record<string, unknown>): boolean {
  const exec = container.desktopExecutor;
  if (!isPlainRecord(exec)) return false;
  return Boolean(
    (typeof exec.computerUseCommand === "string" && exec.computerUseCommand.trim().length > 0)
    || (typeof exec.recordScreenCommand === "string" && exec.recordScreenCommand.trim().length > 0),
  );
}

function hasLocalOrEnabledMcpServers(container: Record<string, unknown>): boolean {
  const servers = container.mcpServers;
  if (!isPlainRecord(servers)) return false;
  return Object.values(servers).some(cfg => isPlainRecord(cfg) && cfg.enabled !== false);
}

function hasNonEmptyString(value: unknown): boolean {
  return typeof value === "string" && value.trim().length > 0;
}

function enforceRemoteRequestGuard(
  payload: Record<string, unknown>,
  providerConfig: Record<string, unknown>,
  headers: Headers,
): boolean {
  const remote = isRemoteSidecarRequest(payload, headers);
  if (!remote) return false;
  if (
    (providerConfig.nativeLocalExec !== undefined && providerConfig.nativeLocalExec !== "off")
    || (payload.nativeLocalExec !== undefined && payload.nativeLocalExec !== "off")
  ) {
    throw new SidecarGuardError(
      "REMOTE_LOCAL_EXEC_FORBIDDEN",
      "remote requests cannot enable local native execution in the adapter sidecar",
    );
  }
  if (providerConfig.unsafeAllowNativeLocalExec === true || payload.unsafeAllowNativeLocalExec === true) {
    throw new SidecarGuardError(
      "REMOTE_LOCAL_EXEC_FORBIDDEN",
      "remote requests cannot enable unsafeAllowNativeLocalExec in the adapter sidecar",
    );
  }
  if (hasEnabledDesktopExecutor(providerConfig) || hasEnabledDesktopExecutor(payload)) {
    throw new SidecarGuardError(
      "REMOTE_LOCAL_EXEC_FORBIDDEN",
      "remote requests cannot configure desktopExecutor commands in the adapter sidecar",
    );
  }
  if (hasLocalOrEnabledMcpServers(providerConfig) || hasLocalOrEnabledMcpServers(payload)) {
    throw new SidecarGuardError(
      "REMOTE_LOCAL_EXEC_FORBIDDEN",
      "remote requests cannot attach local MCP servers in the adapter sidecar",
    );
  }
  if (
    hasNonEmptyString(providerConfig.proxy)
    || hasNonEmptyString(providerConfig.noProxy)
    || hasNonEmptyString(payload.proxy)
    || hasNonEmptyString(payload.noProxy)
  ) {
    throw new SidecarGuardError(
      "REMOTE_LOCAL_EXEC_FORBIDDEN",
      "remote requests cannot override proxy or noProxy in the adapter sidecar",
    );
  }
  for (const key of REMOTE_WORKSPACE_KEYS) {
    for (const container of [payload, providerConfig]) {
      const val = container[key];
      if (val !== undefined && val !== null && val !== false && val !== "") {
        throw new SidecarGuardError(
          "REMOTE_LOCAL_EXEC_FORBIDDEN",
          `remote requests cannot supply local workspace/execution field ${key}`,
        );
      }
    }
  }
  return true;
}

function collectDevinUrlCandidates(values: readonly unknown[], label: string): string[] {
  const out: string[] = [];
  for (const raw of values) {
    if (raw === undefined || raw === null) continue;
    if (typeof raw !== "string") {
      throw new SidecarGuardError("DEVIN_HOST_INVALID", `Devin ${label} must be a string URL`);
    }
    const trimmed = raw.trim();
    if (!trimmed) continue;
    const validated = validateDevinApiBaseUrl(trimmed);
    if (!validated) {
      throw new SidecarGuardError(
        "DEVIN_HOST_INVALID",
        `Devin ${label} is not an allowlisted HTTPS Cognition/Devin server base URL`,
      );
    }
    out.push(validated);
  }
  return out;
}

function requireConsistentUrls(urls: readonly string[], mismatchMessage: string): string | undefined {
  if (urls.length === 0) return undefined;
  const first = urls[0]!;
  for (let i = 1; i < urls.length; i++) {
    if (urls[i] !== first) {
      throw new SidecarGuardError("DEVIN_HOST_MISMATCH", mismatchMessage);
    }
  }
  return first;
}

function resolveDevinSidecarHost(
  payload: Record<string, unknown>,
  providerConfig: Record<string, unknown>,
): { apiServerUrl: string; dedicated: boolean; dedicatedServerBaseUrl?: string } {
  const targets = collectDevinUrlCandidates(
    [payload.apiServerUrl, payload.apiBaseUrl, providerConfig.baseUrl],
    "apiServerUrl",
  );
  const validatedTarget = requireConsistentUrls(
    targets,
    "conflicting Devin server base URLs supplied in payload and providerConfig",
  );
  if (!validatedTarget) {
    throw new SidecarGuardError(
      "DEVIN_HOST_MISSING",
      "Devin sidecar requires an explicit apiServerUrl; refusing default host fallback",
    );
  }

  const dedicatedPins = collectDevinUrlCandidates(
    [payload.dedicatedServerBaseUrl, providerConfig.dedicatedServerBaseUrl],
    "dedicatedServerBaseUrl",
  );
  const genericPins = collectDevinUrlCandidates(
    [
      payload.pinnedApiBaseUrl,
      payload.expectedApiBaseUrl,
      providerConfig.pinnedApiBaseUrl,
      providerConfig.expectedApiBaseUrl,
    ],
    "pinnedApiBaseUrl",
  );
  const validatedPin = requireConsistentUrls(
    [...dedicatedPins, ...genericPins],
    "conflicting Devin pinned server base URLs supplied in request",
  );

  if (validatedPin !== undefined && validatedTarget !== validatedPin) {
    throw new SidecarGuardError(
      "DEVIN_HOST_MISMATCH",
      "refusing to send Devin request to a host that does not match the pinned server base URL",
    );
  }

  const dedicated =
    payload.dedicatedServer === true
    || payload.dedicatedServerKey === true
    || payload.keyKind === "dedicated"
    || providerConfig.dedicatedServer === true
    || providerConfig.dedicatedServerKey === true
    || providerConfig.keyKind === "dedicated"
    || dedicatedPins.length > 0;

  if (dedicated) {
    if (validatedPin === undefined) {
      throw new SidecarGuardError(
        "DEVIN_HOST_MISSING",
        "dedicated Devin server key requires an explicit pinned or dedicated server base URL",
      );
    }
    const targetHost = new URL(validatedTarget).hostname.toLowerCase();
    if (DEVIN_PUBLIC_MULTI_TENANT_HOSTS.has(targetHost)) {
      throw new SidecarGuardError(
        "DEVIN_HOST_MISMATCH",
        "refusing to send dedicated Devin server key to a shared public host",
      );
    }
  }
  return {
    apiServerUrl: validatedTarget,
    dedicated,
    dedicatedServerBaseUrl: dedicated ? validatedPin : undefined,
  };
}

function resolveFixedBaseUrl(
  providerName: "cursor" | "m365-copilot",
  payload: Record<string, unknown>,
  providerConfig: Record<string, unknown>,
): string {
  const expected = providerName === "cursor" ? CURSOR_FIXED_BASE_URL : M365_COPILOT_BASE_URL;
  for (const raw of [payload.baseUrl, payload.apiBaseUrl, providerConfig.baseUrl]) {
    if (raw === undefined || raw === null) continue;
    if (typeof raw !== "string") {
      throw new SidecarGuardError("INVALID_REQUEST", `${providerName} baseUrl must be a string`);
    }
    const trimmed = raw.trim();
    if (!trimmed) continue;
    let parsed: URL;
    try {
      parsed = new URL(trimmed);
    } catch {
      throw new SidecarGuardError("INVALID_REQUEST", `${providerName} sidecar requires ${expected}`);
    }
    const valid =
      parsed.protocol === "https:"
      && parsed.username === ""
      && parsed.password === ""
      && parsed.search === ""
      && parsed.hash === ""
      && (parsed.pathname === "" || parsed.pathname === "/")
      && parsed.origin.toLowerCase() === expected;
    if (!valid) {
      throw new SidecarGuardError("INVALID_REQUEST", `${providerName} sidecar requires ${expected}`);
    }
  }
  return expected;
}

function registerSensitiveHeaderSecret(name: string, value: string): void {
  if (!SENSITIVE_KEY_PATTERN.test(name)) return;
  registerActiveSecret(value);
  if (value.toLowerCase().startsWith("bearer ")) {
    registerActiveSecret(value.slice("bearer ".length));
  }
}

function registerProxySecrets(proxy: string): void {
  try {
    const parsed = new URL(proxy);
    if (parsed.username) {
      registerActiveSecret(parsed.username);
      try {
        registerActiveSecret(decodeURIComponent(parsed.username));
      } catch {
        // Ignore malformed percent escapes while preserving raw secret registration.
      }
    }
    if (parsed.password) {
      registerActiveSecret(parsed.password);
      try {
        registerActiveSecret(decodeURIComponent(parsed.password));
      } catch {
        // Ignore malformed percent escapes while preserving raw secret registration.
      }
    }
  } catch {
    const schemeEnd = proxy.indexOf("://");
    const at = proxy.indexOf("@", schemeEnd >= 0 ? schemeEnd + 3 : 0);
    if (at > 0) {
      const userinfo = proxy.slice(schemeEnd >= 0 ? schemeEnd + 3 : 0, at);
      registerActiveSecret(userinfo);
      const colon = userinfo.indexOf(":");
      if (colon >= 0) registerActiveSecret(userinfo.slice(colon + 1));
    }
  }
}

function parseHeaders(raw: unknown): Headers {
  const headers = new Headers();
  if (!isPlainRecord(raw)) return headers;
  for (const [k, v] of Object.entries(raw)) {
    if (typeof v !== "string") continue;
    if (isProviderHeaderReference(v) || isProviderHeaderReference(v.trim())) {
      throw new SidecarGuardError(
        "CREDENTIAL_BOUNDARY_VIOLATION",
        "sidecar refuses environment-variable header references",
      );
    }
    headers.set(k, v);
    registerSensitiveHeaderSecret(k, v);
  }
  return headers;
}

function sanitizeProviderHeaders(raw: unknown): Record<string, string> | undefined {
  if (!isPlainRecord(raw)) return undefined;
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(raw)) {
    if (typeof v !== "string") continue;
    if (isProviderHeaderReference(v) || isProviderHeaderReference(v.trim())) {
      throw new SidecarGuardError(
        "CREDENTIAL_BOUNDARY_VIOLATION",
        "sidecar refuses environment-variable header references in providerConfig.headers",
      );
    }
    registerSensitiveHeaderSecret(k, v);
    out[k] = v;
  }
  return Object.keys(out).length > 0 ? out : undefined;
}

function sanitizeProviderConfig(
  providerName: SidecarProvider,
  rawConfig: Record<string, unknown>,
  token: string | undefined,
  remote: boolean,
  resolvedBaseUrl: string,
): OcxProviderConfig {
  const headers = sanitizeProviderHeaders(rawConfig.headers);
  const proxy = !remote && typeof rawConfig.proxy === "string" && rawConfig.proxy.trim().length > 0
    ? rawConfig.proxy
    : undefined;
  const noProxy = !remote && typeof rawConfig.noProxy === "string" && rawConfig.noProxy.trim().length > 0
    ? rawConfig.noProxy
    : undefined;
  if (proxy) registerProxySecrets(proxy);
  return {
    baseUrl: resolvedBaseUrl,
    adapter: providerName,
    ...(token ? { apiKey: token } : {}),
    ...(proxy ? { proxy } : {}),
    ...(noProxy ? { noProxy } : {}),
    ...(headers ? { headers } : {}),
    ...(typeof rawConfig.contextWindow === "number" ? { contextWindow: rawConfig.contextWindow } : {}),
    ...(typeof rawConfig.defaultMaxOutputTokens === "number" ? { defaultMaxOutputTokens: rawConfig.defaultMaxOutputTokens } : {}),
    nativeLocalExec: "off",
    unsafeAllowNativeLocalExec: false,
    desktopExecutor: undefined,
    mcpServers: undefined,
  };
}

export function parseTurnPayload(providerName: SidecarProvider, payload: Record<string, unknown>): SidecarTurnInput {
  const providerConfig = isPlainRecord(payload.providerConfig) ? payload.providerConfig : {};
  for (const secretCandidate of [
    payload.accessToken,
    payload.apiKey,
    providerConfig.apiKey,
    payload.userJwt,
    providerConfig.userJwt,
  ]) {
    if (typeof secretCandidate === "string") registerActiveSecret(secretCandidate);
  }
  if (typeof providerConfig.proxy === "string") registerProxySecrets(providerConfig.proxy);
  if (isPlainRecord(providerConfig.headers)) {
    for (const [k, v] of Object.entries(providerConfig.headers)) {
      if (typeof v === "string") registerSensitiveHeaderSecret(k, v);
    }
  }

  const forbiddenCredKey = findForbiddenCredentialKey(payload);
  if (forbiddenCredKey) {
    throw new SidecarGuardError(
      "CREDENTIAL_BOUNDARY_VIOLATION",
      `sidecar does not perform OAuth refreshes or token-store writes (rejected field: ${forbiddenCredKey})`,
    );
  }
  const headers = parseHeaders(payload.headers);
  const token = [payload.accessToken, payload.apiKey, providerConfig.apiKey]
    .find((v): v is string => typeof v === "string" && v.trim().length > 0)?.trim();

  const remote = enforceRemoteRequestGuard(payload, providerConfig, headers);
  const devinHost = providerName === "devin" ? resolveDevinSidecarHost(payload, providerConfig) : undefined;
  const resolvedBaseUrl = devinHost
    ? devinHost.apiServerUrl
    : resolveFixedBaseUrl(providerName as "cursor" | "m365-copilot", payload, providerConfig);

  const modelId = typeof payload.modelId === "string" ? payload.modelId.trim() : "";
  if (!modelId) {
    throw new SidecarGuardError("INVALID_REQUEST", "turn.run payload requires a non-empty modelId");
  }
  if (!Array.isArray(payload.messages) || !payload.messages.every(item => isPlainRecord(item) && typeof item.role === "string")) {
    throw new SidecarGuardError("INVALID_REQUEST", "turn.run payload requires a messages array of role objects");
  }
  const systemPrompt = Array.isArray(payload.systemPrompt)
    ? payload.systemPrompt.filter((s): s is string => typeof s === "string")
    : undefined;
  const tools = Array.isArray(payload.tools) ? (payload.tools as OcxTool[]) : undefined;
  const rawOptions = isPlainRecord(payload.options) ? payload.options : {};
  const parsed: OcxParsedRequest = {
    modelId,
    stream: payload.stream === true,
    context: {
      messages: payload.messages as OcxMessage[],
      ...(systemPrompt ? { systemPrompt } : {}),
      ...(tools ? { tools } : {}),
    },
    options: {
      ...(typeof rawOptions.maxOutputTokens === "number" ? { maxOutputTokens: rawOptions.maxOutputTokens } : {}),
      ...(typeof rawOptions.temperature === "number" ? { temperature: rawOptions.temperature } : {}),
      ...(typeof rawOptions.topP === "number" ? { topP: rawOptions.topP } : {}),
      ...(typeof rawOptions.reasoning === "string" ? { reasoning: rawOptions.reasoning as OcxParsedRequest["options"]["reasoning"] } : {}),
      ...(rawOptions.toolChoice !== undefined ? { toolChoice: rawOptions.toolChoice as OcxParsedRequest["options"]["toolChoice"] } : {}),
    },
  };
  const provider = sanitizeProviderConfig(providerName, providerConfig, token, remote, resolvedBaseUrl);
  return {
    providerName,
    provider,
    parsed,
    headers,
    remote,
    apiServerUrl: devinHost?.apiServerUrl,
    dedicatedServer: devinHost?.dedicated ?? false,
    dedicatedServerBaseUrl: devinHost?.dedicatedServerBaseUrl,
  };
}
