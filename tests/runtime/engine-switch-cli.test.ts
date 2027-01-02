import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createHash, generateKeyPairSync, randomUUID, sign as cryptoSign } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { runEngineCommand } from "../../src/cli/engine-report";
import { runEngineSwitchCli } from "../../src/engine-switch/cli";
import { readCredentialEngineOwner } from "../../src/engine-switch/ownership";
import type { SignedBundleInput } from "../../src/engine-switch/preflight.mjs";
import { STATE_STORE_FORMATS } from "../../src/state/formats";
import { removeTreeWithRetry } from "../helpers/remove-tree";

const DEFAULT_READS: Record<string, [number, number]> = Object.fromEntries(
  STATE_STORE_FORMATS.map(store => [store.id, [store.oldestReadable, store.format] as [number, number]]),
);

function makeValidStateManifest() {
  return {
    schema: 1,
    homeId: randomUUID(),
    writtenBy: { version: "2.105.0", engine: "ts" },
    rollbackFloor: null,
    stores: Object.fromEntries(
      STATE_STORE_FORMATS.map(store => [store.id, { format: store.format, minReader: store.minReader, kind: store.kind, rollback: store.rollback }]),
    ),
  };
}

let workspace = "";

beforeEach(() => {
  workspace = realpathSync(mkdtempSync(join(tmpdir(), "ocx-engine-cli-")));
});

afterEach(() => {
  removeTreeWithRetry(workspace);
});

function makeSignedBundle(engineChannel: "internal" | "public", binarySha256: string): SignedBundleInput {
  const { publicKey, privateKey } = generateKeyPairSync("ed25519");
  const manifestBytes = Buffer.from(JSON.stringify({
    schema: "ocx.engine.bundle/1",
    engineChannel,
    target: { platform: process.platform, arch: process.arch },
    binary: { sha256: binarySha256 },
    reads: DEFAULT_READS,
  }), "utf8");
  const signatureBase64 = cryptoSign(null, manifestBytes, privateKey).toString("base64");
  return {
    manifestBytes,
    signatureBase64,
    publicKeyPem: publicKey.export({ type: "spki", format: "pem" }).toString(),
  };
}

function createHome(name: string) {
  const home = join(workspace, name);
  mkdirSync(home, { recursive: true });
  writeFileSync(join(home, "config.json"), `${JSON.stringify({ port: 10100 }, null, 2)}\n`);
  writeFileSync(join(home, "state-manifest.json"), JSON.stringify(makeValidStateManifest()));
  const fakeAuthToken = ["sk", "proj", "SecretCliToken998877665544332211"].join("-");
  writeFileSync(join(home, "auth.json"), JSON.stringify({ openai: { access_token: fakeAuthToken } }));
  const binaryPath = join(workspace, `${name}-rust.bin`);
  const content = Buffer.from(`rust-bin-${name}`);
  writeFileSync(binaryPath, content);
  const binarySha256 = createHash("sha256").update(content).digest("hex");
  return { home, binaryPath, binarySha256 };
}

