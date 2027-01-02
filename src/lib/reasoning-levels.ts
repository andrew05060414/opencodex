const DECLARED_REASONING_EFFORTS = new Set([
  "none",
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
  "ultra",
]);

const LEVEL_NAME = /^[a-z][a-z0-9_-]{0,31}$/;
const NOT_A_LEVEL = new Set([
  "enabled",
  "disabled",
  "on",
  "off",
  "true",
  "false",
  "auto",
  "default",
  "persistent",
]);

export function isNewReasoningLevel(effort: unknown): boolean {
  return typeof effort === "string"
    && LEVEL_NAME.test(effort)
    && !NOT_A_LEVEL.has(effort)
    && !DECLARED_REASONING_EFFORTS.has(effort);
}
