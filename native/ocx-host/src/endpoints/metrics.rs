//! Prometheus text exposition (`GET /api/metrics`) backing P14-56.
//! Closed label sets only: ZERO dynamic labels, ZERO prompt text, ZERO credentials.

use std::collections::BTreeSet;

use crate::endpoints::types::{EndpointProtocol, EndpointResponse, UsageRecord};

const PROTOCOLS: [EndpointProtocol; 4] = [
    EndpointProtocol::Responses,
    EndpointProtocol::Chat,
    EndpointProtocol::Messages,
    EndpointProtocol::Unknown,
];
const RESULTS: [&str; 4] = ["completed", "incomplete", "failed", "cancelled"];
const RECOVERY_CLASSES: [&str; 12] = [
    "transient",
    "connection",
    "credential",
    "rate_limit",
    "quota",
    "policy",
    "ciphertext",
    "payload",
    "empty_completion",
    "effort_downgrade",
    "fast_downgrade",
    "other",
];
const FAILURE_CAUSES: [&str; 15] = [
    "transport-unsent",
    "transport-ambiguous",
    "upstream-declined",
    "rate-limit",
    "quota-exhausted",
    "credential-rejected",
    "policy-refusal",
    "parameter-rejected",
    "ciphertext-refusal",
    "payload-too-large",
    "payload-rejected",
    "upstream-fault",
    "empty-output",
    "client-cancelled",
    "local-refusal",
];
const DURATION_BUCKETS: [f64; 9] = [0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0];
const TTFT_BUCKETS: [f64; 9] = [0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0];

#[derive(Debug, Clone)]
pub struct KiroQuotaMetricRow {
    pub account: String,
    pub used: f64,
    pub limit: f64,
    pub percent: f64,
    pub seconds_to_reset: Option<f64>,
}

#[derive(Debug, Clone)]
struct HistogramCell {
    buckets: Vec<u64>,
    count: u64,
    sum: f64,
}

impl HistogramCell {
    fn new(bound_count: usize) -> Self {
        Self {
            buckets: vec![0; bound_count + 1],
            count: 0,
            sum: 0.0,
        }
    }

    fn observe(&mut self, bounds: &[f64], value: f64) {
        if !value.is_finite() || value < 0.0 {
            return;
        }
        self.count = self.count.saturating_add(1);
        self.sum += value;
        for (i, &b) in bounds.iter().enumerate() {
            if value <= b {
                self.buckets[i] = self.buckets[i].saturating_add(1);
            }
        }
        let inf = bounds.len();
        self.buckets[inf] = self.buckets[inf].saturating_add(1);
    }
}

pub(crate) struct MetricsState {
    process_start_seconds: f64,
    logical_requests: [[u64; 4]; 4],
    physical_sends: [u64; 4],
    recoveries: [[u64; 12]; 4],
    failure_causes: [[u64; 15]; 4],
    durations: Vec<Vec<HistogramCell>>,
    ttft: Vec<Vec<HistogramCell>>,
    missing_ttft: [[u64; 4]; 4],
    pub(crate) kiro_rows: Vec<KiroQuotaMetricRow>,
}

impl MetricsState {
    pub(crate) fn new(process_start_seconds: f64) -> Self {
        let make_hist = |n: usize| {
            (0..4)
                .map(|_| (0..4).map(|_| HistogramCell::new(n)).collect())
                .collect()
        };
        Self {
            process_start_seconds,
            logical_requests: [[0; 4]; 4],
            physical_sends: [0; 4],
            recoveries: [[0; 12]; 4],
            failure_causes: [[0; 15]; 4],
            durations: make_hist(DURATION_BUCKETS.len()),
            ttft: make_hist(TTFT_BUCKETS.len()),
            missing_ttft: [[0; 4]; 4],
            kiro_rows: Vec::new(),
        }
    }

    pub(crate) fn record(&mut self, entry: &UsageRecord) {
        let p_idx = protocol_index(entry.protocol);
        let r_idx = result_index(classify_result(entry.status, &entry.close_reason));
        self.logical_requests[p_idx][r_idx] = self.logical_requests[p_idx][r_idx].saturating_add(1);
        self.physical_sends[p_idx] =
            self.physical_sends[p_idx].saturating_add(u64::from(entry.physical_sends));
        if let Some(cause) = entry.failure_cause.as_deref()
            && let Some(c_idx) = FAILURE_CAUSES.iter().position(|c| *c == cause)
        {
            self.failure_causes[p_idx][c_idx] = self.failure_causes[p_idx][c_idx].saturating_add(1);
        }
        let unique: BTreeSet<&str> = entry.recovery_kinds.iter().map(String::as_str).collect();
        for kind in unique {
            let cls = map_recovery_class(kind);
            if let Some(idx) = RECOVERY_CLASSES.iter().position(|c| *c == cls) {
                self.recoveries[p_idx][idx] = self.recoveries[p_idx][idx].saturating_add(1);
            }
        }
        self.durations[p_idx][r_idx]
            .observe(&DURATION_BUCKETS, (entry.duration_ms as f64) / 1000.0);
        if let Some(ttft_ms) = entry.first_output_ms {
            self.ttft[p_idx][r_idx].observe(&TTFT_BUCKETS, (ttft_ms as f64) / 1000.0);
        } else {
            self.missing_ttft[p_idx][r_idx] = self.missing_ttft[p_idx][r_idx].saturating_add(1);
        }
    }