describe("ocx engine status|switch|rollback|recover CLI", () => {
  test("public builds default to ts and reject switching to rust even when internal env vars are set", async () => {
    const { home, binaryPath, binarySha256 } = createHome("public-gate");
    const prevOcx = process.env.OCX_ENGINE_CHANNEL;
    const prevOpencodex = process.env.OPENCODEX_ENGINE_CHANNEL;
    process.env.OCX_ENGINE_CHANNEL = "internal";
    process.env.OPENCODEX_ENGINE_CHANNEL = "internal";
    try {
      const statusOut: string[] = [];
      const statusCode = await runEngineCommand(["status", "--json"], {
        switchDeps: { configDir: home, version: "2.105.0" },
        stdout: line => statusOut.push(line),
        stderr: () => {},
      });
      expect(statusCode).toBe(0);
      const status = JSON.parse(statusOut.join("\n"));
      expect(status.schema).toBe("ocx.engine.status/1");
      expect(status.defaultEngine).toBe("ts");
      expect(status.activeEngine).toBe("ts");
      expect(status.engineChannel).toBe("public");

      const switchOut: string[] = [];
      const switchCode = await runEngineCommand(["switch", "rust", "--json", "--binary", binaryPath], {
        switchDeps: { configDir: home, version: "2.105.0" },
        stdout: line => switchOut.push(line),
        stderr: () => {},
      });
      expect(switchCode).toBe(78);
      const switchPayload = JSON.parse(switchOut.join("\n"));
      expect(switchPayload.ok).toBe(false);
      expect(switchPayload.outcome).toBe("refused");
      expect(switchPayload.engineChannel).toBe("public");

      const publicSignedOut: string[] = [];
      const publicSignedCode = await runEngineSwitchCli(["switch", "rust", "--json"], {
        deps: { configDir: home, version: "2.105.0", bundle: makeSignedBundle("public", binarySha256), binaryPath },
        stdout: line => publicSignedOut.push(line),
        stderr: () => {},
      });
      expect(publicSignedCode).toBe(78);
      expect(JSON.parse(publicSignedOut.join("\n")).reason).toBe("public_build_rejects_rust");
      expect(JSON.parse(readFileSync(join(home, "config.json"), "utf8")).engine).toBeUndefined();
    } finally {
      if (prevOcx === undefined) delete process.env.OCX_ENGINE_CHANNEL;
      else process.env.OCX_ENGINE_CHANNEL = prevOcx;
      if (prevOpencodex === undefined) delete process.env.OPENCODEX_ENGINE_CHANNEL;
      else process.env.OPENCODEX_ENGINE_CHANNEL = prevOpencodex;
    }
  });

  test("internal signed bundle allows switch to rust, status inspection, rollback to ts, and recover", async () => {
    const { home, binaryPath, binarySha256 } = createHome("internal-flow");
    const bundle = makeSignedBundle("internal", binarySha256);
    const running = new Set<string>(["ts"]);
    const ops = {
      drain: async () => ({ ok: true }),
      stopEngine: async (ep: { engine: string }) => { running.delete(ep.engine); return { ok: true }; },
      startEngine: async (ep: { engine: string }) => { running.add(ep.engine); return { ok: true }; },
      probeProbation: async (ep: { engine: string }) => ({ ok: running.has(ep.engine) }),
      probeHealth: async (ep: { engine: string }) => ({ ok: running.has(ep.engine) }),
    };

    const switchOut: string[] = [];
    const switchCode = await runEngineCommand(["switch", "rust", "--json", "--build-sha", "abc1234"], {
      switchDeps: { configDir: home, version: "2.105.0", bundle, binaryPath, ops },
      stdout: line => switchOut.push(line),
      stderr: () => {},
    });
    expect(switchCode).toBe(0);
    const switchRes = JSON.parse(switchOut.join("\n"));
    expect(switchRes.ok).toBe(true);
    expect(switchRes.outcome).toBe("committed");
    expect(switchRes.engineChannel).toBe("internal");
    expect(readCredentialEngineOwner(home)?.ownerEngine).toBe("rust");

    const statusOut: string[] = [];
    const statusCode = await runEngineCommand(["status", "--json"], {
      switchDeps: { configDir: home, version: "2.105.0", bundle },
      stdout: line => statusOut.push(line),
      stderr: () => {},
    });
    expect(statusCode).toBe(0);
    const statusRes = JSON.parse(statusOut.join("\n"));
    expect(statusRes.activeEngine).toBe("rust");
    expect(statusRes.engineChannel).toBe("internal");
    expect(statusRes.credentialOwner.ownerEngine).toBe("rust");

    const authBeforeRollback = readFileSync(join(home, "auth.json"), "utf8");
    const rollbackOut: string[] = [];
    const rollbackCode = await runEngineCommand(["rollback", "--json"], {
      switchDeps: { configDir: home, version: "2.105.0", bundle, ops },
      stdout: line => rollbackOut.push(line),
      stderr: () => {},
    });
    expect(rollbackCode).toBe(0);
    const rollbackRes = JSON.parse(rollbackOut.join("\n"));
    expect(rollbackRes.ok).toBe(true);
    expect(rollbackRes.record.to.engine).toBe("ts");
    expect(readCredentialEngineOwner(home)?.ownerEngine).toBe("ts");
    expect(readFileSync(join(home, "auth.json"), "utf8")).toBe(authBeforeRollback);

    const recoverOut: string[] = [];
    const recoverCode = await runEngineCommand(["recover", "--json"], {
      switchDeps: { configDir: home, version: "2.105.0", ops },
      stdout: line => recoverOut.push(line),
      stderr: () => {},
    });
    expect(recoverCode).toBe(0);
    expect(JSON.parse(recoverOut.join("\n")).action).toBe("noop");
  });

  test("redacts planted secrets and raw home paths from JSON and error output", async () => {
    const { home, binaryPath, binarySha256 } = createHome("redact-home");
    const bundle = makeSignedBundle("internal", binarySha256);
    const plantedSecret = ["sk", "proj", "CliRedactionPlantedSecret99887766"].join("-");
    const out: string[] = [];
    const code = await runEngineSwitchCli(["switch", "rust", "--json"], {
      deps: {
        configDir: home,
        version: "2.105.0",
        bundle,
        binaryPath,
        ops: {
          drain: async () => {
            throw new Error(`drain failed at ${home} with token ${plantedSecret}`);
          },
        },
      },
      stdout: line => out.push(line),
      stderr: () => {},
    });
    expect(code).toBe(1);
    const rendered = out.join("\n");
    expect(rendered).not.toContain(plantedSecret);
    expect(rendered).not.toContain(home);
  });

  test("handles absent home in status, --json before subcommand, and refuses switch/rollback over corrupt journal", async () => {
    const missingHome = join(workspace, "does-not-exist-yet");
    const statusOut: string[] = [];
    const rc = await runEngineCommand(["--json", "status"], {
      switchDeps: { configDir: missingHome, version: "2.105.0" },
      stdout: line => statusOut.push(line),
      stderr: () => {},
    });
    expect(rc).toBe(0);
    const statusText = statusOut.join("\n");
    expect(statusText).not.toContain(missingHome);
    const parsed = JSON.parse(statusText);
    expect(parsed.defaultEngine).toBe("ts");
    expect(parsed.journal.status).toBe("absent");

    const { home } = createHome("corrupt-journal");
    mkdirSync(join(home, "update"), { recursive: true });
    writeFileSync(join(home, "update", "engine-switch.json"), "{\"schema\":1");

    const swOut: string[] = [];
    const swCode = await runEngineCommand(["switch", "ts", "--json"], {
      switchDeps: { configDir: home, version: "2.105.0" },
      stdout: line => swOut.push(line),
      stderr: () => {},
    });
    expect(swCode).toBe(78);
    expect(JSON.parse(swOut.join("\n")).reason).toBe("journal_malformed");

    const rbOut: string[] = [];
    const rbCode = await runEngineCommand(["rollback", "--json"], {
      switchDeps: { configDir: home, version: "2.105.0" },
      stdout: line => rbOut.push(line),
      stderr: () => {},
    });
    expect(rbCode).toBe(78);
    expect(JSON.parse(rbOut.join("\n")).reason).toBe("journal_malformed");
  });
});
