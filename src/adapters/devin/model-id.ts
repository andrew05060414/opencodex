const SWE_EFFORT_LANES: ReadonlyArray<readonly [family: string, lanes: readonly string[]]> = [
  ["swe-2-1", ["low", "medium", "high", "xhigh", "max"]],
  ["swe-2", ["medium", "high", "max"]],
];

const SWE_EFFORT_RANK: Record<string, number> = {
  none: 0, off: 0, minimal: 0, low: 1, medium: 2, high: 3, xhigh: 4, max: 5, ultra: 5,
};
const SWE_LANE_RANK: Record<string, number> = { low: 1, medium: 2, high: 3, xhigh: 4, max: 5 };
const SWE_DEFAULT_LANE: Record<string, string> = { "swe-2-1": "medium", "swe-2": "high" };
export const SWE_BARE_ROW_LANE: Record<string, string> = { "swe-2-1": "low" };
const SWE_FAST_SUFFIX = "lightning";

export const DEVIN_EFFORT_TOKENS = new Set([
  "low", "medium", "high", "xhigh", "max", "none", "fast", "priority", "1m",
]);

interface SweLaneId {
  family: string;
  lanes: readonly string[];
  lane?: string;
  fast: boolean;
}

export function parseSweLaneId(modelId: string): SweLaneId | undefined {
  for (const [family, lanes] of SWE_EFFORT_LANES) {
    if (modelId !== family && !modelId.startsWith(`${family}-`)) continue;
    const tokens = modelId === family ? [] : modelId.slice(family.length + 1).split("-");
    const fast = tokens[tokens.length - 1] === SWE_FAST_SUFFIX;
    if (fast) tokens.pop();
    if (tokens.length > 1 || (tokens.length === 1 && !lanes.includes(tokens[0]!))) continue;
    return { family, lanes, ...(tokens[0] ? { lane: tokens[0] } : {}), fast };
  }
  return undefined;
}

export function sweFamilyDefaultUid(modelId: string): string | undefined {
  const parsed = parseSweLaneId(modelId);
  if (!parsed || parsed.lane || parsed.fast || !SWE_BARE_ROW_LANE[parsed.family]) return undefined;
  const lane = SWE_DEFAULT_LANE[parsed.family];
  return lane ? `${parsed.family}-${lane}` : undefined;
}

export function resolveSweLaneVariant(modelId: string, reasoningEffort?: string): string | undefined {
  const parsed = parseSweLaneId(modelId);
  if (!parsed) return undefined;
  const effort = reasoningEffort?.toLowerCase();
  const callerFast = effort === "fast";
  const rank = effort && !callerFast ? SWE_EFFORT_RANK[effort] : undefined;
  const fast = parsed.fast || callerFast;
  if (rank === undefined && !fast) return undefined;
  const { family, lanes } = parsed;
  const lane = rank !== undefined
    ? lanes.find(l => SWE_LANE_RANK[l]! >= rank) ?? lanes[lanes.length - 1]!
    : parsed.lane ?? (parsed.fast ? SWE_BARE_ROW_LANE[family] : undefined) ?? SWE_DEFAULT_LANE[family] ?? lanes[0]!;
  return `${family}-${lane}${fast ? `-${SWE_FAST_SUFFIX}` : ""}`;
}

export function collapseDevinModelUid(uid: string): string {
  const parts = uid.split("-");
  while (parts.length > 1 && DEVIN_EFFORT_TOKENS.has(parts[parts.length - 1]!)) {
    parts.pop();
  }
  return parts.join("-");
}
