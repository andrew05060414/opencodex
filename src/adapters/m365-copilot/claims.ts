interface M365CopilotClaims {
  oid: string;
  tid: string;
  exp: number;
  preferred_username?: string;
  upn?: string;
}

const M365_GUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export function m365CopilotClaims(token: string): M365CopilotClaims {
  try {
    const claims = JSON.parse(Buffer.from(token.split(".")[1] ?? "", "base64url").toString("utf8"));
    if (!M365_GUID_RE.test(claims.oid) || !M365_GUID_RE.test(claims.tid) || !Number.isFinite(claims.exp)) {
      throw new Error();
    }
    return claims;
  } catch {
    throw new Error("Microsoft 365 Copilot returned an invalid work-account token");
  }
}
