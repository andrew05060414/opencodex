export type RotationClass = "preserve-if-absent" | "mandatory-rotate" | "dual-call" | "shared-token";

export interface IdpRefreshEvent {
  provider: string;
  rotationClass: RotationClass;
  submittedToken: string;
  issuedRefreshToken: string | null;
  revoked: boolean;
}

export interface IdpUpstreamEvent {
  turnId: string;
  provider: string;
  accountId: string;
  engine: string;
}

export interface IdpRedemptionEvent {
  operationId: string;
  provider: string;
  accountId: string;
  costUnits: number;
  duplicate: boolean;
}

export interface FakeOAuthIdpMetrics {
  reusedRefreshTokens: string[];
  revokedAccounts: string[];
  duplicateUpstreamSends: string[];
  duplicateRedemptions: string[];
  totalRedemptionSpend: number;
  refreshLog: IdpRefreshEvent[];
  upstreamLog: IdpUpstreamEvent[];
  redemptionLog: IdpRedemptionEvent[];
  copilotExchangeCount: number;
}

export interface FakeOAuthIdpOptions {
  preserveOmitRefresh?: boolean;
  nousOmitRefresh?: boolean;
}

export interface FakeOAuthIdpHandle {
  readonly url: string;
  readonly port: number;
  metrics(): FakeOAuthIdpMetrics;
  setOptions(next: Partial<FakeOAuthIdpOptions>): void;
  stop(): Promise<void>;
}

function makeJwt(claims: Record<string, unknown>): string {
  const encode = (obj: unknown) => Buffer.from(JSON.stringify(obj)).toString("base64url");
  return `${encode({ alg: "none", typ: "JWT" })}.${encode(claims)}.sig`;
}

async function readTokenField(req: Request): Promise<Record<string, string>> {
  const ct = req.headers.get("content-type") ?? "";
  const text = await req.text();
  if (ct.includes("application/json")) {
    const parsed = JSON.parse(text) as Record<string, unknown>;
    const out: Record<string, string> = {};
    for (const [k, v] of Object.entries(parsed)) {
      if (typeof v === "string") out[k] = v;
    }
    return out;
  }
  const params = new URLSearchParams(text);
  const out: Record<string, string> = {};
  for (const [k, v] of params.entries()) out[k] = v;
  return out;
}

