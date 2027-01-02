import { redactSecretString, redactUserPath } from "../../lib/redact";

export const BUN_ADAPTER_SCHEMA_VERSION = 1 as const;
const DEFAULT_MAX_FRAME_BYTES = 1024 * 1024;
const MIN_MAX_FRAME_BYTES = 16 * 1024;
const MAX_MAX_FRAME_BYTES = 8 * 1024 * 1024;
const MAX_REQUEST_ID_LENGTH = 128;

export const SIDECAR_PROVIDERS = ["cursor", "devin", "m365-copilot"] as const;
export type SidecarProvider = (typeof SIDECAR_PROVIDERS)[number];

export const SIDECAR_METHODS = ["ping", "capabilities", "turn.run"] as const;
type SidecarMethod = (typeof SIDECAR_METHODS)[number];

export type SidecarErrorCode =
  | "INVALID_FRAME"
  | "FRAME_TOO_LARGE"
  | "RESPONSE_TOO_LARGE"
  | "INVALID_JSON"
  | "INVALID_REQUEST"
  | "UNSUPPORTED_SCHEMA"
  | "UNSUPPORTED_PROVIDER"
  | "PROVIDER_MISMATCH"
  | "UNKNOWN_METHOD"
  | "CREDENTIAL_BOUNDARY_VIOLATION"
  | "REMOTE_LOCAL_EXEC_FORBIDDEN"
  | "DEVIN_HOST_MISSING"
  | "DEVIN_HOST_INVALID"
  | "DEVIN_HOST_MISMATCH"
  | "CANCELLED"
  | "INTERNAL_ERROR";

export interface SidecarRequest {
  readonly schema: typeof BUN_ADAPTER_SCHEMA_VERSION;
  readonly id: string;
  readonly provider: SidecarProvider;
  readonly method: SidecarMethod;
  readonly payload: Record<string, unknown>;
}

interface SidecarErrorPayload {
  readonly code: SidecarErrorCode;
  readonly message: string;
  readonly retryable: boolean;
}

interface SidecarSuccessResponse {
  readonly schema: typeof BUN_ADAPTER_SCHEMA_VERSION;
  readonly id: string;
  readonly ok: true;
  readonly result: Record<string, unknown>;
}

interface SidecarErrorResponse {
  readonly schema: typeof BUN_ADAPTER_SCHEMA_VERSION;
  readonly id: string;
  readonly ok: false;
  readonly error: SidecarErrorPayload;
}

export type SidecarResponse = SidecarSuccessResponse | SidecarErrorResponse;

const VALID_PROVIDERS = new Set<string>(SIDECAR_PROVIDERS);
const VALID_METHODS = new Set<string>(SIDECAR_METHODS);
const UNSAFE_OBJECT_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const FORBIDDEN_CREDENTIAL_KEYS = new Set([
  "refreshToken",
  "refresh_token",
  "oauthRefresh",
  "oauth_refresh",
  "authStorePath",
  "auth_store_path",
  "tokenStorePath",
  "token_store_path",
  "credentialStorePath",
  "credential_store_path",
  "persistCredentials",
  "persist_credentials",
  "writeTokenStore",
  "write_token_store",
]);

const activeSecrets = new Set<string>();

export function registerActiveSecret(secret: string | undefined): void {
  const trimmed = secret?.trim();
  if (!trimmed || trimmed.length < 6) return;
  activeSecrets.add(trimmed);
}

export function clearActiveSecrets(): void {
  activeSecrets.clear();
}

export function sanitizeSidecarText(input: string): string {
  let out = input;
  for (const secret of activeSecrets) {
    if (out.includes(secret)) out = out.replaceAll(secret, "[REDACTED]");
  }
  return redactSecretString(redactUserPath(out));
}

export function resolveSidecarMaxFrameBytes(raw = process.env.OCX_BUN_ADAPTER_MAX_FRAME_BYTES): number {
  const trimmed = raw?.trim();
  if (!trimmed) return DEFAULT_MAX_FRAME_BYTES;
  const parsed = Number(trimmed);
  if (!Number.isInteger(parsed) || parsed < MIN_MAX_FRAME_BYTES) return DEFAULT_MAX_FRAME_BYTES;
  return Math.min(parsed, MAX_MAX_FRAME_BYTES);
}

export function resolvePinnedProvider(
  raw = process.env.OCX_BUN_ADAPTER_PROVIDER,
): { ok: true; provider?: SidecarProvider } | { ok: false; message: string } {
  const trimmed = raw?.trim();
  if (!trimmed) return { ok: true, provider: undefined };
  if (!VALID_PROVIDERS.has(trimmed)) {
    return { ok: false, message: "OCX_BUN_ADAPTER_PROVIDER names an unsupported sidecar provider" };
  }
  return { ok: true, provider: trimmed as SidecarProvider };
}

export function isPlainRecord(value: unknown): value is Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return false;
  const proto = Object.getPrototypeOf(value);
  return proto === Object.prototype || proto === null;
}

