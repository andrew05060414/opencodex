import type {
  AdapterEvent,
  OcxAssistantMessage,
  OcxContentPart,
  OcxMessage,
  OcxParsedRequest,
  OcxToolCall,
  OcxUsage,
} from "../../types";
import { SendBudgetExhaustedError } from "../../lib/upstream-retry";
import { buildNonOpenAIToolCatalogNudgeForTools } from "../tool-catalog-nudge";
import {
  CloudChatError,
  devinStatedResetWaitMs,
  streamChatEventsWithResetRetry,
  type ChatHistoryItem,
  type ToolDef,
} from "../devin/cloud-direct";
import type { CloudChatEvent, ContentPart } from "../devin/cloud-direct/chat";
import { getCachedCatalog } from "../devin/cloud-direct/catalog";
import { devinContextOverflowEvent, isDevinHistoryOverflow } from "../devin/context-overflow";
import { fitDevinImages } from "../devin/image-limits";
import { collapseDevinModelUid, resolveSweLaneVariant, sweFamilyDefaultUid } from "../devin/model-id";
import { devinAssistantReasoning, encodeDevinSignature } from "../devin/reasoning-signature";
import {
  buildDevinReturnedToolNameMap,
  devinToolChoiceInstruction,
  devinVisibleTools,
  mapDevinToolCallStart,
  mapOcxToolsToDevin,
} from "../devin/tool-catalog";
import { claimDevinTrajectory, type DevinTrajectoryClaim } from "../devin/trajectory";
import { sanitizeSidecarText } from "./protocol";
import type { SidecarTurnInput } from "./guards";

const CALLER_EFFORT_VALUES = new Set(["low", "medium", "high", "xhigh", "max", "none", "1m", "max-1m", "none-1m", "fast"]);
const MAX_REMOTE_IMAGE_URL_CHARS = 8_192;

function toOcxUsage(event: Extract<CloudChatEvent, { kind: "usage" }>): OcxUsage {
  const total = event.totalTokens ?? ((event.promptTokens ?? 0) + (event.completionTokens ?? 0));
  return {
    inputTokens: event.promptTokens ?? 0,
    outputTokens: event.completionTokens ?? 0,
    ...(total > 0 ? { totalTokens: total } : {}),
    ...(event.cachedInputTokens !== undefined ? { cachedInputTokens: event.cachedInputTokens } : {}),
    ...(event.cacheCreationInputTokens !== undefined ? { cacheCreationInputTokens: event.cacheCreationInputTokens } : {}),
    ...(event.reasoningTokens !== undefined ? { reasoningOutputTokens: event.reasoningTokens } : {}),
  };
}

function mergeUsage(previous: OcxUsage, next: OcxUsage): OcxUsage {
  const merged: OcxUsage = { ...previous, ...next };
  for (const key of ["inputTokens", "outputTokens", "cachedInputTokens", "cacheReadInputTokens", "cacheCreationInputTokens", "reasoningOutputTokens"] as const) {
    const a = previous[key];
    const b = next[key];
    if (typeof a === "number" && typeof b === "number") merged[key] = Math.max(a, b);
    else if (typeof a === "number" && b === undefined) merged[key] = a;
  }
  const total = (merged.inputTokens ?? 0) + (merged.outputTokens ?? 0);
  if (total > 0) merged.totalTokens = total;
  return merged;
}

function mapContent(content: string | OcxContentPart[] | undefined): string | ContentPart[] {
  if (typeof content === "string" || !Array.isArray(content)) return content ?? "";
  const out: ContentPart[] = [];
  for (const part of content) {
    if (part.type === "text" && part.text) out.push({ type: "text", text: part.text });
    else if (part.type === "document") out.push({ type: "text", text: part.text });
    else if (part.type === "image") {
      const m = part.imageUrl.match(/^data:([^;]+);base64,(.+)$/);
      if (m) out.push({ type: "image", mimeType: m[1]!, base64Data: m[2]! });
      else {
        const safeUrl = part.imageUrl.length <= MAX_REMOTE_IMAGE_URL_CHARS && part.imageUrl.startsWith("https://")
          ? part.imageUrl
          : undefined;
        out.push({ type: "text", text: safeUrl ? `[image url: ${safeUrl}]` : "[image omitted: unsupported or oversized URL]" });
      }
    }
  }
  return out;
}

