import { readUnifiedUsageIndexHealth } from "../../usage/index/unified-health";
import { jsonResponse } from "../auth-cors";
import type { ManagementContext } from "./context";

export function handleUsageIndexHealthRoutes(ctx: ManagementContext): Response | null {
  if (ctx.url.pathname === "/api/storage/usage-index" && ctx.req.method === "GET") {
    try {
      return jsonResponse(readUnifiedUsageIndexHealth(), 200, ctx.req, ctx.config);
    } catch {
      return jsonResponse({ error: "usage_index_health_failed" }, 500, ctx.req, ctx.config);
    }
  }
  return null;
}