    pub(crate) fn render(&self) -> EndpointResponse {
        let mut lines = vec![
            "# HELP opencodex_logical_requests_total Finalized logical requests in this process."
                .to_owned(),
            "# TYPE opencodex_logical_requests_total counter".to_owned(),
        ];
        for (pi, proto) in PROTOCOLS.iter().enumerate() {
            for (ri, res) in RESULTS.iter().enumerate() {
                lines.push(format!(
                    "opencodex_logical_requests_total{{protocol=\"{}\",result=\"{res}\"}} {}",
                    proto.as_label(),
                    self.logical_requests[pi][ri]
                ));
            }
        }
        lines.push("# HELP opencodex_physical_sends_total Upstream sends made by finalized logical requests in this process.".to_owned());
        lines.push("# TYPE opencodex_physical_sends_total counter".to_owned());
        for (pi, proto) in PROTOCOLS.iter().enumerate() {
            lines.push(format!(
                "opencodex_physical_sends_total{{protocol=\"{}\"}} {}",
                proto.as_label(),
                self.physical_sends[pi]
            ));
        }
        lines.push("# HELP opencodex_recoveries_total Distinct recovery kinds observed per physical attempt in this process.".to_owned());
        lines.push("# TYPE opencodex_recoveries_total counter".to_owned());
        for (pi, proto) in PROTOCOLS.iter().enumerate() {
            for (ki, rec) in RECOVERY_CLASSES.iter().enumerate() {
                lines.push(format!(
                    "opencodex_recoveries_total{{protocol=\"{}\",recovery=\"{rec}\"}} {}",
                    proto.as_label(),
                    self.recoveries[pi][ki]
                ));
            }
        }
        lines.push("# HELP opencodex_request_failures_total Finalized logical requests that did not deliver an answer, by derived cause.".to_owned());
        lines.push("# TYPE opencodex_request_failures_total counter".to_owned());
        for (pi, proto) in PROTOCOLS.iter().enumerate() {
            for (ci, cause) in FAILURE_CAUSES.iter().enumerate() {
                lines.push(format!(
                    "opencodex_request_failures_total{{protocol=\"{}\",cause=\"{cause}\"}} {}",
                    proto.as_label(),
                    self.failure_causes[pi][ci]
                ));
            }
        }
        append_histogram(
            &mut lines,
            "opencodex_request_duration_seconds",
            "Finalized logical request duration in seconds.",
            &self.durations,
            &DURATION_BUCKETS,
        );
        append_histogram(
            &mut lines,
            "opencodex_ttft_seconds",
            "Observed time to first output in seconds.",
            &self.ttft,
            &TTFT_BUCKETS,
        );
        lines.push("# HELP opencodex_ttft_missing_total Finalized logical requests without an observed time to first output.".to_owned());
        lines.push("# TYPE opencodex_ttft_missing_total counter".to_owned());
        for (pi, proto) in PROTOCOLS.iter().enumerate() {
            for (ri, res) in RESULTS.iter().enumerate() {
                lines.push(format!(
                    "opencodex_ttft_missing_total{{protocol=\"{}\",result=\"{res}\"}} {}",
                    proto.as_label(),
                    self.missing_ttft[pi][ri]
                ));
            }
        }
        append_kiro_gauges(&mut lines, &self.kiro_rows);
        lines.push("# HELP opencodex_metrics_process_start_time_seconds Unix time when this process metrics owner started.".to_owned());
        lines.push("# TYPE opencodex_metrics_process_start_time_seconds gauge".to_owned());
        lines.push(format!(
            "opencodex_metrics_process_start_time_seconds {}",
            self.process_start_seconds
        ));
        let mut body = lines.join("\n");
        body.push('\n');
        EndpointResponse::text(200, "text/plain;version=0.0.4", body)
            .with_header("cache-control", "no-store")
    }
}

