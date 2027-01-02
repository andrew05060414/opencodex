import { appendFileSync } from "node:fs";

const ledgerPath = process.argv[2] ?? "";
const decoder = new TextDecoder();
let buffer = "";
let cancelled = false;
let parkHold: ReturnType<typeof setTimeout> | null = null;

function clearParkHold(): void {
  if (parkHold !== null) {
    clearTimeout(parkHold);
    parkHold = null;
  }
}

function record(event: Record<string, unknown>): void {
  if (!ledgerPath) return;
  appendFileSync(ledgerPath, JSON.stringify({ pid: process.pid, ...event }) + "\n");
}

function send(msg: Record<string, unknown>): void {
  process.stdout.write(JSON.stringify(msg) + "\n");
}

process.on("SIGTERM", () => {
  clearParkHold();
  record({ kind: "sigterm" });
  process.exit(0);
});

record({ kind: "start" });
send({ jsonrpc: "2.0", method: "child/ready", params: { pid: process.pid } });

const reader = Bun.stdin.stream().getReader();
try {
  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });
    let nl = buffer.indexOf("\n");
    while (nl !== -1) {
      const line = buffer.slice(0, nl).trim();
      buffer = buffer.slice(nl + 1);
      nl = buffer.indexOf("\n");
      if (!line) continue;
      const frame = JSON.parse(line) as { id?: number; method?: string; params?: Record<string, unknown> };
      record({ kind: "rpc", method: frame.method, params: frame.params ?? {} });
      if (frame.method === "initialize") {
        send({ jsonrpc: "2.0", id: frame.id, result: { protocolVersion: 1 } });
      } else if (frame.method === "session/new") {
        send({ jsonrpc: "2.0", id: frame.id, result: { sessionId: `sess_${process.pid}` } });
      } else if (frame.method === "session/prompt") {
        const parkTool = frame.params?.parkTool === true;
        if (parkTool) {
          clearParkHold();
          parkHold = setTimeout(() => process.exit(0), 15_000);
          send({
            jsonrpc: "2.0",
            method: "session/update",
            params: { type: "tool_call", callId: frame.params?.callId ?? "call-1", status: "in_progress" },
          });
        } else {
          send({
            jsonrpc: "2.0",
            id: frame.id,
            result: { stopReason: cancelled ? "cancelled" : "end_turn" },
          });
        }
      } else if (frame.method === "session/complete_tool") {
        clearParkHold();
        send({
          jsonrpc: "2.0",
          id: frame.id,
          result: { stopReason: "end_turn", callId: frame.params?.callId ?? "call-1" },
        });
      } else if (frame.method === "session/cancel") {
        clearParkHold();
        cancelled = true;
        send({ jsonrpc: "2.0", id: frame.id, result: { cancelled: true } });
        record({ kind: "cancelled" });
        process.exit(0);
      }
    }
  }
} finally {
  record({ kind: "exit" });
}
