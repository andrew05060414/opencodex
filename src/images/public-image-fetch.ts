import { assessUrlDestination, resolvePublicAddresses } from "../lib/destination-policy";
import { pinnedHttpGet, type PinnedAddress } from "../lib/pinned-http";

export const MAX_DOWNLOAD_BYTES = 50 * 1024 * 1024;
const DOWNLOAD_CONNECT_TIMEOUT_MS = 10_000;

export type PinnedDownloadFn = (
  url: string,
  pinned: PinnedAddress,
  signal?: AbortSignal,
) => Promise<Response>;

export function sniffImageExtension(bytes: Uint8Array): "png" | "jpg" | "webp" | "gif" | null {
  if (bytes.byteLength === 0) return null;
  const sig = Buffer.from(bytes.slice(0, 12)).toString("latin1");
  if (sig.startsWith("\x89PNG\r\n\x1a\n")) return "png";
  if (sig.startsWith("\xff\xd8\xff")) return "jpg";
  if (sig.startsWith("RIFF") && sig.slice(8, 12) === "WEBP") return "webp";
  if (sig.startsWith("GIF8")) return "gif";
  return null;
}

function pickPinnedAddress(addresses: PinnedAddress[]): PinnedAddress {
  return addresses.find(a => a.family === 4) ?? addresses[0]!;
}

export async function connectPublicHttps(
  url: string,
  options: {
    context: string;
    signal?: AbortSignal;
    pinnedDownload?: PinnedDownloadFn;
    maxBytes?: number;
  },
): Promise<Response> {
  let parsedUrl: URL;
  try { parsedUrl = new URL(url); } catch { throw new Error(`${options.context} URL is not valid`); }
  if (parsedUrl.protocol !== "https:") {
    throw new Error(`${options.context} URL must use HTTPS, got ${parsedUrl.protocol}`);
  }
  const assessment = assessUrlDestination(url);
  if (assessment && assessment.kind !== "public" && assessment.kind !== "hostname") {
    throw new Error(`${options.context} URL targets ${assessment.detail}`);
  }
  const resolved = await resolvePublicAddresses(url, options.context);
  const pinned = pickPinnedAddress(resolved.addresses);
  const download = options.pinnedDownload ?? ((resource, peer, signal) =>
    pinnedHttpGet(resource, peer, signal, {
      maxBytes: options.maxBytes ?? MAX_DOWNLOAD_BYTES,
      connectTimeoutMs: DOWNLOAD_CONNECT_TIMEOUT_MS,
      context: `${options.context} download`,
    }));
  return download(url, pinned, options.signal);
}

export async function fetchPublicHttpsImage(
  url: string,
  options?: {
    signal?: AbortSignal;
    pinnedDownload?: PinnedDownloadFn;
    maxBytes?: number;
  },
): Promise<Response> {
  const resp = await connectPublicHttps(url, {
    context: "image",
    signal: options?.signal,
    pinnedDownload: options?.pinnedDownload,
    maxBytes: options?.maxBytes,
  });
  if (!resp.ok || (resp.status >= 300 && resp.status < 400)) {
    try { await resp.body?.cancel(); } catch { /* ignore */ }
    throw new Error("image download failed");
  }
  return resp;
}
