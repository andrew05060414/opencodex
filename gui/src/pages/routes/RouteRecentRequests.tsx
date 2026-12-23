/**
 * Recent routing requests panel matching design d2.
 *
 * Reads `GET /api/request-history` (backed by `routing-history.sqlite`) with graceful fallback
 * to `GET /api/logs`. Expanding a row fetches `GET /api/request-history/:id/route-decision` and
 * presents a plain-language routing story plus an honest total context occupancy bar.
 */
import { useCallback, useEffect, useMemo, useState } from "react";
import { parseProtocolTraceV1 } from "../../../../src/protocols/dto";
import { protocolCompactLabel } from "../../components/protocols/protocol-labels";
import { useT } from "../../i18n/shared";
import { formatProviderDisplayName } from "../../provider-icons";
import { fetchRecentRequests, fetchRouteDecision } from "./routes-api";
import {
  cacheHitRate,
  exclusionReasonKey,
  extractAttemptTransitions,
  formatClockTime,
  formatCompactTokens,
  formatContextTokens,
  formatLatencyMs,
  protocolModeFromTrace,
  resolveFinalAttemptTarget,
  summarizeRequestBatch,
} from "./routes-helpers";
import type {
  RouteComboItem,
  RouteDecisionDetail,
  RouteModelRow,
  RouteProviderInfo,
  RouteRequestFeed,
  RouteRequestRow,
} from "./routes-types";

const POLL_MS = 4_000;

function resolveRowContextWindow(
  row: RouteRequestRow,
  decision: RouteDecisionDetail | null,
  combos: readonly RouteComboItem[],
  comboCatalogState: Readonly<Record<string, { contextWindow?: number }>>,
  models: readonly RouteModelRow[],
  providers: readonly RouteProviderInfo[],
): number | undefined {
  const combo = combos.find(c => c.id === row.requestedModel || c.model === row.requestedModel || c.alias === row.requestedModel);
  if (combo) {
    const cw = comboCatalogState[combo.id]?.contextWindow;
    if (typeof cw === "number" && cw > 0) return cw;
  }
  const actual = resolveFinalAttemptTarget(row, decision);
  const exact = models.find(m => m.provider === actual.provider && m.id === actual.model);
  if (typeof exact?.contextWindow === "number" && exact.contextWindow > 0) return exact.contextWindow;
  const prov = providers.find(p => p.name === actual.provider);
  return prov?.modelContextWindows?.[actual.model] ?? prov?.contextWindow;
}