function findUnsafeObjectKey(value: unknown, depth = 0): string | undefined {
  if (depth > 16 || value === null || typeof value !== "object") return undefined;
  if (Array.isArray(value)) {
    for (const item of value) {
      const hit = findUnsafeObjectKey(item, depth + 1);
      if (hit) return hit;
    }
    return undefined;
  }
  for (const key of Object.keys(value as Record<string, unknown>)) {
    if (UNSAFE_OBJECT_KEYS.has(key)) return key;
    const hit = findUnsafeObjectKey((value as Record<string, unknown>)[key], depth + 1);
    if (hit) return hit;
  }
  return undefined;
}

export function findForbiddenCredentialKey(value: unknown, depth = 0): string | undefined {
  if (depth > 8 || value === null || typeof value !== "object") return undefined;
  if (Array.isArray(value)) {
    for (const item of value) {
      const hit = findForbiddenCredentialKey(item, depth + 1);
      if (hit) return hit;
    }
    return undefined;
  }
  for (const [key, child] of Object.entries(value as Record<string, unknown>)) {
    if (FORBIDDEN_CREDENTIAL_KEYS.has(key) && child !== undefined && child !== null && child !== false && child !== "") {
      return key;
    }
    if (key === "messages" || key === "tools") continue;
    const hit = findForbiddenCredentialKey(child, depth + 1);
    if (hit) return hit;
  }
  return undefined;
}

export function okResponse(id: string, result: Record<string, unknown>): SidecarSuccessResponse {
  return { schema: BUN_ADAPTER_SCHEMA_VERSION, id, ok: true, result };
}

export function errorResponse(
  id: string,
  code: SidecarErrorCode,
  message: string,
  retryable = false,
): SidecarErrorResponse {
  return {
    schema: BUN_ADAPTER_SCHEMA_VERSION,
    id,
    ok: false,
    error: { code, message: sanitizeSidecarText(message), retryable },
  };
}

export function serializeSidecarResponse(response: SidecarResponse, maxFrameBytes: number): string {
  const line = `${JSON.stringify(response)}\n`;
  if (Buffer.byteLength(line, "utf8") <= maxFrameBytes) return line;
  const fallback = errorResponse(
    response.id,
    "RESPONSE_TOO_LARGE",
    `sidecar response exceeds ${maxFrameBytes} byte frame limit`,
    false,
  );
  return `${JSON.stringify(fallback)}\n`;
}

export function parseSidecarRequestLine(
  rawLine: string,
  maxFrameBytes: number,
  pinnedProvider?: SidecarProvider,
): { ok: true; request: SidecarRequest } | { ok: false; response: SidecarErrorResponse } {
  if (rawLine.includes("\0")) {
    return { ok: false, response: errorResponse("", "INVALID_FRAME", "request frame contained NUL byte") };
  }
  if (Buffer.byteLength(rawLine, "utf8") > maxFrameBytes) {
    return {
      ok: false,
      response: errorResponse("", "FRAME_TOO_LARGE", `request frame exceeds ${maxFrameBytes} byte limit`),
    };
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(rawLine);
  } catch {
    return { ok: false, response: errorResponse("", "INVALID_JSON", "malformed JSON request frame") };
  }
  if (!isPlainRecord(parsed)) {
    return { ok: false, response: errorResponse("", "INVALID_REQUEST", "request frame must be a JSON object") };
  }
  const id = typeof parsed.id === "string"
    && parsed.id.trim().length > 0
    && parsed.id.length <= MAX_REQUEST_ID_LENGTH
    && !/[\x00-\x1f\x7f]/.test(parsed.id)
    ? parsed.id
    : null;
  if (id === null) {
    return { ok: false, response: errorResponse("", "INVALID_REQUEST", "request id must be a non-empty string") };
  }
  if (parsed.schema !== BUN_ADAPTER_SCHEMA_VERSION) {
    return {
      ok: false,
      response: errorResponse(id, "UNSUPPORTED_SCHEMA", `unsupported schema version; expected ${BUN_ADAPTER_SCHEMA_VERSION}`),
    };
  }
  if (typeof parsed.provider !== "string" || !VALID_PROVIDERS.has(parsed.provider)) {
    return { ok: false, response: errorResponse(id, "UNSUPPORTED_PROVIDER", "unsupported sidecar provider") };
  }
  const provider = parsed.provider as SidecarProvider;
  if (pinnedProvider !== undefined && provider !== pinnedProvider) {
    return {
      ok: false,
      response: errorResponse(id, "PROVIDER_MISMATCH", `worker is pinned to provider ${pinnedProvider}`),
    };
  }
  if (typeof parsed.method !== "string" || !VALID_METHODS.has(parsed.method)) {
    return { ok: false, response: errorResponse(id, "UNKNOWN_METHOD", "unknown sidecar method") };
  }
  const payload = parsed.payload === undefined ? {} : parsed.payload;
  if (!isPlainRecord(payload)) {
    return { ok: false, response: errorResponse(id, "INVALID_REQUEST", "request payload must be an object") };
  }
  const unsafeKey = findUnsafeObjectKey(payload);
  if (unsafeKey) {
    return { ok: false, response: errorResponse(id, "INVALID_REQUEST", `disallowed object key: ${unsafeKey}`) };
  }
  return {
    ok: true,
    request: {
      schema: BUN_ADAPTER_SCHEMA_VERSION,
      id,
      provider,
      method: parsed.method as SidecarMethod,
      payload,
    },
  };
}