function mapSingleMessage(message: OcxMessage, modelId: string): ChatHistoryItem | undefined {
  if (message.role === "user" || message.role === "developer") {
    const content = mapContent(message.content);
    if (typeof content === "string" ? !content.trim() : content.length === 0) return undefined;
    return { role: message.role === "developer" ? "system" : "user", content };
  }
  if (message.role === "assistant") {
    const assistant = message as OcxAssistantMessage;
    const toolCalls = assistant.content
      .filter((part): part is OcxToolCall => part.type === "toolCall")
      .map(part => ({ id: part.id, name: part.name, arguments: JSON.stringify(part.arguments ?? {}) }));
    const text = assistant.content.map(part => (part.type === "text" ? part.text : "")).filter(Boolean).join("\n");
    const reasoning = devinAssistantReasoning(assistant, modelId, false);
    if (!text && toolCalls.length === 0 && !reasoning.thinking && !reasoning.signature) return undefined;
    return { role: "assistant", content: text || "", ...(toolCalls.length > 0 ? { tool_calls: toolCalls } : {}), ...reasoning };
  }
  if (message.role === "toolResult") {
    const wireContent = mapContent(message.content);
    const toolContent = message.isError
      ? (typeof wireContent === "string" ? `ERROR: ${wireContent}` : [{ type: "text", text: "ERROR:" } as ContentPart, ...wireContent])
      : wireContent;
    return { role: "tool", content: toolContent, tool_call_id: message.toolCallId, ...(message.isError ? { is_error: true } : {}) };
  }
  return undefined;
}

function mapMessages(parsed: OcxParsedRequest): ChatHistoryItem[] {
  const items: ChatHistoryItem[] = [];
  const nudge = buildNonOpenAIToolCatalogNudgeForTools(parsed.context.tools, parsed.options.toolChoice, tool => tool.name);
  const systemPrompt = parsed.context.systemPrompt?.filter(line => line.trim().length > 0).join("\n");
  const system = [systemPrompt, nudge, devinToolChoiceInstruction(parsed)]
    .filter((part): part is string => typeof part === "string" && part.length > 0)
    .join("\n\n");
  if (system) items.push({ role: "system", content: system });
  for (const message of parsed.context.messages) {
    const mapped = mapSingleMessage(message, parsed.modelId);
    if (mapped) items.push(mapped);
  }
  return items;
}

function resolveModelUid(rawModelId: string, reasoningEffort?: string): string {
  const modelId = rawModelId.replace(/\./g, "-");
  const sweLane = resolveSweLaneVariant(modelId, reasoningEffort);
  if (sweLane) return sweLane;
  if (collapseDevinModelUid(modelId) !== modelId) return modelId;
  const familyDefault = sweFamilyDefaultUid(modelId);
  if (familyDefault) return familyDefault;
  const effort = reasoningEffort && CALLER_EFFORT_VALUES.has(reasoningEffort) ? reasoningEffort : "medium";
  return `${modelId}-${effort}`;
}

interface DevinStreamState {
  openToolId?: string;
  usage?: OcxUsage;
  stopReason?: string;
  producedOutput: boolean;
}

function closeOpenTool(state: DevinStreamState, emit: (event: AdapterEvent) => void): void {
  if (!state.openToolId) return;
  emit({ type: "tool_call_end" });
  state.openToolId = undefined;
}

function forwardDevinStreamEvent(
  event: CloudChatEvent,
  state: DevinStreamState,
  returnedToolNames: ReturnType<typeof buildDevinReturnedToolNameMap>,
  toolChoice: OcxParsedRequest["options"]["toolChoice"],
  emit: (event: AdapterEvent) => void,
): boolean {
  if (event.kind === "text" || event.kind === "reasoning" || event.kind === "tool_call_start") {
    state.producedOutput = true;
  }
  switch (event.kind) {
    case "text":
      closeOpenTool(state, emit);
      if (event.text) emit({ type: "text_delta", text: event.text });
      return true;
    case "reasoning":
      if (event.text) emit({ type: "thinking_delta", thinking: event.text });
      return true;
    case "reasoning_signature":
      emit({ type: "thinking_signature", signature: encodeDevinSignature(event.signature, event.signatureType), afterOutput: true });
      return true;
    case "tool_call_start": {
      closeOpenTool(state, emit);
      const mapped = mapDevinToolCallStart(event.id, event.name, returnedToolNames, toolChoice);
      if (mapped.type === "error") {
        emit({ ...mapped, ...(state.usage ? { usage: state.usage } : {}) });
        return false;
      }
      state.openToolId = event.id;
      emit(mapped);
      return true;
    }
    case "tool_call_args":
      if (event.argsDelta) emit({ type: "tool_call_delta", arguments: event.argsDelta });
      return true;
    case "finish":
      closeOpenTool(state, emit);
      state.stopReason = event.reason === "length" ? "max_tokens" : event.reason === "stop" ? undefined : event.reason;
      return true;
    case "usage": {
      const next = toOcxUsage(event);
      state.usage = state.usage ? mergeUsage(state.usage, next) : next;
      return true;
    }
  }
}

