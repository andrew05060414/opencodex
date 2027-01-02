import {
  beginBackgroundShellShutdown,
  terminateAllBackgroundShells,
} from "./cursor/native-exec-shell";
import { clearCachedUserJwt } from "./devin/cloud-direct/auth";
import { clearCachedCatalog } from "./devin/cloud-direct/catalog";
import { dispatchSidecarRequest } from "./sidecar-entry/dispatch";
import {
  clearActiveSecrets,
  errorResponse,
  parseSidecarRequestLine,
  resolvePinnedProvider,
  resolveSidecarMaxFrameBytes,
  sanitizeSidecarText,
  serializeSidecarResponse,
  type SidecarResponse,
} from "./sidecar-entry/protocol";

const SHUTDOWN_DRAIN_GRACE_MS = 2_500;

function formatSanitizedArgs(args: readonly unknown[]): string {
  return args
    .map(arg => {
      if (typeof arg === "string") return sanitizeSidecarText(arg);
      if (arg instanceof Error) return sanitizeSidecarText(arg.message);
      try {
        return sanitizeSidecarText(JSON.stringify(arg));
      } catch {
        return sanitizeSidecarText(String(arg));
      }
    })
    .join(" ");
}

function wrapSanitizedWrite(
  sink: typeof process.stderr.write,
): typeof process.stderr.write {
  return (
    chunk: string | Uint8Array,
    encodingOrCb?: BufferEncoding | ((err?: Error | null) => void),
    maybeCb?: (err?: Error | null) => void,
  ): boolean => {
    const text = typeof chunk === "string" ? chunk : Buffer.from(chunk).toString("utf8");
    const sanitized = sanitizeSidecarText(text);
    const cb = typeof encodingOrCb === "function" ? encodingOrCb : maybeCb;
    if (cb) return sink(sanitized, cb);
    return sink(sanitized);
  };
}

function installProtocolStdioGuards(maxFrameBytes: number): (response: SidecarResponse) => Promise<void> {
  const rawStdoutWrite = process.stdout.write.bind(process.stdout);
  const rawStderrWrite = process.stderr.write.bind(process.stderr);

  const writeStderrSanitized = (args: readonly unknown[]): void => {
    rawStderrWrite(`${formatSanitizedArgs(args)}\n`);
  };

  // Isolate NDJSON stdout and redact stderr so delegated adapter modules cannot corrupt frames or leak secrets.
  console.log = (...args: unknown[]) => writeStderrSanitized(args);
  console.info = (...args: unknown[]) => writeStderrSanitized(args);
  console.debug = (...args: unknown[]) => writeStderrSanitized(args);
  console.warn = (...args: unknown[]) => writeStderrSanitized(args);
  console.error = (...args: unknown[]) => writeStderrSanitized(args);

  const sanitizedStderr = wrapSanitizedWrite(rawStderrWrite);
  process.stdout.write = sanitizedStderr;
  process.stderr.write = sanitizedStderr;

  return (response: SidecarResponse) =>
    new Promise<void>((resolve, reject) => {
      const payload = serializeSidecarResponse(response, maxFrameBytes);
      rawStdoutWrite(payload, (err?: Error | null) => {
        if (err) reject(err);
        else resolve();
      });
    });
}

async function cleanupSidecarResources(): Promise<void> {
  beginBackgroundShellShutdown();
  clearCachedUserJwt();
  clearCachedCatalog();
  clearActiveSecrets();
  await terminateAllBackgroundShells().catch(() => undefined);
}

