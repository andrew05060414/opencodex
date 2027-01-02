import {
  CURSOR_CONNECT_COMPRESSION_RATIO_LIMIT,
  CURSOR_CONNECT_MAX_DECOMPRESSED_TURN_BYTES,
} from "../cursor/connect-decompress";
import { MAX_CONNECT_FRAME_OUTPUT_BYTES } from "../devin/cloud-direct/wire";
import { runCursorSidecarTurn } from "./cursor-runner";
import { runDevinSidecarTurn } from "./devin-runner";
import { parseTurnPayload, SidecarGuardError } from "./guards";
import { runM365SidecarTurn } from "./m365-runner";
import {
  BUN_ADAPTER_SCHEMA_VERSION,
  clearActiveSecrets,
  errorResponse,
  okResponse,
  SIDECAR_METHODS,
  SIDECAR_PROVIDERS,
  type SidecarProvider,
  type SidecarRequest,
  type SidecarResponse,
} from "./protocol";

const M365_MAX_FRAME_BYTES = 2 * 1024 * 1024;

export async function dispatchSidecarRequest(
  request: SidecarRequest,
  signal: AbortSignal,
  options: { maxFrameBytes: number; pinnedProvider?: SidecarProvider },
): Promise<SidecarResponse> {
  if (signal.aborted) {
    return errorResponse(request.id, "CANCELLED", "sidecar worker is shutting down", true);
  }
  if (request.method === "ping") {
    return okResponse(request.id, {
      status: "ok",
      schema: BUN_ADAPTER_SCHEMA_VERSION,
      pid: process.pid,
      engine: "ts",
      provider: request.provider,
      providers: [...SIDECAR_PROVIDERS],
      ...(options.pinnedProvider ? { pinnedProvider: options.pinnedProvider } : {}),
    });
  }
  if (request.method === "capabilities") {
    return okResponse(request.id, {
      schema: BUN_ADAPTER_SCHEMA_VERSION,
      engine: "ts",
      provider: request.provider,
      providers: [...SIDECAR_PROVIDERS],
      ...(options.pinnedProvider ? { pinnedProvider: options.pinnedProvider } : {}),
      methods: [...SIDECAR_METHODS],
      maxFrameBytes: options.maxFrameBytes,
      boundaries: {
        credentialRefresh: false,
        tokenStoreWrites: false,
        remoteLocalExec: false,
        devinUserJwtMemoryOnly: true,
        devinDedicatedHostGuard: true,
        devinOutboundUncompressed: true,
        responseDecompressionCaps: {
          cursorTurnMaxBytes: CURSOR_CONNECT_MAX_DECOMPRESSED_TURN_BYTES,
          cursorRatioLimit: CURSOR_CONNECT_COMPRESSION_RATIO_LIMIT,
          devinFrameMaxBytes: MAX_CONNECT_FRAME_OUTPUT_BYTES,
          m365FrameMaxBytes: M365_MAX_FRAME_BYTES,
        },
      },
    });
  }
  try {
    const turnInput = parseTurnPayload(request.provider, request.payload);
    if (request.provider === "cursor") {
      return okResponse(request.id, await runCursorSidecarTurn(turnInput, signal));
    }
    if (request.provider === "devin") {
      return okResponse(request.id, await runDevinSidecarTurn(turnInput, signal));
    }
    return okResponse(request.id, await runM365SidecarTurn(turnInput, signal));
  } catch (error) {
    if (error instanceof SidecarGuardError) {
      return errorResponse(request.id, error.code, error.message, error.retryable);
    }
    if (signal.aborted) {
      return errorResponse(request.id, "CANCELLED", "sidecar request cancelled", true);
    }
    return errorResponse(
      request.id,
      "INTERNAL_ERROR",
      error instanceof Error ? error.message : String(error),
      false,
    );
  } finally {
    clearActiveSecrets();
  }
}