export async function runDevinSidecarTurn(
  input: SidecarTurnInput,
  signal: AbortSignal,
): Promise<{ events: AdapterEvent[] }> {
  const events: AdapterEvent[] = [];
  const emit = (event: AdapterEvent) => {
    events.push(event.type === "error" ? { ...event, message: sanitizeSidecarText(event.message) } : event);
  };
  if (signal.aborted) {
    emit({ type: "error", message: "client closed request", status: 499, retryable: false });
    return { events };
  }
  const apiKey = input.provider.apiKey?.trim();
  if (!apiKey) {
    emit({ type: "error", message: "Devin sidecar requires a short-lived API key per call", status: 401, retryable: false });
    return { events };
  }
  const host = input.apiServerUrl!;
  const rawModelId = input.parsed.modelId.slice(input.parsed.modelId.lastIndexOf("/") + 1);
  const catalog = await getCachedCatalog(apiKey, host, signal);
  const modelUid = resolveModelUid(rawModelId, input.parsed.options.reasoning);
  const visibleTools = devinVisibleTools(input.parsed);
  const returnedToolNames = buildDevinReturnedToolNameMap(visibleTools);
  const state: DevinStreamState = { producedOutput: false };
  let messages: ChatHistoryItem[] = [];
  let tools: ToolDef[] | undefined;
  let trajectory: DevinTrajectoryClaim | undefined;

  try {
    trajectory = claimDevinTrajectory(apiKey, host, input.parsed, input.headers);
    const fitted = await fitDevinImages(input.parsed, signal);
    messages = mapMessages(fitted);
    tools = mapOcxToolsToDevin(visibleTools);
    const stream = streamChatEventsWithResetRetry({
      apiKey,
      apiServerUrl: host,
      modelUid,
      catalog,
      messages,
      tools,
      cascadeId: trajectory.cascadeId,
      trajectoryId: trajectory.trajectoryId,
      completionOpts: {
        ...(input.parsed.options.maxOutputTokens !== undefined ? { maxOutputTokens: input.parsed.options.maxOutputTokens } : {}),
        ...(typeof input.parsed.options.temperature === "number" ? { temperature: input.parsed.options.temperature } : {}),
        ...(typeof input.parsed.options.topP === "number" ? { topP: input.parsed.options.topP } : {}),
      },
      signal,
    }, { maxWaitMs: devinStatedResetWaitMs() });

    for await (const event of stream) {
      if (signal.aborted) {
        closeOpenTool(state, emit);
        emit({ type: "error", message: "client closed request", status: 499, retryable: false, ...(state.usage ? { usage: state.usage } : {}) });
        return { events };
      }
      if (!forwardDevinStreamEvent(event, state, returnedToolNames, input.parsed.options.toolChoice, emit)) {
        return { events };
      }
    }
    closeOpenTool(state, emit);
    emit({ type: "done", ...(state.usage ? { usage: state.usage } : {}), ...(state.stopReason ? { stopReason: state.stopReason } : {}) });
  } catch (error) {
    closeOpenTool(state, emit);
    if (signal.aborted) {
      emit({ type: "error", message: "client closed request", status: 499, retryable: false, ...(state.usage ? { usage: state.usage } : {}) });
      return { events };
    }
    if (error instanceof SendBudgetExhaustedError) throw error;
    if (error instanceof CloudChatError && isDevinHistoryOverflow({
      code: error.code,
      producedOutput: state.producedOutput,
      contextWindow: catalog?.byUid.get(modelUid)?.contextWindow ?? input.provider.contextWindow,
      messages,
      tools,
    })) {
      emit({ ...devinContextOverflowEvent(), ...(state.usage ? { usage: state.usage } : {}) });
      return { events };
    }
    const status = error instanceof CloudChatError ? error.status : undefined;
    emit({
      type: "error",
      message: error instanceof Error ? error.message : String(error),
      ...(status !== undefined ? { status } : {}),
      ...(error instanceof CloudChatError && error.code ? { code: error.code } : {}),
      ...(state.usage ? { usage: state.usage } : {}),
    });
  } finally {
    trajectory?.release();
  }
  return { events };
}
