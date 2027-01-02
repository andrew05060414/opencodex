# Isolated Bun Adapter Sidecar Entry

`src/adapters/sidecar-entry.ts` and `src/adapters/sidecar-entry/` provide a versioned NDJSON stdio sidecar entrypoint for on-demand Bun execution of `cursor`, `devin`, and `m365-copilot` adapter turns under the child supervisor contract.

## Modules

- `src/adapters/sidecar-entry.ts`: standalone stdio entrypoint isolating NDJSON `stdout` from delegated `console` or `stdout` writes, redacting direct `stderr` writes and per-call secrets, enforcing bounded line framing and NUL-byte rejection, draining cleanly on `stdin` EOF, and terminating background shells and in-memory caches on `SIGTERM` or `SIGINT`.
- `src/adapters/sidecar-entry/protocol.ts`: schema version (`1`), provider allowlist (`cursor`, `devin`, `m365-copilot`), `OCX_BUN_ADAPTER_PROVIDER` pinning, method allowlist (`ping`, `capabilities`, `turn.run`), bounded frame sizing, prototype-key rejection, credential-boundary key rejection, and secret scrubbing.
- `src/adapters/sidecar-entry/guards.ts`: remote-request local-exec refusal (`REMOTE_LOCAL_EXEC_FORBIDDEN`), Devin dedicated-server host pinning and missing-host fail-closed guard (`DEVIN_HOST_MISSING`, `DEVIN_HOST_INVALID`, `DEVIN_HOST_MISMATCH`), and sanitized provider/request construction.
- `src/adapters/sidecar-entry/cursor-runner.ts`, `devin-runner.ts`, and `m365-runner.ts`: isolated turn runners delegating to the pure adapter leaves (`src/adapters/cursor.ts` with `src/adapters/cursor/jwt-payload.ts`, `src/adapters/devin/cloud-direct/*` with `src/oauth/devin/api-base.ts`, and `src/adapters/m365-copilot/*` with `src/adapters/m365-copilot/claims.ts` and `src/images/public-image-fetch.ts`).
- `src/adapters/sidecar-entry/dispatch.ts`: request dispatcher handling `ping`, `capabilities`, and `turn.run`.

## Engine-Boundary Isolation

- The sidecar never imports `bun:sqlite`, `src/oauth/store.ts`, OAuth login or refresh mutators, `src/local-credentials/`, `src/providers/api-key-resolve.ts`, `src/lib/keyring-native.ts`, `src/lib/config-ownership*`, `src/config/atomic-write.ts`, `src/state/`, `src/storage/`, `src/server/`, `src/lab/`, or `src/runtime/home-lease.ts`. `tests/adapters/adapter-sidecar-entry.test.ts` enforces this import-graph boundary statically.
- Credentials arrive as short-lived per-call tokens only; environment-variable header references are rejected; Devin `user_jwt` stays strictly in memory and is wiped on shutdown.
- Remote requests fail closed on multi-hop forwarding headers and refuse any local workspace, git, filesystem, shell, MCP, proxy override, or desktop-executor option across both payload and `providerConfig`.
- Upstream endpoints are fixed (`https://api2.cursor.sh` for Cursor, `https://substrate.office.com` for M365 Copilot) or strictly allowlisted and pinned for Devin (requiring a non-shared pinned base URL for dedicated keys).
- Devin outbound `GetChatMessage` frames stay uncompressed and inbound Connect-RPC decompression enforces bounded output caps.