export function startFakeOAuthIdp(initialOptions: FakeOAuthIdpOptions = {}): FakeOAuthIdpHandle {
  const options: FakeOAuthIdpOptions = { ...initialOptions };
  const consumedSingleUseTokens = new Set<string>();
  const revokedAccounts = new Set<string>();
  const reusedRefreshTokens: string[] = [];
  const validGithubAccessTokens = new Map<string, string>();
  const refreshLog: IdpRefreshEvent[] = [];
  const upstreamLog: IdpUpstreamEvent[] = [];
  const seenUpstreamTurns = new Set<string>();
  const duplicateUpstreamSends: string[] = [];
  const redemptionLog: IdpRedemptionEvent[] = [];
  const seenRedemptions = new Set<string>();
  const duplicateRedemptions: string[] = [];
  let totalRedemptionSpend = 0;
  let copilotExchangeCount = 0;
  let seq = 0;

  function consumeSingleUse(provider: string, accountKey: string, token: string): boolean {
    if (revokedAccounts.has(accountKey)) {
      reusedRefreshTokens.push(`${provider}:${token}`);
      return false;
    }
    if (consumedSingleUseTokens.has(`${provider}:${token}`)) {
      revokedAccounts.add(accountKey);
      reusedRefreshTokens.push(`${provider}:${token}`);
      return false;
    }
    consumedSingleUseTokens.add(`${provider}:${token}`);
    return true;
  }

  function handlePreserve(body: Record<string, string>): Response {
    const rt = body.refresh_token ?? "";
    const accountKey = `anthropic:${body.account_id ?? "acct-anthropic-1"}`;
    if (!rt) return Response.json({ error: "invalid_request" }, { status: 400 });
    if (revokedAccounts.has(accountKey)) {
      reusedRefreshTokens.push(`anthropic:${rt}`);
      return Response.json({ error: "invalid_grant", error_description: "account_revoked" }, { status: 400 });
    }
    seq += 1;
    if (options.preserveOmitRefresh) {
      refreshLog.push({
        provider: "anthropic",
        rotationClass: "preserve-if-absent",
        submittedToken: rt,
        issuedRefreshToken: null,
        revoked: false,
      });
      return Response.json({
        access_token: `anth-at-${seq}`,
        expires_in: 3600,
        token_type: "Bearer",
      });
    }
    if (!consumeSingleUse("anthropic", accountKey, rt)) {
      refreshLog.push({
        provider: "anthropic",
        rotationClass: "preserve-if-absent",
        submittedToken: rt,
        issuedRefreshToken: null,
        revoked: true,
      });
      return Response.json({ error: "invalid_grant", error_description: "refresh_token_reused" }, { status: 400 });
    }
    const nextRt = `anth-rt-${seq}`;
    refreshLog.push({
      provider: "anthropic",
      rotationClass: "preserve-if-absent",
      submittedToken: rt,
      issuedRefreshToken: nextRt,
      revoked: false,
    });
    return Response.json({
      access_token: `anth-at-${seq}`,
      refresh_token: nextRt,
      expires_in: 3600,
      token_type: "Bearer",
    });
  }

  function handleNous(req: Request): Response {
    const rt = req.headers.get("x-nous-refresh-token") ?? "";
    const accountKey = "nous:acct-nous-1";
    if (!rt) return Response.json({ error: "invalid_request" }, { status: 400 });
    if (!consumeSingleUse("nous", accountKey, rt)) {
      refreshLog.push({
        provider: "nous",
        rotationClass: "mandatory-rotate",
        submittedToken: rt,
        issuedRefreshToken: null,
        revoked: true,
      });
      return Response.json({ error: "refresh_token_reused" }, { status: 400 });
    }
    seq += 1;
    const nextRt = options.nousOmitRefresh ? null : `nous-rt-${seq}`;
    refreshLog.push({
      provider: "nous",
      rotationClass: "mandatory-rotate",
      submittedToken: rt,
      issuedRefreshToken: nextRt,
      revoked: false,
    });
    const payload: Record<string, unknown> = {
      access_token: makeJwt({ sub: "acct-nous-1", exp: Math.floor(Date.now() / 1000) + 3600, seq }),
      expires_in: 3600,
      scope: "inference:invoke",
      token_type: "Bearer",
    };
    if (nextRt !== null) payload.refresh_token = nextRt;
    return Response.json(payload);
  }

  function handleGithubRefresh(body: Record<string, string>): Response {
    const rt = body.refresh_token ?? "";
    const accountKey = "github-copilot:acct-gh-1";
    if (!rt) return Response.json({ error: "invalid_request" }, { status: 400 });
    if (!consumeSingleUse("github-copilot", accountKey, rt)) {
      refreshLog.push({
        provider: "github-copilot",
        rotationClass: "dual-call",
        submittedToken: rt,
        issuedRefreshToken: null,
        revoked: true,
      });
      return Response.json({ error: "invalid_grant", error_description: "refresh_token_reused" }, { status: 400 });
    }
    seq += 1;
    const nextRt = `ghr_${seq}`;
    const nextGhu = `ghu_${seq}`;
    validGithubAccessTokens.set(nextGhu, accountKey);
    refreshLog.push({
      provider: "github-copilot",
      rotationClass: "dual-call",
      submittedToken: rt,
      issuedRefreshToken: nextRt,
      revoked: false,
    });
    return Response.json({
      access_token: nextGhu,
      refresh_token: nextRt,
      expires_in: 28800,
      token_type: "bearer",
    });
  }

  function handleCopilotTokenExchange(req: Request): Response {
    const auth = req.headers.get("authorization") ?? "";
    const ghu = auth.replace(/^(?:token|Bearer)\s+/i, "").trim();
    const accountKey = validGithubAccessTokens.get(ghu);
    if (!accountKey || revokedAccounts.has(accountKey)) {
      return Response.json({ error: "unauthorized" }, { status: 401 });
    }
    copilotExchangeCount += 1;
    seq += 1;
    return Response.json({
      token: `cop-sess-${seq}`,
      expires_at: Math.floor(Date.now() / 1000) + 1800,
      refresh_in: 1500,
    });
  }

  function handleSharedToken(provider: "kimi" | "openai", body: Record<string, string>): Response {
    const rt = body.refresh_token ?? "";
    const accountKey = `${provider}:shared-1`;
    if (!rt) return Response.json({ error: "invalid_request" }, { status: 400 });
    if (!consumeSingleUse(provider, accountKey, rt)) {
      refreshLog.push({
        provider,
        rotationClass: "shared-token",
        submittedToken: rt,
        issuedRefreshToken: null,
        revoked: true,
      });
      return Response.json({ error: "invalid_grant", error_description: "refresh_token_reused" }, { status: 400 });
    }
    seq += 1;
    const prefix = provider === "kimi" ? "kimi" : "codex";
    const nextRt = `${prefix}-rt-${seq}`;
    const accessToken = provider === "openai"
      ? makeJwt({
          exp: Math.floor(Date.now() / 1000) + 3600,
          sub: "user-codex-1",
          jti: `codex-at-${seq}`,
          "https://api.openai.com/auth": { chatgpt_account_id: "org-codex-1" },
        })
      : makeJwt({ exp: Math.floor(Date.now() / 1000) + 3600, user_id: "kimi-user-1", seq });
    refreshLog.push({
      provider,
      rotationClass: "shared-token",
      submittedToken: rt,
      issuedRefreshToken: nextRt,
      revoked: false,
    });
    return Response.json({
      access_token: accessToken,
      refresh_token: nextRt,
      expires_in: 3600,
      token_type: "Bearer",
    });
  }

  async function handleUpstream(req: Request): Promise<Response> {
    const body = (await req.json()) as { turnId: string; provider: string; accountId: string; engine: string };
    if (seenUpstreamTurns.has(body.turnId)) {
      duplicateUpstreamSends.push(body.turnId);
    }
    seenUpstreamTurns.add(body.turnId);
    upstreamLog.push({
      turnId: body.turnId,
      provider: body.provider,
      accountId: body.accountId,
      engine: body.engine,
    });
    return Response.json({
      id: `resp_${body.turnId}`,
      status: "completed",
      accountId: body.accountId,
      engine: body.engine,
    });
  }

  async function handlePaidRedeem(req: Request): Promise<Response> {
    const body = (await req.json()) as {
      operationId: string;
      provider: string;
      accountId: string;
      costUnits: number;
    };
    const duplicate = seenRedemptions.has(body.operationId);
    if (duplicate) duplicateRedemptions.push(body.operationId);
    seenRedemptions.add(body.operationId);
    totalRedemptionSpend += body.costUnits;
    redemptionLog.push({
      operationId: body.operationId,
      provider: body.provider,
      accountId: body.accountId,
      costUnits: body.costUnits,
      duplicate,
    });
    return Response.json({
      ok: true,
      code: duplicate ? "already_redeemed" : "reset",
      operationId: body.operationId,
      chargedUnits: body.costUnits,
    });
  }

  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    idleTimeout: 0,
    async fetch(req): Promise<Response> {
      const path = new URL(req.url).pathname;
      if (path === "/oauth/preserve/token") return handlePreserve(await readTokenField(req));
      if (path === "/oauth/nous/token") return handleNous(req);
      if (path === "/oauth/github/access_token") return handleGithubRefresh(await readTokenField(req));
      if (path === "/copilot_internal/v2/token") return handleCopilotTokenExchange(req);
      if (path === "/oauth/kimi/token") return handleSharedToken("kimi", await readTokenField(req));
      if (path === "/oauth/openai/token") return handleSharedToken("openai", await readTokenField(req));
      if (path === "/upstream/responses") return await handleUpstream(req);
      if (path === "/paid/redeem") return await handlePaidRedeem(req);
      return Response.json({ error: "not_found", path }, { status: 404 });
    },
  });

  return {
    url: `http://127.0.0.1:${server.port}`,
    port: server.port!,
    metrics(): FakeOAuthIdpMetrics {
      return {
        reusedRefreshTokens: [...reusedRefreshTokens],
        revokedAccounts: [...revokedAccounts],
        duplicateUpstreamSends: [...duplicateUpstreamSends],
        duplicateRedemptions: [...duplicateRedemptions],
        totalRedemptionSpend,
        refreshLog: [...refreshLog],
        upstreamLog: [...upstreamLog],
        redemptionLog: [...redemptionLog],
        copilotExchangeCount,
      };
    },
    setOptions(next: Partial<FakeOAuthIdpOptions>): void {
      Object.assign(options, next);
    },
    async stop(): Promise<void> {
      await server.stop(true);
    },
  };
}