async function runAdapterSidecar(): Promise<void> {
  const maxFrameBytes = resolveSidecarMaxFrameBytes();
  const pinned = resolvePinnedProvider();
  const writeResponse = installProtocolStdioGuards(maxFrameBytes);
  if (!pinned.ok) {
    process.stderr.write(`adapter-sidecar startup error: ${pinned.message}\n`);
    process.exit(1);
  }
  const pinnedProvider = pinned.provider;

  const controller = new AbortController();
  let shuttingDown = false;
  let exitCode = 0;
  let tail: Promise<void> = Promise.resolve();
  let buffer = "";
  let bufferBytes = 0;
  let lineOverflow = false;

  const failOnWriteError = (error: unknown): void => {
    const detail = error instanceof Error ? error.message : String(error);
    process.stderr.write(`adapter-sidecar write error: ${detail}\n`);
    exitCode = 1;
    shuttingDown = true;
    controller.abort();
    process.stdin.pause();
  };

  const enqueueError = (response: SidecarResponse): void => {
    tail = tail
      .then(async () => {
        if (shuttingDown) return;
        await writeResponse(response);
      })
      .catch(failOnWriteError);
  };

  const enqueueLine = (rawLine: string): void => {
    const trimmed = rawLine.replace(/\r$/, "");
    if (trimmed.trim().length === 0) return;
    tail = tail
      .then(async () => {
        if (shuttingDown || controller.signal.aborted) return;
        const parsed = parseSidecarRequestLine(trimmed, maxFrameBytes, pinnedProvider);
        if (!parsed.ok) {
          await writeResponse(parsed.response);
          return;
        }
        const response = await dispatchSidecarRequest(parsed.request, controller.signal, {
          maxFrameBytes,
          pinnedProvider,
        });
        if (!shuttingDown) await writeResponse(response);
      })
      .catch(failOnWriteError);
  };

  const drainAndExit = (code: number, graceMs?: number): void => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    if (graceMs !== undefined) {
      timer = setTimeout(() => process.exit(exitCode || code), graceMs);
      timer.unref();
    }
    void tail
      .finally(() => cleanupSidecarResources())
      .finally(() => {
        if (timer) clearTimeout(timer);
        process.exit(exitCode || code);
      });
  };

  const handleSignal = (signal: NodeJS.Signals): void => {
    const code = signal === "SIGINT" ? 130 : 143;
    if (shuttingDown) return;
    shuttingDown = true;
    controller.abort();
    process.stdin.pause();
    drainAndExit(code, SHUTDOWN_DRAIN_GRACE_MS);
  };

  process.on("SIGTERM", handleSignal);
  process.on("SIGINT", handleSignal);

  process.stdin.setEncoding("utf8");
  process.stdin.on("data", (chunk: string) => {
    if (shuttingDown) return;
    let cursor = 0;
    while (cursor < chunk.length) {
      const nl = chunk.indexOf("\n", cursor);
      const end = nl === -1 ? chunk.length : nl;
      const segment = chunk.slice(cursor, end);
      if (!lineOverflow) {
        const segmentBytes = Buffer.byteLength(segment, "utf8");
        if (bufferBytes + segmentBytes > maxFrameBytes) {
          lineOverflow = true;
          buffer = "";
          bufferBytes = 0;
          enqueueError(
            errorResponse("", "FRAME_TOO_LARGE", `request frame exceeds ${maxFrameBytes} byte limit`),
          );
        } else {
          buffer += segment;
          bufferBytes += segmentBytes;
        }
      }
      if (nl !== -1) {
        if (lineOverflow) {
          lineOverflow = false;
        } else {
          const line = buffer;
          buffer = "";
          bufferBytes = 0;
          enqueueLine(line);
        }
        cursor = nl + 1;
      } else {
        cursor = chunk.length;
      }
    }
  });

  process.stdin.on("end", () => {
    if (!shuttingDown) {
      if (!lineOverflow && buffer.trim().length > 0) {
        const line = buffer;
        buffer = "";
        bufferBytes = 0;
        enqueueLine(line);
      }
      drainAndExit(exitCode);
    }
  });

  process.stdin.on("error", error => {
    const detail = error instanceof Error ? error.message : String(error);
    process.stderr.write(`adapter-sidecar stdin error: ${detail}\n`);
    exitCode = 1;
    shuttingDown = true;
    controller.abort();
    drainAndExit(exitCode, SHUTDOWN_DRAIN_GRACE_MS);
  });
}

if (import.meta.main) {
  void runAdapterSidecar();
}
