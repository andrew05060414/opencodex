import { estimateTokens } from "../../lib/token-estimate";
import { createTranslatorBudget } from "../../lib/translator-budget";
import { M365_COPILOT_BASE_URL } from "../../providers/m365-copilot-models";
import {
  namespacedToolName,
  type AdapterEvent,
  type OcxAssistantContentPart,
  type OcxAssistantMessage,
  type OcxContentPart,
  type OcxMessage,
  type OcxParsedRequest,
  type OcxTool,
  type OcxToolCall,
} from "../../types";
import { m365CopilotClaims } from "../m365-copilot/claims";
import { defaultFramingForModel } from "../m365-copilot/fenced";
import { m365ImageUrls, uploadM365Images } from "../m365-copilot/images";
import { formatMessages, parseToolAnswer, type Message, type ToolChoice, type ToolDef } from "../m365-copilot/tools";
import {
  createM365Conversation,
  M365CopilotTurnError,
  runM365CopilotTurn,
} from "../m365-copilot/transport";
import { sanitizeSidecarText } from "./protocol";
import type { SidecarTurnInput } from "./guards";

const MAX_M365_PROMPT_BYTES = 16 * 1024 * 1024;

function textFromContent(content: string | readonly (OcxContentPart | OcxAssistantContentPart)[] | undefined): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .map(part => (part.type === "text" || part.type === "document" ? part.text : ""))
    .filter(Boolean)
    .join("\n");
}

function lowerMessages(parsed: OcxParsedRequest): Message[] {
  const out: Message[] = [];
  const system = parsed.context.systemPrompt?.filter(line => line.trim().length > 0).join("\n");
  if (system) out.push({ role: "system", content: system });
  for (const message of parsed.context.messages as readonly OcxMessage[]) {
    if (message.role === "user" || message.role === "developer") {
      out.push({ role: message.role === "developer" ? "system" : "user", content: textFromContent(message.content) });
    } else if (message.role === "assistant") {
      const assistant = message as OcxAssistantMessage;
      const text = textFromContent(assistant.content);
      const calls = assistant.content
        .filter((part): part is OcxToolCall => part.type === "toolCall")
        .map(part => ({
          id: part.id,
          function: { name: namespacedToolName(part.namespace, part.name), arguments: JSON.stringify(part.arguments ?? {}) },
        }));
      out.push({ role: "assistant", content: text, ...(calls.length > 0 ? { tool_calls: calls } : {}) });
    } else if (message.role === "toolResult") {
      out.push({ role: "tool", tool_call_id: message.toolCallId, content: textFromContent(message.content) });
    }
  }
  return out;
}

function lowerTools(tools: readonly OcxTool[] | undefined): ToolDef[] | undefined {
  if (!tools?.length) return undefined;
  return tools.map(tool => ({
    type: "function",
    function: {
      name: namespacedToolName(tool.namespace, tool.name),
      ...(tool.description ? { description: tool.description } : {}),
      ...(tool.parameters ? { parameters: tool.parameters as ToolDef["function"]["parameters"] } : {}),
    },
  }));
}

function lowerToolChoice(choice: OcxParsedRequest["options"]["toolChoice"]): ToolChoice {
  if (choice === undefined || choice === "auto" || choice === "none" || choice === "required") return choice;
  if (typeof choice === "object" && choice !== null && "type" in choice && choice.type === "function" && "name" in choice) {
    return { type: "function", function: { name: String(choice.name) } };
  }
  return "auto";
}

export async function runM365SidecarTurn(
  input: SidecarTurnInput,
  signal: AbortSignal,
): Promise<{ events: AdapterEvent[] }> {
  const events: AdapterEvent[] = [];
  const emit = (event: AdapterEvent) => {
    events.push(event.type === "error" ? { ...event, message: sanitizeSidecarText(event.message) } : event);
  };
  const baseUrl = (input.provider.baseUrl || M365_COPILOT_BASE_URL).replace(/\/$/, "");
  if (baseUrl !== M365_COPILOT_BASE_URL) {
    emit(new M365CopilotTurnError("Microsoft 365 Copilot requires its fixed Microsoft endpoint", 400).event());
    return { events };
  }
  const token = input.provider.apiKey?.trim();
  if (!token) {
    emit(new M365CopilotTurnError("Sign in to Microsoft 365 Copilot first", 401).event());
    return { events };
  }
  try {
    m365CopilotClaims(token);
  } catch {
    emit(new M365CopilotTurnError("Microsoft 365 Copilot returned an invalid work-account token", 401).event());
    return { events };
  }

  const messages = lowerMessages(input.parsed);
  if (messages.length === 0) {
    emit(new M365CopilotTurnError("Microsoft 365 Copilot request has no messages", 400).event());
    return { events };
  }
  const tools = lowerTools(input.parsed.context.tools);
  const toolChoice = lowerToolChoice(input.parsed.options.toolChoice);
  const text = formatMessages(messages, tools, toolChoice, undefined, defaultFramingForModel(input.parsed.modelId));
  if (Buffer.byteLength(text, "utf8") > MAX_M365_PROMPT_BYTES) {
    emit(new M365CopilotTurnError("Microsoft 365 Copilot request exceeded its size limit", 413).event());
    return { events };
  }

  const conversation = createM365Conversation();
  const budget = createTranslatorBudget();
  const toolMode = Boolean(tools?.length) && toolChoice !== "none";
  let thinkingText = "";
  try {
    signal.throwIfAborted();
    const imageUrls = m365ImageUrls(input.parsed.context.messages);
    const images = imageUrls.length > 0
      ? await uploadM365Images(imageUrls, token, input.parsed.modelId, conversation.conversationId, { ...input.provider, baseUrl }, signal, budget)
      : undefined;
    const answer = await runM365CopilotTurn({
      token,
      model: input.parsed.modelId,
      text,
      images,
      conversation,
      signal,
      budget,
      route: input.provider,
      onText: delta => { if (!toolMode) emit({ type: "text_delta", text: delta }); },
      onThinking: thinking => {
        if (!thinking) return;
        thinkingText += thinking;
        emit({ type: "thinking_delta", thinking });
      },
    });
    let emittedToolCalls = 0;
    if (toolMode && tools) {
      const { accepted, result, document } = parseToolAnswer(answer, tools);
      if (document) {
        emit({ type: "text_delta", text: accepted });
      } else {
        if (result.textContent) emit({ type: "text_delta", text: result.textContent });
        for (const call of result.toolCalls) {
          if (!tools.some(t => t.function.name === call.function.name)) {
            throw new M365CopilotTurnError("Microsoft 365 Copilot returned an undeclared tool");
          }
          emit({ type: "tool_call_start", id: call.id, name: call.function.name });
          emit({ type: "tool_call_delta", arguments: call.function.arguments });
          emit({ type: "tool_call_end" });
          emittedToolCalls += 1;
        }
      }
    }
    const inputTokens = estimateTokens(JSON.stringify([messages, tools ?? []]), input.parsed.modelId) + imageUrls.length * 256;
    const outputTokens = estimateTokens(answer + thinkingText, input.parsed.modelId);
    emit({
      type: "done",
      stopReason: emittedToolCalls > 0 ? "tool_use" : "stop",
      endTurn: emittedToolCalls === 0,
      usage: { inputTokens, outputTokens, totalTokens: inputTokens + outputTokens, estimated: true },
    });
  } catch (error) {
    if (error instanceof M365CopilotTurnError) emit(error.event());
    else emit({ type: "error", message: error instanceof Error ? error.message : String(error), status: 502, retryable: false });
  } finally {
    budget.dispose();
  }
  return { events };
}
