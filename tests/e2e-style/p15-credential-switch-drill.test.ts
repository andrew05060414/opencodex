import { describe, expect, test } from "bun:test";
import {
  evaluateSection13Criteria,
  runSwitchDrill,
  type CrashStep,
  type UnresolvedPaidLedger,
} from "../../native/ocx-e2e/cases/switch/p15_pool_credentials/drill";
import { startFakeOAuthIdp } from "../../native/ocx-e2e/cases/switch/p15_pool_credentials/idp";

describe("P15-50 §13 credential and pool switch drill", () => {
  test("full-load TS -> Rust -> TS round-trip satisfies all 8 §13 pass criteria", async () => {
    const report = await runSwitchDrill({ crashStep: "none" });
    expect(report.refused).toBe(false);
    expect(report.passed, report.failures.join("\n")).toBe(true);
    expect(report.criteria).toEqual({
      zeroRelogins: true,
      zeroReusedRefreshTokens: true,
      zeroDuplicateUpstreamSends: true,
      affinityAndCooldownContinuity: true,
      zeroResidualChildProcesses: true,
      unknownFieldsPreserved: true,
      zeroDoubleRedemptionsAndSpendMatch: true,
      monotonicWriterEpoch: true,
    });
    expect(report.epochHistory).toEqual([1, 2, 3]);
    expect(report.sharedCodexTokenMatchedAfterRollback).toBe(true);
    expect(report.idpMetrics.refreshLog.some(e => e.rotationClass === "preserve-if-absent")).toBe(true);
    expect(report.idpMetrics.refreshLog.some(e => e.rotationClass === "mandatory-rotate")).toBe(true);
    expect(report.idpMetrics.refreshLog.some(e => e.rotationClass === "dual-call")).toBe(true);
    expect(report.idpMetrics.refreshLog.some(e => e.rotationClass === "shared-token")).toBe(true);
    expect(report.idpMetrics.copilotExchangeCount).toBeGreaterThanOrEqual(3);
    expect(report.spendLedgerTotal).toBe(5);
    expect(report.idpMetrics.totalRedemptionSpend).toBe(5);
  });

  test("refuses engine switch when any unresolved paid redemption operation exists", async () => {
    const ledgers: Array<{ kind: UnresolvedPaidLedger; expectedLedger: string }> = [
      { kind: "codex-reset-credit", expectedLedger: "codex-reset-credit" },
      { kind: "anthropic-reset-grant", expectedLedger: "anthropic-reset-grant" },
      { kind: "anthropic2-reset-grant", expectedLedger: "anthropic-reset-grant" },
      { kind: "grok-reset-coupon", expectedLedger: "grok-reset-coupon" },
      { kind: "grok-v1-redeem-failed", expectedLedger: "grok-reset-coupon" },
      { kind: "corrupt-ledger", expectedLedger: "anthropic-reset-grant" },
    ];
    for (const { kind, expectedLedger } of ledgers) {
      const report = await runSwitchDrill({ unresolvedPaidLedger: kind });
      expect(report.refused).toBe(true);
      expect(report.refusedReason).toBe("unresolved_paid_operation");
      expect(report.unresolvedOps.length).toBe(1);
      expect(report.unresolvedOps[0]!.ledger).toBe(expectedLedger);
      expect(report.epochHistory).toEqual([1]);
      expect(report.residualPids).toEqual([]);
      expect(report.idpMetrics.duplicateRedemptions).toEqual([]);
      expect(report.idpMetrics.reusedRefreshTokens).toEqual([]);
    }
  });

  test("crash injection at step 2 (before drain) reaps orphaned ACP child and completes TS -> Rust -> TS cleanly", async () => {
    const report = await runSwitchDrill({ crashStep: "step2-before-drain" });
    expect(report.passed, report.failures.join("\n")).toBe(true);
    expect(report.orphanReaped).toBe(true);
    expect(report.residualPids).toEqual([]);
    expect(report.spawnedPids.length).toBeGreaterThanOrEqual(4);
    expect(report.idpMetrics.reusedRefreshTokens).toEqual([]);
    expect(report.idpMetrics.duplicateUpstreamSends).toEqual([]);
  });

  test("crash injection at step 3 (during WAL recovery) never replays a dispatched refresh token", async () => {
    const report = await runSwitchDrill({ crashStep: "step3-during-wal-recovery" });
    expect(report.passed, report.failures.join("\n")).toBe(true);
    expect(report.retiredGrantBlockedReplay).toBe(true);
    expect(report.idpMetrics.refreshLog.filter(e => e.provider === "kimi")).toHaveLength(1);
    expect(report.idpMetrics.reusedRefreshTokens).toEqual([]);
    expect(report.idpMetrics.revokedAccounts).toEqual([]);
    expect(report.residualPids).toEqual([]);
  });

  test("crash injection at step 4a (after rotated WAL abort) completes dual-call without re-sending old refresh token", async () => {
    const report = await runSwitchDrill({ crashStep: "step4a-after-rotated-wal" });
    expect(report.passed, report.failures.join("\n")).toBe(true);
    expect(report.idpMetrics.reusedRefreshTokens).toEqual([]);
    expect(report.idpMetrics.revokedAccounts).toEqual([]);
    expect(report.criteria.unknownFieldsPreserved).toBe(true);
    expect(report.idpMetrics.copilotExchangeCount).toBeGreaterThanOrEqual(2);
  });

  test("crash injection at step 4b (after epoch bump before candidate start) fences stale TS writer cleanly", async () => {
    const report = await runSwitchDrill({ crashStep: "step4b-after-epoch-bump" });
    expect(report.passed, report.failures.join("\n")).toBe(true);
    expect(report.staleWriterBlocked).toBe(true);
    expect(report.epochHistory).toEqual([1, 2, 3, 4]);
    expect(report.residualPids).toEqual([]);
  });

  test("crash injection at step 5 (after candidate refresh back to TS) preserves rotated tokens, affinity, cooldowns, and unknown fields", async () => {
    const report = await runSwitchDrill({ crashStep: "step5-after-candidate-refresh" });
    expect(report.passed, report.failures.join("\n")).toBe(true);
    expect(report.sharedCodexTokenMatchedAfterRollback).toBe(true);
    expect(report.criteria.unknownFieldsPreserved).toBe(true);
    expect(report.criteria.affinityAndCooldownContinuity).toBe(true);
    expect(report.idpMetrics.reusedRefreshTokens).toEqual([]);
    expect(report.idpMetrics.revokedAccounts).toEqual([]);
  });

  test("negative oracle proof: fake OAuth IdP permanently revokes reused refresh tokens and §13 verifier catches violations", async () => {
    const idp = startFakeOAuthIdp({ preserveOmitRefresh: false });
    try {
      const first = await fetch(`${idp.url}/oauth/nous/token`, {
        method: "POST",
        headers: { "content-type": "application/json", "x-nous-refresh-token": "nous-rt-single" },
        body: JSON.stringify({ grant_type: "refresh_token" }),
      });
      expect(first.status).toBe(200);
      const firstBody = (await first.json()) as { refresh_token: string };
      expect(firstBody.refresh_token).toMatch(/^nous-rt-/);

      const replay = await fetch(`${idp.url}/oauth/nous/token`, {
        method: "POST",
        headers: { "content-type": "application/json", "x-nous-refresh-token": "nous-rt-single" },
        body: JSON.stringify({ grant_type: "refresh_token" }),
      });
      expect(replay.status).toBe(400);

      const afterRevoke = await fetch(`${idp.url}/oauth/nous/token`, {
        method: "POST",
        headers: { "content-type": "application/json", "x-nous-refresh-token": firstBody.refresh_token },
        body: JSON.stringify({ grant_type: "refresh_token" }),
      });
      expect(afterRevoke.status).toBe(400);

      const metrics = idp.metrics();
      expect(metrics.revokedAccounts).toContain("nous:acct-nous-1");
      expect(metrics.reusedRefreshTokens.length).toBeGreaterThanOrEqual(1);

      const failed = evaluateSection13Criteria({
        refused: false,
        refusedReason: null,
        unresolvedOps: [],
        epochHistory: [1, 2, 1],
        staleWriterBlocked: false,
        orphanReaped: false,
        retiredGrantBlockedReplay: false,
        sharedCodexTokenMatchedAfterRollback: false,
        cooldownRespectedByRust: false,
        cooldownRespectedByTsAfterRollback: true,
        affinityPreservedByRust: true,
        affinityPreservedByTsAfterRollback: true,
        spawnedPids: [101],
        residualPids: [101],
        reloginAccounts: ["nous:acct-nous-1"],
        unknownFieldsBefore: { a: 1 },
        unknownFieldsAfter: { a: 2 },
        spendLedgerTotal: 5,
        idpMetrics: {
          ...metrics,
          duplicateUpstreamSends: ["turn-dup"],
          duplicateRedemptions: ["op-dup"],
          totalRedemptionSpend: 10,
        },
      });
      expect(failed.passed).toBe(false);
      expect(failed.failures.length).toBe(8);
    } finally {
      await idp.stop();
    }

    const steps: CrashStep[] = ["none"];
    expect(steps).toHaveLength(1);
  });
});