export function RouteRecentRequests({
  apiBase,
  combos,
  comboCatalogState,
  models,
  providers,
}: {
  apiBase: string;
  combos: readonly RouteComboItem[];
  comboCatalogState: Readonly<Record<string, { contextWindow?: number }>>;
  models: readonly RouteModelRow[];
  providers: readonly RouteProviderInfo[];
}) {
  const t = useT();
  const [live, setLive] = useState(true);
  const [feed, setFeed] = useState<RouteRequestFeed | null>(null);
  const [loading, setLoading] = useState(true);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [decisionMap, setDecisionMap] = useState<Record<string, RouteDecisionDetail | null>>({});
  const [decisionLoadingId, setDecisionLoadingId] = useState<string | null>(null);

  const loadFeed = useCallback(async (signal?: AbortSignal) => {
    try {
      const next = await fetchRecentRequests(apiBase, 40, signal);
      if (!signal?.aborted) setFeed(next);
    } finally {
      if (!signal?.aborted) setLoading(false);
    }
  }, [apiBase]);

  useEffect(() => {
    const controller = new AbortController();
    void loadFeed(controller.signal);
    if (!live) return () => controller.abort();
    const timer = window.setInterval(() => {
      if (!document.hidden) void loadFeed(controller.signal);
    }, POLL_MS);
    return () => {
      controller.abort();
      window.clearInterval(timer);
    };
  }, [loadFeed, live]);

  const entries = useMemo(() => feed?.entries ?? [], [feed]);
  const stats = useMemo(() => summarizeRequestBatch(entries), [entries]);
  const selectedRow = useMemo(
    () => entries.find(entry => entry.id === selectedId) ?? null,
    [entries, selectedId],
  );

  const handleToggleRow = async (row: RouteRequestRow) => {
    if (selectedId === row.id) {
      setSelectedId(null);
      return;
    }
    setSelectedId(row.id);
    if (row.hasRouteDecision && !Object.hasOwn(decisionMap, row.id)) {
      setDecisionLoadingId(row.id);
      const detail = await fetchRouteDecision(apiBase, row.id);
      setDecisionMap(prev => ({ ...prev, [row.id]: detail }));
      setDecisionLoadingId(cur => (cur === row.id ? null : cur));
    }
  };

  return (
    <section className="routes-requests-section" aria-labelledby="routes-requests-heading">
      <div className="routes-requests-head">
        <div className="routes-requests-title-wrap">
          <h3 id="routes-requests-heading" className="text-subtitle font-semibold">
            {t("routes.requests.title")}
          </h3>
          <button
            type="button"
            className={`routes-live-pill text-caption${live ? " on" : ""}`}
            aria-pressed={live}
            onClick={() => setLive(v => !v)}
          >
            <span className={`routes-dot${live ? " dot-ok" : " dot-muted"}`} aria-hidden="true" />
            {t(live ? "routes.requests.live" : "routes.requests.paused")}
          </button>
          {feed && (
            <span className="routes-source-pill mono text-micro muted">
              {feed.source === "history" ? "routing-history.sqlite" : "logs"}
            </span>
          )}
        </div>
        <div className="routes-requests-summary text-caption muted">
          {t("routes.requests.summary", {
            total: stats.total,
            switched: stats.switched,
            errors: stats.errors,
          })}
        </div>
      </div>

      {loading && !feed ? (
        <div className="routes-requests-empty text-control muted">{t("common.loading")}</div>
      ) : entries.length === 0 ? (
        <div className="routes-requests-empty text-control muted">{t("routes.requests.empty")}</div>
      ) : (
        <div className="routes-requests-card">
          <div className="routes-requests-table-wrap">
            <table className="routes-requests-table">
              <thead>
                <tr>
                  <th>{t("routes.requests.colTime")}</th>
                  <th>{t("routes.requests.colModel")}</th>
                  <th>{t("routes.requests.colAnswer")}</th>
                  <th>{t("routes.requests.colProtocol")}</th>
                  <th className="num">{t("routes.requests.colTtft")}</th>
                  <th className="num">{t("routes.requests.colCache")}</th>
                  <th className="num">{t("routes.requests.colTokens")}</th>
                </tr>
              </thead>
              <tbody>
                {entries.map(row => {
                  const selected = selectedId === row.id;
                  const rowDecision = decisionMap[row.id] ?? null;
                  const summary = extractAttemptTransitions(row, rowDecision);
                  const { transitions, failed, finalProvider, finalModel, finalStatus, finalErrorCode } = summary;
                  const mode = protocolModeFromTrace(row.protocolTrace);
                  const parsedTrace = parseProtocolTraceV1(row.protocolTrace);
                  const protoPath = parsedTrace ? protocolCompactLabel(parsedTrace, t) : null;
                  const hit = cacheHitRate(row);
                  const totalTok = (row.inputTokens ?? 0) + (row.outputTokens ?? 0);
                  const clientLabel = row.surface || row.apiKeyId || "";
                  const finalProviderLabel = finalProvider ? formatProviderDisplayName(finalProvider, t) : "";
                  const finalTargetDisplay = finalProviderLabel
                    ? (finalModel ? `${finalProviderLabel} · ${finalModel}` : finalProviderLabel)
                    : (finalModel || "—");
                  const failureTag = failed ? (finalStatus ? String(finalStatus) : (finalErrorCode ?? "")) : "";
                  return (
                    <tr
                      key={row.id}
                      className={`routes-req-row${selected ? " selected" : ""}${failed ? " failed" : ""}`}
                      onClick={() => { void handleToggleRow(row); }}
                    >
                      <td className="mono text-caption muted">{formatClockTime(row.timestamp)}</td>
                      <td>
                        <button
                          type="button"
                          className="routes-req-trigger"
                          aria-expanded={selected}
                          aria-label={t("routes.requests.toggleDetail", { model: row.requestedModel })}
                        >
                          <span className="mono text-control font-medium">{row.requestedModel}</span>
                        </button>
                        {clientLabel && (
                          <span className="text-caption muted"> · {clientLabel}</span>
                        )}
                      </td>
                      <td className="text-control">
                        {transitions.map((tr, idx) => (
                          <span key={`${row.id}-att-${idx}`}>
                            <span className="routes-attempt-failed muted">
                              {tr.attempt.provider ? formatProviderDisplayName(tr.attempt.provider, t) : "—"}
                              {tr.attempt.status ? ` ${tr.attempt.status}` : ""}
                            </span>
                            <span className="routes-chain-sep" aria-hidden="true">
                              {tr.kind === "retry" ? " ↻ " : " → "}
                            </span>
                          </span>
                        ))}
                        <span className={failed ? "routes-attempt-final-failed" : undefined}>
                          {finalTargetDisplay}
                          {failureTag ? ` ${failureTag}` : ""}
                        </span>
                      </td>
                      <td>
                        {mode === "native" && (
                          <span className="routes-proto-tag tone-ok text-caption" title={protoPath ?? undefined}>
                            {t("routes.protocol.native")}
                          </span>
                        )}
                        {mode === "translated" && (
                          <span className="routes-proto-tag tone-warn text-caption" title={protoPath ?? undefined}>
                            {t("routes.protocol.translated")}
                          </span>
                        )}
                        {mode === "legacy-bridge" && (
                          <span className="routes-proto-tag tone-warn text-caption" title={protoPath ?? undefined}>
                            {t("routes.protocol.bridge")}
                          </span>
                        )}
                        {mode === "blocked" && (
                          <span className="routes-proto-tag tone-bad text-caption" title={protoPath ?? undefined}>
                            {t("routes.protocol.blocked")}
                          </span>
                        )}
                        {mode === null && <span className="muted">—</span>}
                      </td>
                      <td className="num mono text-caption">{formatLatencyMs(row.firstOutputMs)}</td>
                      <td className="num mono text-caption">{hit === null ? "—" : `${hit}%`}</td>
                      <td className="num mono text-caption">{totalTok > 0 ? formatCompactTokens(totalTok) : "—"}</td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>

          {selectedRow && (
            <RouteRequestStory
              row={selectedRow}
              decision={decisionMap[selectedRow.id] ?? null}
              loading={decisionLoadingId === selectedRow.id}
              contextWindow={resolveRowContextWindow(
                selectedRow,
                decisionMap[selectedRow.id] ?? null,
                combos,
                comboCatalogState,
                models,
                providers,
              )}
            />
          )}
        </div>
      )}
    </section>
  );
}

function RouteRequestStory({
  row,
  decision,
  loading,
  contextWindow,
}: {
  row: RouteRequestRow;
  decision: RouteDecisionDetail | null;
  loading: boolean;
  contextWindow?: number;
}) {
  const t = useT();
  const parsedTrace = parseProtocolTraceV1(row.protocolTrace);
  const protoPath = parsedTrace ? protocolCompactLabel(parsedTrace, t) : null;
  // OpenCodex inputTokens already includes cacheReadInputTokens and cacheCreationInputTokens.
  const inputTotal = typeof row.inputTokens === "number" && Number.isFinite(row.inputTokens) && row.inputTokens > 0
    ? row.inputTokens
    : 0;
  const pct = contextWindow && inputTotal > 0 ? Math.min(100, Math.round((inputTotal / contextWindow) * 100)) : null;
  const excludedCandidates = (decision?.candidates ?? []).filter(c => (c.exclusions?.length ?? 0) > 0);
  const summary = extractAttemptTransitions(row, decision);
  const finalTargetText = `${summary.finalProvider ? formatProviderDisplayName(summary.finalProvider, t) : "—"}${summary.finalModel ? ` · ${summary.finalModel}` : ""}`;
  const finalFailureStatus = summary.finalStatus ? String(summary.finalStatus) : (summary.finalErrorCode ?? "error");

  return (
    <div className="routes-story-panel">
      <div className="routes-story-head">
        <span className="text-control font-semibold">
          {formatClockTime(row.timestamp)} · {t("routes.story.heading")}
        </span>
        <span className="mono text-caption muted">{row.requestedModel}</span>
      </div>
      {loading ? (
        <p className="text-caption muted">{t("common.loading")}</p>
      ) : (
        <ul className="routes-story-steps">
          <li className="routes-story-step">
            <span className="routes-dot dot-muted" aria-hidden="true" />
            <span className="text-control">
              {t("routes.story.received", {
                client: row.surface || row.apiKeyId || t("routes.story.unknownClient"),
                model: row.requestedModel,
                protocol: protoPath ?? "—",
              })}
            </span>
          </li>
          {excludedCandidates.map((cand, idx) => {
            const reasons = (cand.exclusions ?? []).map(ex => {
              const key = exclusionReasonKey(ex.code);
              return key ? t(key) : ex.code;
            }).join(" / ");
            return (
              <li key={`ex-${idx}`} className="routes-story-step">
                <span className="routes-dot dot-warn" aria-hidden="true" />
                <span className="text-control">
                  {t("routes.story.skipped", {
                    target: `${cand.provider ?? "?"}/${cand.model ?? "?"}`,
                    reason: reasons,
                  })}
                </span>
              </li>
            );
          })}
          {summary.transitions.map((tr, idx) => (
            <li key={`att-${idx}`} className="routes-story-step">
              <span className={`routes-dot ${tr.kind === "retry" ? "dot-warn" : "dot-bad"}`} aria-hidden="true" />
              <span className="text-control">
                {t(tr.kind === "retry" ? "routes.story.retriedAttempt" : "routes.story.failedAttempt", {
                  target: `${tr.attempt.provider ?? "?"}${tr.attempt.model ? `/${tr.attempt.model}` : ""}`,
                  status: tr.attempt.status ? String(tr.attempt.status) : (tr.attempt.errorCode ?? "error"),
                })}
              </span>
            </li>
          ))}
          <li className="routes-story-step">
            <span className={`routes-dot${summary.failed ? " dot-bad" : " dot-ok"}`} aria-hidden="true" />
            <span className="text-control">
              {summary.failed
                ? t("routes.story.failedFinal", {
                    target: finalTargetText,
                    status: finalFailureStatus,
                  })
                : t("routes.story.answered", {
                    target: finalTargetText,
                    ttft: formatLatencyMs(row.firstOutputMs),
                  })}
            </span>
          </li>
        </ul>
      )}

      <div className="routes-context-meter">
        <div className="routes-context-meter-head text-caption">
          <span className="font-medium">{t("routes.story.contextTitle")}</span>
          <span className="mono muted">
            {contextWindow
              ? `${formatCompactTokens(inputTotal)} / ${formatContextTokens(contextWindow)}${pct !== null ? ` (${pct}%)` : ""}`
              : `${formatCompactTokens(inputTotal)} / —`}
          </span>
        </div>
        <div className="routes-context-bar" aria-hidden="true">
          <span className="routes-context-bar-fill" style={{ width: `${pct ?? 0}%` }} />
        </div>
        <p className="text-micro muted">{t("routes.story.contextTotalOnly")}</p>
      </div>
    </div>
  );
}
