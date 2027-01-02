interface CursorJwtPayload {
  sub?: unknown;
  email?: unknown;
  exp?: unknown;
}

export function decodeCursorJwtPayload(token: string): CursorJwtPayload | undefined {
  const parts = token.split(".");
  const payload = parts[1];
  if (parts.length !== 3 || !payload) return undefined;
  try {
    return JSON.parse(Buffer.from(payload, "base64url").toString("utf-8")) as CursorJwtPayload;
  } catch {
    return undefined;
  }
}
