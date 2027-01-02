import { createTranslatorBudget } from "../../lib/translator-budget";
import type { AdapterEvent } from "../../types";
import { createCursorAdapter } from "../cursor";
import { sanitizeSidecarText } from "./protocol";
import type { SidecarTurnInput } from "./guards";

export async function runCursorSidecarTurn(
  input: SidecarTurnInput,
  signal: AbortSignal,
): Promise<{ events: AdapterEvent[] }> {
  const adapter = createCursorAdapter(input.provider);
  const events: AdapterEvent[] = [];
  const translatorBudget = createTranslatorBudget();
  try {
    await adapter.runTurn!(
      input.parsed,
      {
        headers: input.headers,
        providerName: "cursor",
        translatorBudget,
        abortSignal: signal,
      },
      event => {
        if (event.type === "error") {
          events.push({ ...event, message: sanitizeSidecarText(event.message) });
        } else {
          events.push(event);
        }
      },
    );
    return { events };
  } finally {
    translatorBudget.dispose();
  }
}