fn append_histogram(
    lines: &mut Vec<String>,
    name: &str,
    help: &str,
    cells: &[Vec<HistogramCell>],
    bounds: &[f64],
) {
    lines.push(format!("# HELP {name} {help}"));
    lines.push(format!("# TYPE {name} histogram"));
    for (pi, proto) in PROTOCOLS.iter().enumerate() {
        for (ri, res) in RESULTS.iter().enumerate() {
            let cell = &cells[pi][ri];
            for (bi, b) in bounds.iter().enumerate() {
                lines.push(format!(
                    "{name}_bucket{{protocol=\"{}\",result=\"{res}\",le=\"{b}\"}} {}",
                    proto.as_label(),
                    cell.buckets[bi]
                ));
            }
            lines.push(format!(
                "{name}_bucket{{protocol=\"{}\",result=\"{res}\",le=\"+Inf\"}} {}",
                proto.as_label(),
                cell.buckets[bounds.len()]
            ));
            lines.push(format!(
                "{name}_sum{{protocol=\"{}\",result=\"{res}\"}} {}",
                proto.as_label(),
                cell.sum
            ));
            lines.push(format!(
                "{name}_count{{protocol=\"{}\",result=\"{res}\"}} {}",
                proto.as_label(),
                cell.count
            ));
        }
    }
}

fn append_kiro_gauges(lines: &mut Vec<String>, rows: &[KiroQuotaMetricRow]) {
    let mut seen = BTreeSet::new();
    let valid: Vec<&KiroQuotaMetricRow> = rows
        .iter()
        .take(32)
        .filter(|r| {
            is_valid_kiro_account(&r.account)
                && seen.insert(r.account.as_str())
                && r.used.is_finite()
                && r.used >= 0.0
                && r.limit.is_finite()
                && r.limit > 0.0
                && r.percent.is_finite()
                && (0.0..=100.0).contains(&r.percent)
        })
        .collect();
    let families = [
        (
            "opencodex_kiro_quota_used_credits",
            "Cached Kiro plan credits used.",
        ),
        (
            "opencodex_kiro_quota_limit_credits",
            "Cached Kiro plan credit limit.",
        ),
        (
            "opencodex_kiro_quota_used_percent",
            "Cached Kiro plan percent used.",
        ),
        (
            "opencodex_kiro_quota_seconds_to_reset",
            "Seconds until the observed Kiro reset.",
        ),
    ];
    for (idx, (name, help)) in families.iter().enumerate() {
        lines.push(format!("# HELP {name} {help}"));
        lines.push(format!("# TYPE {name} gauge"));
        for row in &valid {
            let val = match idx {
                0 => Some(row.used),
                1 => Some(row.limit),
                2 => Some(row.percent),
                _ => row.seconds_to_reset.filter(|v| v.is_finite() && *v >= 0.0),
            };
            if let Some(v) = val {
                lines.push(format!("{name}{{account=\"{}\"}} {v}", row.account));
            }
        }
    }
}

fn is_valid_kiro_account(account: &str) -> bool {
    let b = account.as_bytes();
    b.len() == 7
        && b[0] == b'o'
        && b[1..]
            .iter()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn protocol_index(proto: EndpointProtocol) -> usize {
    match proto {
        EndpointProtocol::Responses => 0,
        EndpointProtocol::Chat => 1,
        EndpointProtocol::Messages => 2,
        EndpointProtocol::Unknown => 3,
    }
}

fn classify_result(status: u16, close_reason: &str) -> &'static str {
    if status == 499 || close_reason == "client_cancel" {
        "cancelled"
    } else if (200..300).contains(&status) {
        "completed"
    } else if close_reason == "body_stall" || close_reason == "body_overflow" {
        "incomplete"
    } else {
        "failed"
    }
}

fn result_index(res: &str) -> usize {
    RESULTS.iter().position(|r| *r == res).unwrap_or(2)
}

fn map_recovery_class(kind: &str) -> &'static str {
    match kind {
        "anthropic-fast-downgrade" => "fast_downgrade",
        "transient" | "upstream-declined" | "upstream-fault" => "transient",
        "connection" | "transport-unsent" | "transport-ambiguous" => "connection",
        "credential" | "credential-rejected" => "credential",
        "rate_limit" | "rate-limit" => "rate_limit",
        "quota" | "quota-exhausted" => "quota",
        "policy" | "policy-refusal" => "policy",
        "ciphertext" | "ciphertext-refusal" => "ciphertext",
        "payload" | "payload-too-large" | "payload-rejected" => "payload",
        "empty_completion" | "empty-output" => "empty_completion",
        "effort_downgrade" | "parameter-rejected" => "effort_downgrade",
        _ => "other",
    }
}
