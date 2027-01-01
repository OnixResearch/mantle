#![forbid(unsafe_code)]
//! E2E OpenTelemetry-compatible span recording, W3C TraceContext propagation,
//! bounded ring buffering, and pure component bottleneck aggregation.
//!
//! Zero external OpenTelemetry crates are required: spans are captured directly
//! through `tracing`, propagated with W3C `TRACEPARENT`, aggregated into a
//! deterministic `BottleneckReport`, and exported atomically as OTLP-compatible
//! JSON under schema `mantle.otel-trace.v1`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde::Serialize;
use tracing::Level;
use tracing::Metadata;
use tracing::Subscriber;
use tracing::field::Field;
use tracing::field::Visit;
use tracing::span::Attributes;
use tracing::span::Id;
use tracing::span::Record;

/// Canonical JSON export schema identifier for Mantle OTel traces.
pub const OTEL_TRACE_SCHEMA_V1: &str = "mantle.otel-trace.v1";
/// Environment variable controlling atomic JSON trace output path.
pub const OTEL_TRACE_OUT_ENV: &str = "MANTLE_OTEL_TRACE_OUT";
/// Environment variable enabling human-readable bottleneck summary on stderr.
pub const OTEL_SUMMARY_ENV: &str = "MANTLE_OTEL_SUMMARY";
/// Environment variable enabling `snix_castore` and `snix_build` `DEBUG` spans
/// in the OTel collector layer.
pub const OTEL_INCLUDE_CASTORE_ENV: &str = "MANTLE_OTEL_INCLUDE_CASTORE";
/// Standard W3C TraceContext parent header environment variable.
pub const W3C_TRACEPARENT_ENV: &str = "TRACEPARENT";

/// Hard upper bound on completed spans retained in memory (TigerStyle ring cap).
pub const MAX_RECORDED_SPANS: usize = 8_192;
/// Hard upper bound on simultaneously active spans tracked in memory.
pub const MAX_ACTIVE_SPANS: usize = 4_096;
/// Active-span slots reserved exclusively for `INFO` and higher-priority spans
/// so noisy `DEBUG`/`TRACE` spans cannot block outer pipeline spans.
pub const ACTIVE_SPAN_INFO_HEADROOM: usize = 512;
/// Hard upper bound on recorded attributes per span.
pub const MAX_FIELDS_PER_SPAN: usize = 32;
/// Maximum byte length of a single span attribute key.
pub const MAX_FIELD_KEY_BYTES: usize = 64;
/// Maximum byte length of a single span attribute value.
pub const MAX_FIELD_VALUE_BYTES: usize = 256;
/// Exact byte length of a valid W3C `traceparent` header (`00-<32>-<16>-<2>`).
pub const W3C_TRACEPARENT_LEN: usize = 55;
/// Exact hex length of a W3C 128-bit trace identifier.
pub const W3C_TRACE_ID_HEX_LEN: usize = 32;
/// Exact hex length of a W3C 64-bit span identifier.
pub const W3C_SPAN_ID_HEX_LEN: usize = 16;

const DEFAULT_SUMMARY_TOP_K: usize = 10;
const OTLP_SPAN_KIND_INTERNAL: u8 = 1;
const OTLP_STATUS_CODE_UNSET: u8 = 0;
const OTLP_STATUS_CODE_OK: u8 = 1;
const OTLP_STATUS_CODE_ERROR: u8 = 2;

static TRACE_ID_COUNTER: AtomicU64 = AtomicU64::new(1);
static SUBSCRIBER_INSTANCE_COUNTER: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static THREAD_SPAN_STACKS: RefCell<HashMap<u64, Vec<u64>>> = RefCell::new(HashMap::new());
}

/// Parsed W3C TraceContext (`00-<trace_id>-<parent_id>-<flags>`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct W3cTraceContext {
    pub trace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub trace_flags: u8,
}

impl W3cTraceContext {
    /// Construct a fresh root trace context with a non-zero 32-hex `trace_id`.
    pub fn generate_root() -> Self {
        let trace_id = generate_trace_id();
        debug_assert_eq!(trace_id.len(), W3C_TRACE_ID_HEX_LEN);
        Self {
            trace_id,
            parent_span_id: None,
            trace_flags: 0x01,
        }
    }

    /// Propagate an incoming W3C `TRACEPARENT` value when valid, or generate a
    /// fresh root trace context when absent or malformed.
    pub fn from_optional_traceparent(raw: Option<&str>) -> Self {
        raw.and_then(parse_traceparent).unwrap_or_else(Self::generate_root)
    }

    /// Format a W3C `traceparent` header for a child span in this trace.
    pub fn format_child_traceparent(&self, span_id: &str) -> String {
        format_traceparent(&self.trace_id, span_id, self.trace_flags)
    }
}

/// Parse a strict W3C TraceContext `traceparent` header:
/// `00-<32-lowercase-hex-trace-id>-<16-lowercase-hex-parent-id>-<2-lowercase-hex-flags>`.
pub fn parse_traceparent(raw: &str) -> Option<W3cTraceContext> {
    let trimmed = raw.trim();
    if trimmed.len() != W3C_TRACEPARENT_LEN {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes[0] != b'0' || bytes[1] != b'0' || bytes[2] != b'-' || bytes[35] != b'-' || bytes[52] != b'-' {
        return None;
    }
    let trace_id_bytes = &bytes[3..35];
    let parent_id_bytes = &bytes[36..52];
    let flags_bytes = &bytes[53..55];

    if !is_lower_hex(trace_id_bytes) || !is_lower_hex(parent_id_bytes) || !is_lower_hex(flags_bytes) {
        return None;
    }
    if is_all_zero_hex(trace_id_bytes) || is_all_zero_hex(parent_id_bytes) {
        return None;
    }
    let trace_flags = parse_hex_byte(flags_bytes[0], flags_bytes[1])?;
    let trace_id = trimmed[3..35].to_string();
    let parent_span_id = Some(trimmed[36..52].to_string());
    debug_assert_eq!(trace_id.len(), W3C_TRACE_ID_HEX_LEN);
    debug_assert_eq!(parent_span_id.as_deref().map(str::len), Some(W3C_SPAN_ID_HEX_LEN));
    Some(W3cTraceContext {
        trace_id,
        parent_span_id,
        trace_flags,
    })
}

/// Format a W3C `traceparent` string from trace ID, span ID, and flags.
pub fn format_traceparent(trace_id: &str, span_id: &str, trace_flags: u8) -> String {
    format!("00-{trace_id}-{span_id}-{trace_flags:02x}")
}

/// Span completion status mapped to OTLP status codes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanStatus {
    #[default]
    Ok,
    Error,
    Unset,
}

impl SpanStatus {
    fn to_otlp_code(self) -> u8 {
        match self {
            Self::Unset => OTLP_STATUS_CODE_UNSET,
            Self::Ok => OTLP_STATUS_CODE_OK,
            Self::Error => OTLP_STATUS_CODE_ERROR,
        }
    }
}

/// Single completed span record with W3C identifiers and timing metadata.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpanRecord {
    pub trace_id: String,
    pub span_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub component: String,
    pub name: String,
    pub start_unix_ns: u64,
    pub duration_us: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
    pub status: SpanStatus,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_debug: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Aggregated latency breakdown for one `(component, name)` span bucket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BottleneckEntry {
    pub component: String,
    pub name: String,
    pub count: u64,
    pub total_us: u64,
    pub max_us: u64,
    pub p95_us: u64,
    pub pct_of_wall: f64,
}

/// Pure ranked bottleneck report computed from a slice of `SpanRecord`s.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BottleneckReport {
    pub total_spans: u64,
    pub wall_us: u64,
    pub total_span_us: u64,
    pub bottlenecks: Vec<BottleneckEntry>,
}

impl BottleneckReport {
    /// Return up to `top_k` highest-cost bottlenecks (already ranked descending by `total_us`).
    pub fn top_k(&self, top_k: usize) -> &[BottleneckEntry] {
        let end = top_k.min(self.bottlenecks.len());
        &self.bottlenecks[..end]
    }
}

/// Pure bottleneck summary aggregator grouping spans by `(component, name)` and
/// ranking descending by `total_us`.
pub fn summarize_component_bottlenecks(spans: &[SpanRecord]) -> BottleneckReport {
    if spans.is_empty() {
        return BottleneckReport {
            total_spans: 0,
            wall_us: 0,
            total_span_us: 0,
            bottlenecks: Vec::new(),
        };
    }

    let mut min_start_ns = u64::MAX;
    let mut max_end_ns = 0u64;
    let mut total_span_us = 0u64;
    let mut groups: BTreeMap<(&str, &str), Vec<u64>> = BTreeMap::new();

    for span in spans {
        min_start_ns = min_start_ns.min(span.start_unix_ns);
        let duration_ns = span.duration_us.saturating_mul(1_000);
        let end_ns = span.start_unix_ns.saturating_add(duration_ns);
        max_end_ns = max_end_ns.max(end_ns);
        total_span_us = total_span_us.saturating_add(span.duration_us);
        groups.entry((span.component.as_str(), span.name.as_str())).or_default().push(span.duration_us);
    }

    let wall_from_bounds_us = max_end_ns.saturating_sub(min_start_ns) / 1_000;
    let wall_us = if wall_from_bounds_us > 0 {
        wall_from_bounds_us
    } else {
        total_span_us
    };

    let mut bottlenecks = Vec::with_capacity(groups.len());
    for ((component, name), mut durations) in groups {
        durations.sort_unstable();
        let count = u64::try_from(durations.len()).unwrap_or(u64::MAX);
        let mut group_total_us = 0u64;
        for &d in &durations {
            group_total_us = group_total_us.saturating_add(d);
        }
        let max_us = durations.last().copied().unwrap_or(0);
        let p95_us = nearest_rank_p95(&durations);
        let pct_of_wall = if wall_us > 0 {
            (group_total_us as f64 * 100.0) / (wall_us as f64)
        } else {
            0.0
        };
        bottlenecks.push(BottleneckEntry {
            component: component.to_string(),
            name: name.to_string(),
            count,
            total_us: group_total_us,
            max_us,
            p95_us,
            pct_of_wall,
        });
    }

    bottlenecks.sort_by(|lhs, rhs| {
        rhs.total_us
            .cmp(&lhs.total_us)
            .then_with(|| rhs.max_us.cmp(&lhs.max_us))
            .then_with(|| lhs.component.cmp(&rhs.component))
            .then_with(|| lhs.name.cmp(&rhs.name))
    });

    let total_spans = u64::try_from(spans.len()).unwrap_or(u64::MAX);
    debug_assert_eq!(bottlenecks.iter().fold(0u64, |acc, item| acc.saturating_add(item.count)), total_spans);
    BottleneckReport {
        total_spans,
        wall_us,
        total_span_us,
        bottlenecks,
    }
}

/// Format a concise human-readable bottleneck table for stderr display.
pub fn format_bottleneck_summary(report: &BottleneckReport, top_k: usize) -> String {
    let mut out = format!(
        "mantle otel bottleneck summary: spans={} wall_us={} total_span_us={}\n",
        report.total_spans, report.wall_us, report.total_span_us
    );
    for entry in report.top_k(top_k) {
        out.push_str(&format!(
            "  {}.{} count={} total_us={} max_us={} p95_us={} pct_wall={:.1}%\n",
            entry.component, entry.name, entry.count, entry.total_us, entry.max_us, entry.p95_us, entry.pct_of_wall
        ));
    }
    out
}

/// OTLP/JSON string attribute value.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpAttributeValue {
    pub string_value: String,
}

/// OTLP/JSON key/value attribute pair.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpKeyValue {
    pub key: String,
    pub value: OtlpAttributeValue,
}

/// OTLP/JSON span status.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpStatus {
    pub code: u8,
}

/// OTLP/JSON span wire record.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpSpan {
    pub trace_id: String,
    pub span_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub name: String,
    pub kind: u8,
    pub start_time_unix_nano: String,
    pub end_time_unix_nano: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attributes: Vec<OtlpKeyValue>,
    pub status: OtlpStatus,
}

/// OTLP/JSON instrumentation scope descriptor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpScope {
    pub name: String,
    pub version: String,
}

/// OTLP/JSON scope spans container.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpScopeSpans {
    pub scope: OtlpScope,
    pub spans: Vec<OtlpSpan>,
}

/// OTLP/JSON resource descriptor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpResource {
    pub attributes: Vec<OtlpKeyValue>,
}

/// OTLP/JSON top-level resourceSpans item.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpResourceSpans {
    pub resource: OtlpResource,
    pub scope_spans: Vec<OtlpScopeSpans>,
}

/// Full atomic JSON export combining `mantle.otel-trace.v1` metadata,
/// ranked `BottleneckReport`, flat `SpanRecord`s, and OTLP/JSON `resourceSpans`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OtelTraceExport {
    pub schema: String,
    pub trace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub trace_flags: u8,
    pub max_recorded_spans: usize,
    pub recorded_spans: usize,
    pub dropped_spans: u64,
    pub bottleneck_report: BottleneckReport,
    pub spans: Vec<SpanRecord>,
    #[serde(rename = "resourceSpans")]
    pub resource_spans: Vec<OtlpResourceSpans>,
}

struct ActiveSpan {
    span_id: String,
    parent_span_id: Option<String>,
    component: String,
    name: String,
    start_unix_ns: u64,
    started_at: Instant,
    fields: BTreeMap<String, String>,
    status: SpanStatus,
    is_debug: bool,
    ref_count: u64,
}

struct CollectorState {
    active: HashMap<u64, ActiveSpan>,
    recorded: VecDeque<SpanRecord>,
    recorded_debug_count: usize,
}

impl CollectorState {
    fn push_recorded(&mut self, max_recorded_spans: usize, dropped_counter: &AtomicU64, record: SpanRecord) {
        push_bounded_span(
            &mut self.recorded,
            &mut self.recorded_debug_count,
            max_recorded_spans,
            dropped_counter,
            record,
        );
    }
}

struct CollectorInner {
    trace_context: W3cTraceContext,
    max_recorded_spans: usize,
    span_seed: u64,
    next_span_seq: AtomicU64,
    next_tracing_id: AtomicU64,
    dropped_spans: AtomicU64,
    state: Mutex<CollectorState>,
}

/// Bounded, thread-safe span collector with lock-free span ID generation,
/// W3C `TRACEPARENT` propagation, ring-buffer overflow accounting, and
/// atomic OTLP-JSON export.
#[derive(Clone)]
pub struct ComponentSpanCollector {
    inner: Arc<CollectorInner>,
}

impl fmt::Debug for ComponentSpanCollector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ComponentSpanCollector")
            .field("trace_id", &self.inner.trace_context.trace_id)
            .field("max_recorded_spans", &self.inner.max_recorded_spans)
            .field("dropped_spans", &self.dropped_spans())
            .finish()
    }
}

impl Default for ComponentSpanCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl ComponentSpanCollector {
    /// Create a collector with a fresh generated root trace context and the
    /// default `MAX_RECORDED_SPANS` ring capacity.
    pub fn new() -> Self {
        Self::with_capacity(None, MAX_RECORDED_SPANS)
    }

    /// Create a collector propagating an optional W3C `TRACEPARENT` header.
    pub fn from_traceparent(traceparent: Option<&str>) -> Self {
        Self::with_capacity(traceparent, MAX_RECORDED_SPANS)
    }

    /// Create a collector with an explicit bounded ring capacity (`1..=MAX_RECORDED_SPANS`).
    pub fn with_capacity(traceparent: Option<&str>, max_recorded_spans: usize) -> Self {
        assert!(max_recorded_spans > 0, "max_recorded_spans must be positive");
        assert!(
            max_recorded_spans <= MAX_RECORDED_SPANS,
            "max_recorded_spans {max_recorded_spans} exceeds hard bound {MAX_RECORDED_SPANS}"
        );
        let trace_context = W3cTraceContext::from_optional_traceparent(traceparent);
        let span_seed = derive_span_seed(&trace_context.trace_id);
        Self {
            inner: Arc::new(CollectorInner {
                trace_context,
                max_recorded_spans,
                span_seed,
                next_span_seq: AtomicU64::new(1),
                next_tracing_id: AtomicU64::new(1),
                dropped_spans: AtomicU64::new(0),
                state: Mutex::new(CollectorState {
                    active: HashMap::new(),
                    recorded: VecDeque::with_capacity(max_recorded_spans.min(256)),
                    recorded_debug_count: 0,
                }),
            }),
        }
    }

    /// Return the W3C trace context anchored to this collector.
    pub fn trace_context(&self) -> &W3cTraceContext {
        &self.inner.trace_context
    }

    /// Return the configured ring capacity.
    pub fn max_recorded_spans(&self) -> usize {
        self.inner.max_recorded_spans
    }

    /// Lock-free count of spans dropped due to bounded ring overflow.
    pub fn dropped_spans(&self) -> u64 {
        self.inner.dropped_spans.load(Ordering::Relaxed)
    }

    /// Allocate a fresh non-zero `tracing::span::Id` lock-free.
    pub fn allocate_tracing_id(&self) -> Id {
        let raw = self.inner.next_tracing_id.fetch_add(1, Ordering::Relaxed);
        let non_zero = if raw == 0 { 1 } else { raw };
        Id::from_u64(non_zero)
    }

    /// Record the creation of a new span from `tracing` attributes and optional
    /// parent tracing span ID.
    pub fn on_new_span(&self, raw_id: u64, attrs: &Attributes<'_>, parent_raw_id: Option<u64>) {
        let span_id = self.next_span_id_hex();
        let meta = attrs.metadata();
        let mut fields = BTreeMap::new();
        let mut component_override = None;
        let mut status = SpanStatus::Ok;
        let mut visitor = SpanFieldVisitor {
            fields: &mut fields,
            component_override: &mut component_override,
            status: &mut status,
        };
        attrs.record(&mut visitor);

        let is_debug = *meta.level() > Level::INFO;
        let component = component_override
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| truncate_utf8(meta.target(), MAX_FIELD_VALUE_BYTES).to_string());
        let name = truncate_utf8(meta.name(), MAX_FIELD_VALUE_BYTES).to_string();
        let start_unix_ns = current_unix_ns();
        let started_at = Instant::now();

        let Ok(mut state) = self.inner.state.lock() else {
            return;
        };
        let parent_span_id = parent_raw_id
            .and_then(|parent_id| state.active.get(&parent_id).map(|parent| parent.span_id.clone()))
            .or_else(|| self.inner.trace_context.parent_span_id.clone());

        let active_limit = if is_debug {
            MAX_ACTIVE_SPANS.saturating_sub(ACTIVE_SPAN_INFO_HEADROOM)
        } else {
            MAX_ACTIVE_SPANS
        };
        if state.active.len() >= active_limit {
            self.inner.dropped_spans.fetch_add(1, Ordering::Relaxed);
            return;
        }
        state.active.insert(raw_id, ActiveSpan {
            span_id,
            parent_span_id,
            component,
            name,
            start_unix_ns,
            started_at,
            fields,
            status,
            is_debug,
            ref_count: 1,
        });
    }

    /// Record additional fields onto an active span.
    pub fn on_record(&self, raw_id: u64, values: &Record<'_>) {
        let Ok(mut state) = self.inner.state.lock() else {
            return;
        };
        let Some(active) = state.active.get_mut(&raw_id) else {
            return;
        };
        let mut component_override = None;
        let mut visitor = SpanFieldVisitor {
            fields: &mut active.fields,
            component_override: &mut component_override,
            status: &mut active.status,
        };
        values.record(&mut visitor);
        if let Some(component) = component_override
            && !component.is_empty()
        {
            active.component = component;
        }
    }

    /// Mark an active span as having observed an error event.
    pub fn mark_span_error(&self, raw_id: u64) {
        let Ok(mut state) = self.inner.state.lock() else {
            return;
        };
        if let Some(active) = state.active.get_mut(&raw_id) {
            active.status = SpanStatus::Error;
        }
    }

    /// Hook called when a span is entered on a thread.
    pub fn on_enter(&self, _raw_id: u64) {}

    /// Hook called when a span is exited on a thread.
    pub fn on_exit(&self, _raw_id: u64) {}

    /// Increment reference count for direct `tracing::Subscriber` cloning.
    pub fn on_clone_span(&self, raw_id: u64) {
        let Ok(mut state) = self.inner.state.lock() else {
            return;
        };
        if let Some(active) = state.active.get_mut(&raw_id) {
            active.ref_count = active.ref_count.saturating_add(1);
        }
    }

    /// Decrement reference count for direct `tracing::Subscriber` closing;
    /// finalizes the span record when the count reaches zero.
    pub fn on_try_close(&self, raw_id: u64) -> bool {
        let Ok(mut state) = self.inner.state.lock() else {
            return false;
        };
        let should_close = match state.active.get_mut(&raw_id) {
            Some(active) => {
                active.ref_count = active.ref_count.saturating_sub(1);
                active.ref_count == 0
            }
            None => return false,
        };
        if should_close && let Some(active) = state.active.remove(&raw_id) {
            let record = finalize_active_span(&self.inner.trace_context.trace_id, active);
            state.push_recorded(self.inner.max_recorded_spans, &self.inner.dropped_spans, record);
        }
        should_close
    }

    /// Unconditionally close and record an active span (used by
    /// `tracing_subscriber::Layer::on_close`).
    pub fn on_close(&self, raw_id: u64) {
        let Ok(mut state) = self.inner.state.lock() else {
            return;
        };
        if let Some(active) = state.active.remove(&raw_id) {
            let record = finalize_active_span(&self.inner.trace_context.trace_id, active);
            state.push_recorded(self.inner.max_recorded_spans, &self.inner.dropped_spans, record);
        }
    }

    /// Push a pre-built `SpanRecord` directly into the bounded ring buffer.
    pub fn record_span(&self, record: SpanRecord) {
        let Ok(mut state) = self.inner.state.lock() else {
            return;
        };
        state.push_recorded(self.inner.max_recorded_spans, &self.inner.dropped_spans, record);
    }

    /// Flush any spans still open (e.g. at process exit) into the completed ring.
    pub fn flush_active_spans(&self) {
        let Ok(mut state) = self.inner.state.lock() else {
            return;
        };
        let active_keys: Vec<u64> = state.active.keys().copied().collect();
        for key in active_keys {
            if let Some(active) = state.active.remove(&key) {
                let record = finalize_active_span(&self.inner.trace_context.trace_id, active);
                state.push_recorded(self.inner.max_recorded_spans, &self.inner.dropped_spans, record);
            }
        }
    }

    /// Snapshot all currently retained completed spans in oldest-to-newest order.
    pub fn recorded_spans_snapshot(&self) -> Vec<SpanRecord> {
        let Ok(state) = self.inner.state.lock() else {
            return Vec::new();
        };
        state.recorded.iter().cloned().collect()
    }

    /// Compute a ranked `BottleneckReport` over currently retained spans.
    pub fn bottleneck_report(&self) -> BottleneckReport {
        let spans = self.recorded_spans_snapshot();
        summarize_component_bottlenecks(&spans)
    }

    /// Build the full `mantle.otel-trace.v1` + OTLP/JSON export payload.
    pub fn build_export(&self) -> OtelTraceExport {
        let spans = self.recorded_spans_snapshot();
        let bottleneck_report = summarize_component_bottlenecks(&spans);
        let dropped_spans = self.dropped_spans();
        let recorded_spans = spans.len();
        let resource_spans = build_otlp_resource_spans(&spans);
        OtelTraceExport {
            schema: OTEL_TRACE_SCHEMA_V1.to_string(),
            trace_id: self.inner.trace_context.trace_id.clone(),
            parent_span_id: self.inner.trace_context.parent_span_id.clone(),
            trace_flags: self.inner.trace_context.trace_flags,
            max_recorded_spans: self.inner.max_recorded_spans,
            recorded_spans,
            dropped_spans,
            bottleneck_report,
            spans,
            resource_spans,
        }
    }

    /// Atomically export the current trace and bottleneck summary as JSON to `path`.
    pub fn export_trace_json_atomic(&self, path: &Path) -> Result<OtelTraceExport, String> {
        let export = self.build_export();
        export_trace_json_atomic(path, &export)?;
        Ok(export)
    }

    fn next_span_id_hex(&self) -> String {
        let seq = self.inner.next_span_seq.fetch_add(1, Ordering::Relaxed);
        let mixed = splitmix64(seq ^ self.inner.span_seed);
        let non_zero = if mixed == 0 { 1 } else { mixed };
        let hex = format!("{non_zero:016x}");
        debug_assert_eq!(hex.len(), W3C_SPAN_ID_HEX_LEN);
        hex
    }
}

/// Direct `tracing::Subscriber` backed by `ComponentSpanCollector`, usable with
/// zero `tracing-subscriber` dependency in library tests and embedded contexts.
#[derive(Clone, Debug)]
pub struct ComponentSpanSubscriber {
    instance_id: u64,
    collector: ComponentSpanCollector,
    max_level: Level,
}

impl ComponentSpanSubscriber {
    /// Create a subscriber wrapping `collector` capturing spans up to `Level::DEBUG`.
    pub fn new(collector: ComponentSpanCollector) -> Self {
        Self::with_max_level(collector, Level::DEBUG)
    }

    /// Create a subscriber wrapping `collector` with an explicit maximum tracing level.
    pub fn with_max_level(collector: ComponentSpanCollector, max_level: Level) -> Self {
        let instance_id = SUBSCRIBER_INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);
        Self {
            instance_id,
            collector,
            max_level,
        }
    }

    /// Access the underlying `ComponentSpanCollector`.
    pub fn collector(&self) -> &ComponentSpanCollector {
        &self.collector
    }

    fn current_thread_parent(&self) -> Option<u64> {
        THREAD_SPAN_STACKS.with(|stacks| stacks.borrow().get(&self.instance_id).and_then(|stack| stack.last().copied()))
    }
}

impl Subscriber for ComponentSpanSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= self.max_level
    }

    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        let id = self.collector.allocate_tracing_id();
        let parent_raw_id = if let Some(parent) = attrs.parent() {
            Some(parent.into_u64())
        } else if attrs.is_contextual() {
            self.current_thread_parent()
        } else {
            None
        };
        self.collector.on_new_span(id.into_u64(), attrs, parent_raw_id);
        id
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        self.collector.on_record(span.into_u64(), values);
    }

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == Level::ERROR
            && let Some(active_id) = self.current_thread_parent()
        {
            self.collector.mark_span_error(active_id);
        }
    }

    fn enter(&self, span: &Id) {
        let raw_id = span.into_u64();
        THREAD_SPAN_STACKS.with(|stacks| {
            stacks.borrow_mut().entry(self.instance_id).or_default().push(raw_id);
        });
        self.collector.on_enter(raw_id);
    }

    fn exit(&self, span: &Id) {
        let raw_id = span.into_u64();
        THREAD_SPAN_STACKS.with(|stacks| {
            let mut map = stacks.borrow_mut();
            if let Some(stack) = map.get_mut(&self.instance_id) {
                if let Some(pos) = stack.iter().rposition(|&entry| entry == raw_id) {
                    stack.remove(pos);
                }
                if stack.is_empty() {
                    map.remove(&self.instance_id);
                }
            }
        });
        self.collector.on_exit(raw_id);
    }

    fn clone_span(&self, id: &Id) -> Id {
        self.collector.on_clone_span(id.into_u64());
        id.clone()
    }

    fn try_close(&self, id: Id) -> bool {
        self.collector.on_try_close(id.into_u64())
    }
}

/// RAII guard that flushes recorded OTel spans on CLI exit (fail-open).
pub struct OtelTraceGuard {
    collector: ComponentSpanCollector,
    trace_out_path: Option<PathBuf>,
    emit_summary_stderr: bool,
}

impl OtelTraceGuard {
    /// Construct a guard bound to a collector, optional atomic JSON export path,
    /// and optional stderr bottleneck summary output.
    pub fn new(collector: ComponentSpanCollector, trace_out_path: Option<PathBuf>, emit_summary_stderr: bool) -> Self {
        Self {
            collector,
            trace_out_path,
            emit_summary_stderr,
        }
    }

    /// Access the underlying `ComponentSpanCollector`.
    pub fn collector(&self) -> &ComponentSpanCollector {
        &self.collector
    }

    /// Flush active spans and emit trace JSON / summary immediately (fail-open).
    pub fn flush(&self) {
        self.collector.flush_active_spans();
        let export = self.collector.build_export();
        if let Some(path) = self.trace_out_path.as_deref() {
            let _ = export_trace_json_atomic(path, &export);
        }
        if self.emit_summary_stderr {
            let summary = format_bottleneck_summary(&export.bottleneck_report, DEFAULT_SUMMARY_TOP_K);
            let _ = std::io::stderr().write_all(summary.as_bytes());
        }
    }
}

impl Drop for OtelTraceGuard {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Validate that a trace output path is non-empty, contains no `..` traversal
/// segments, and does not target an existing symlink or directory.
pub fn validate_trace_output_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("otel trace output path must not be empty".to_string());
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(format!("otel trace output path must not contain '..': '{}'", path.display()));
        }
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!("otel trace output path must not be a symlink: '{}'", path.display()));
        }
        if meta.file_type().is_dir() {
            return Err(format!("otel trace output path must not be a directory: '{}'", path.display()));
        }
    }
    Ok(())
}

/// Atomically serialize `export` as OTLP-compatible JSON to `path` via a
/// same-directory temporary file, `sync_all`, and atomic rename.
pub fn export_trace_json_atomic(path: &Path, export: &OtelTraceExport) -> Result<(), String> {
    validate_trace_output_path(path)?;
    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let payload =
        serde_json::to_vec_pretty(export).map_err(|err| format!("serializing otel trace json failed: {err}"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|err| format!("creating temp trace file in '{}': {err}", parent.display()))?;
    temp.write_all(&payload)
        .map_err(|err| format!("writing temp trace file for '{}': {err}", path.display()))?;
    temp.as_file()
        .sync_all()
        .map_err(|err| format!("syncing temp trace file for '{}': {err}", path.display()))?;
    temp.persist(path)
        .map_err(|err| format!("persisting atomic trace file '{}': {}", path.display(), err.error))?;
    Ok(())
}

struct SpanFieldVisitor<'a> {
    fields: &'a mut BTreeMap<String, String>,
    component_override: &'a mut Option<String>,
    status: &'a mut SpanStatus,
}

impl SpanFieldVisitor<'_> {
    fn insert_field(&mut self, key: &str, value: String) {
        let trimmed_key = truncate_utf8(key, MAX_FIELD_KEY_BYTES);
        let trimmed_val = truncate_utf8(&value, MAX_FIELD_VALUE_BYTES).to_string();
        if trimmed_key == "component" && !trimmed_val.is_empty() {
            *self.component_override = Some(trimmed_val.clone());
        }
        if trimmed_key == "otel.status_code" && trimmed_val.eq_ignore_ascii_case("error") {
            *self.status = SpanStatus::Error;
        }
        if self.fields.len() < MAX_FIELDS_PER_SPAN || self.fields.contains_key(trimmed_key) {
            self.fields.insert(trimmed_key.to_string(), trimmed_val);
        }
    }
}

impl Visit for SpanFieldVisitor<'_> {
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.insert_field(field.name(), value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert_field(field.name(), value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert_field(field.name(), value.to_string());
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.insert_field(field.name(), value.to_string());
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.insert_field(field.name(), value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert_field(field.name(), value.to_string());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert_field(field.name(), value.to_string());
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        *self.status = SpanStatus::Error;
        self.insert_field(field.name(), value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.insert_field(field.name(), format!("{value:?}"));
    }
}

fn finalize_active_span(trace_id: &str, active: ActiveSpan) -> SpanRecord {
    let duration_us = u64::try_from(active.started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    SpanRecord {
        trace_id: trace_id.to_string(),
        span_id: active.span_id,
        parent_span_id: active.parent_span_id,
        component: active.component,
        name: active.name,
        start_unix_ns: active.start_unix_ns,
        duration_us,
        fields: active.fields,
        status: active.status,
        is_debug: active.is_debug,
    }
}

fn push_bounded_span(
    recorded: &mut VecDeque<SpanRecord>,
    recorded_debug_count: &mut usize,
    max_recorded_spans: usize,
    dropped_counter: &AtomicU64,
    record: SpanRecord,
) {
    debug_assert!(max_recorded_spans > 0);
    if recorded.len() >= max_recorded_spans {
        if record.is_debug {
            if *recorded_debug_count == 0 {
                // Never evict an INFO+ span to make room for a DEBUG span.
                dropped_counter.fetch_add(1, Ordering::Relaxed);
                return;
            }
            if let Some(pos) = recorded.iter().position(|existing| existing.is_debug) {
                let _ = recorded.remove(pos);
                *recorded_debug_count = recorded_debug_count.saturating_sub(1);
                dropped_counter.fetch_add(1, Ordering::Relaxed);
            } else {
                dropped_counter.fetch_add(1, Ordering::Relaxed);
                return;
            }
        } else if *recorded_debug_count > 0
            && let Some(pos) = recorded.iter().position(|existing| existing.is_debug)
        {
            // Evict the oldest DEBUG span before touching any INFO+ span.
            let _ = recorded.remove(pos);
            *recorded_debug_count = recorded_debug_count.saturating_sub(1);
            dropped_counter.fetch_add(1, Ordering::Relaxed);
        } else {
            let evicted = recorded.pop_front();
            if evicted.is_some_and(|item| item.is_debug) {
                *recorded_debug_count = recorded_debug_count.saturating_sub(1);
            }
            dropped_counter.fetch_add(1, Ordering::Relaxed);
        }
    }
    if record.is_debug {
        *recorded_debug_count = recorded_debug_count.saturating_add(1);
    }
    recorded.push_back(record);
    debug_assert!(recorded.len() <= max_recorded_spans);
}

fn build_otlp_resource_spans(spans: &[SpanRecord]) -> Vec<OtlpResourceSpans> {
    let mut otlp_spans = Vec::with_capacity(spans.len());
    for span in spans {
        let end_unix_ns = span.start_unix_ns.saturating_add(span.duration_us.saturating_mul(1_000));
        let mut attributes = Vec::with_capacity(span.fields.len().saturating_add(1));
        if !span.fields.contains_key("component") {
            attributes.push(OtlpKeyValue {
                key: "component".to_string(),
                value: OtlpAttributeValue {
                    string_value: span.component.clone(),
                },
            });
        }
        for (key, value) in &span.fields {
            attributes.push(OtlpKeyValue {
                key: key.clone(),
                value: OtlpAttributeValue {
                    string_value: value.clone(),
                },
            });
        }
        otlp_spans.push(OtlpSpan {
            trace_id: span.trace_id.clone(),
            span_id: span.span_id.clone(),
            parent_span_id: span.parent_span_id.clone(),
            name: span.name.clone(),
            kind: OTLP_SPAN_KIND_INTERNAL,
            start_time_unix_nano: span.start_unix_ns.to_string(),
            end_time_unix_nano: end_unix_ns.to_string(),
            attributes,
            status: OtlpStatus {
                code: span.status.to_otlp_code(),
            },
        });
    }

    vec![OtlpResourceSpans {
        resource: OtlpResource {
            attributes: vec![
                OtlpKeyValue {
                    key: "service.name".to_string(),
                    value: OtlpAttributeValue {
                        string_value: "mantle".to_string(),
                    },
                },
                OtlpKeyValue {
                    key: "mantle.trace.schema".to_string(),
                    value: OtlpAttributeValue {
                        string_value: OTEL_TRACE_SCHEMA_V1.to_string(),
                    },
                },
            ],
        },
        scope_spans: vec![OtlpScopeSpans {
            scope: OtlpScope {
                name: "crunch_store.observability".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
            spans: otlp_spans,
        }],
    }]
}

fn nearest_rank_p95(sorted_durations: &[u64]) -> u64 {
    if sorted_durations.is_empty() {
        return 0;
    }
    let n = sorted_durations.len();
    let rank = n.saturating_mul(95).saturating_add(99) / 100;
    let idx = rank.saturating_sub(1).min(n.saturating_sub(1));
    sorted_durations[idx]
}

fn current_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|dur| u64::try_from(dur.as_nanos()).ok())
        .unwrap_or(0)
}

fn generate_trace_id() -> String {
    let seq = TRACE_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let now_ns = current_unix_ns();
    let pid = std::process::id();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle.otel-trace-id.v1\0");
    hasher.update(&now_ns.to_le_bytes());
    hasher.update(&pid.to_le_bytes());
    hasher.update(&seq.to_le_bytes());
    let digest = hasher.finalize();
    let mut id_bytes = [0u8; 16];
    id_bytes.copy_from_slice(&digest.as_bytes()[..16]);
    if id_bytes.iter().all(|&b| b == 0) {
        id_bytes[15] = 1;
    }
    let hex = data_encoding::HEXLOWER.encode(&id_bytes);
    debug_assert_eq!(hex.len(), W3C_TRACE_ID_HEX_LEN);
    hex
}

fn derive_span_seed(trace_id: &str) -> u64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle.otel-span-seed.v1\0");
    hasher.update(trace_id.as_bytes());
    hasher.update(&std::process::id().to_le_bytes());
    let digest = hasher.finalize();
    let mut seed_bytes = [0u8; 8];
    seed_bytes.copy_from_slice(&digest.as_bytes()[..8]);
    u64::from_le_bytes(seed_bytes)
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn is_lower_hex(bytes: &[u8]) -> bool {
    bytes.iter().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_all_zero_hex(bytes: &[u8]) -> bool {
    bytes.iter().all(|&byte| byte == b'0')
}

fn parse_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn parse_hex_byte(hi: u8, lo: u8) -> Option<u8> {
    Some((parse_hex_nibble(hi)? << 4) | parse_hex_nibble(lo)?)
}

fn truncate_utf8(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tracing::instrument(
        name = "instrumented_child_stage",
        skip_all,
        fields(component = "crunch_store.ingest", batch_size = count)
    )]
    fn synthetic_instrumented_work(count: u64) -> u64 {
        std::thread::sleep(std::time::Duration::from_micros(50));
        count.saturating_mul(2)
    }

    #[test]
    fn w3c_traceparent_propagates_to_root_and_child_spans() {
        let incoming = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let parsed = parse_traceparent(incoming).expect("valid traceparent must parse");
        assert_eq!(parsed.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(parsed.parent_span_id.as_deref(), Some("00f067aa0ba902b7"));
        assert_eq!(parsed.trace_flags, 0x01);

        // Invalid headers must be rejected cleanly.
        assert!(parse_traceparent("00-00000000000000000000000000000000-00f067aa0ba902b7-01").is_none());
        assert!(parse_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01").is_none());
        assert!(parse_traceparent("01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01").is_none());
        assert!(parse_traceparent("invalid").is_none());

        let collector = ComponentSpanCollector::from_traceparent(Some(incoming));
        let subscriber = ComponentSpanSubscriber::new(collector.clone());

        tracing::subscriber::with_default(subscriber, || {
            let root = tracing::info_span!("adopt_root", component = "crunch_store.ingest");
            let _root_guard = root.enter();
            let child = tracing::info_span!("adopt_child", component = "crunch_store.ingest");
            let _child_guard = child.enter();
        });

        let spans = collector.recorded_spans_snapshot();
        assert_eq!(spans.len(), 2);

        let child_span = spans.iter().find(|s| s.name == "adopt_child").expect("child span");
        let root_span = spans.iter().find(|s| s.name == "adopt_root").expect("root span");

        assert_eq!(root_span.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(root_span.parent_span_id.as_deref(), Some("00f067aa0ba902b7"));
        assert_eq!(root_span.span_id.len(), W3C_SPAN_ID_HEX_LEN);

        assert_eq!(child_span.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(child_span.parent_span_id.as_deref(), Some(root_span.span_id.as_str()));
        assert_ne!(child_span.span_id, root_span.span_id);
        assert_eq!(
            collector.trace_context().format_child_traceparent(&child_span.span_id),
            format!("00-4bf92f3577b34da6a3ce929d0e0e4736-{}-01", child_span.span_id)
        );
    }

    #[test]
    fn bottleneck_aggregation_ranks_top_k_and_bounds_ring_overflow() {
        let mut synthetic_spans = Vec::new();
        let mut cursor_ns = 1_000_000_000u64;

        // 20 spans for "redb_commit" with durations 10..=200 us (step 10):
        // sum = 2100 us, max = 200 us, p95 (19th of 20) = 190 us.
        for i in 1..=20u64 {
            let dur_us = i * 10;
            synthetic_spans.push(SpanRecord {
                trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".to_string(),
                span_id: format!("{i:016x}"),
                parent_span_id: None,
                component: "crunch_store.ingest".to_string(),
                name: "redb_commit".to_string(),
                start_unix_ns: cursor_ns,
                duration_us: dur_us,
                fields: BTreeMap::new(),
                status: SpanStatus::Ok,
                is_debug: false,
            });
            cursor_ns = cursor_ns.saturating_add(dur_us * 1_000);
        }

        // 2 spans for "ref_index" with durations 500 us and 400 us:
        // sum = 900 us, max = 500 us, p95 = 500 us.
        for (idx, dur_us) in [500u64, 400u64].into_iter().enumerate() {
            synthetic_spans.push(SpanRecord {
                trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".to_string(),
                span_id: format!("{:016x}", 100 + idx),
                parent_span_id: None,
                component: "crunch_store.ingest".to_string(),
                name: "ref_index".to_string(),
                start_unix_ns: cursor_ns,
                duration_us: dur_us,
                fields: BTreeMap::new(),
                status: SpanStatus::Ok,
                is_debug: false,
            });
            cursor_ns = cursor_ns.saturating_add(dur_us * 1_000);
        }

        let report = summarize_component_bottlenecks(&synthetic_spans);
        assert_eq!(report.total_spans, 22);
        assert_eq!(report.wall_us, 3_000);
        assert_eq!(report.total_span_us, 3_000);
        assert_eq!(report.bottlenecks.len(), 2);

        let top1 = &report.bottlenecks[0];
        assert_eq!(top1.component, "crunch_store.ingest");
        assert_eq!(top1.name, "redb_commit");
        assert_eq!(top1.count, 20);
        assert_eq!(top1.total_us, 2_100);
        assert_eq!(top1.max_us, 200);
        assert_eq!(top1.p95_us, 190);
        assert!((top1.pct_of_wall - 70.0).abs() < 0.01);

        let top2 = &report.bottlenecks[1];
        assert_eq!(top2.name, "ref_index");
        assert_eq!(top2.count, 2);
        assert_eq!(top2.total_us, 900);
        assert_eq!(top2.max_us, 500);
        assert_eq!(top2.p95_us, 500);
        assert!((top2.pct_of_wall - 30.0).abs() < 0.01);

        assert_eq!(report.top_k(1).len(), 1);
        assert_eq!(report.top_k(1)[0].name, "redb_commit");

        // Verify MAX_RECORDED_SPANS bounded ring eviction + dropped_spans counter.
        let collector = ComponentSpanCollector::new();
        assert_eq!(collector.max_recorded_spans(), MAX_RECORDED_SPANS);
        let overflow_count = 37usize;
        for idx in 0..(MAX_RECORDED_SPANS + overflow_count) {
            collector.record_span(SpanRecord {
                trace_id: collector.trace_context().trace_id.clone(),
                span_id: format!("{:016x}", idx + 1),
                parent_span_id: None,
                component: "crunch_store.ingest".to_string(),
                name: format!("span_{idx}"),
                start_unix_ns: 1_000_000 + u64::try_from(idx).unwrap_or(0) * 1_000,
                duration_us: 1,
                fields: BTreeMap::new(),
                status: SpanStatus::Ok,
                is_debug: false,
            });
        }
        let retained = collector.recorded_spans_snapshot();
        assert_eq!(retained.len(), MAX_RECORDED_SPANS);
        assert_eq!(collector.dropped_spans(), u64::try_from(overflow_count).unwrap_or(u64::MAX));
        assert_eq!(retained[0].name, format!("span_{overflow_count}"));
        assert_eq!(retained[MAX_RECORDED_SPANS - 1].name, format!("span_{}", MAX_RECORDED_SPANS + overflow_count - 1));
    }

    #[test]
    fn live_tracing_instrument_capture_and_atomic_json_export_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_path = dir.path().join("mantle-trace.json");

        // Path traversal must be rejected before any write.
        let traversal = dir.path().join("..").join("escape.json");
        assert!(validate_trace_output_path(&traversal).is_err());

        let incoming = "00-0123456789abcdef0123456789abcdef-fedcba9876543210-01";
        let collector = ComponentSpanCollector::from_traceparent(Some(incoming));
        let subscriber = ComponentSpanSubscriber::new(collector.clone());

        tracing::subscriber::with_default(subscriber, || {
            let parent = tracing::info_span!(
                "live_pipeline_stage",
                component = "crunch_store.ingest",
                stage = "adopt",
                items = 3u64
            );
            let _entered = parent.enter();
            let doubled = synthetic_instrumented_work(3);
            assert_eq!(doubled, 6);
        });

        let written = collector.export_trace_json_atomic(&out_path).expect("atomic JSON trace export must succeed");
        assert_eq!(written.schema, OTEL_TRACE_SCHEMA_V1);
        assert_eq!(written.trace_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(written.parent_span_id.as_deref(), Some("fedcba9876543210"));
        assert_eq!(written.recorded_spans, 2);
        assert_eq!(written.dropped_spans, 0);

        let raw_json = fs::read_to_string(&out_path).expect("read exported trace json");
        let decoded: OtelTraceExport = serde_json::from_str(&raw_json).expect("decode exported trace json");
        assert_eq!(decoded.schema, OTEL_TRACE_SCHEMA_V1);
        assert_eq!(decoded.spans.len(), 2);
        assert_eq!(decoded.resource_spans.len(), 1);
        assert_eq!(decoded.resource_spans[0].scope_spans[0].spans.len(), 2);

        let child = decoded
            .spans
            .iter()
            .find(|span| span.name == "instrumented_child_stage")
            .expect("instrumented child span");
        let parent = decoded.spans.iter().find(|span| span.name == "live_pipeline_stage").expect("live parent span");

        assert_eq!(child.component, "crunch_store.ingest");
        assert_eq!(child.fields.get("batch_size").map(String::as_str), Some("3"));
        assert_eq!(child.parent_span_id.as_deref(), Some(parent.span_id.as_str()));
        assert_eq!(parent.fields.get("stage").map(String::as_str), Some("adopt"));
        assert_eq!(parent.parent_span_id.as_deref(), Some("fedcba9876543210"));
        assert_eq!(decoded.bottleneck_report.total_spans, 2);
        assert!(!decoded.bottleneck_report.bottlenecks.is_empty());

        let summary_text = format_bottleneck_summary(&decoded.bottleneck_report, 5);
        assert!(summary_text.contains("crunch_store.ingest.instrumented_child_stage"));
    }

    #[test]
    fn otel_trace_guard_flushes_on_drop_and_fails_open_on_unwritable_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_path = dir.path().join("guard-flush.json");
        let collector = ComponentSpanCollector::new();
        let subscriber = ComponentSpanSubscriber::new(collector.clone());

        {
            let _guard = OtelTraceGuard::new(collector.clone(), Some(out_path.clone()), false);
            tracing::subscriber::with_default(subscriber, || {
                let span = tracing::info_span!("guard_drop_span", component = "crunch_store.ingest");
                let _entered = span.enter();
            });
        }

        let raw_json = fs::read_to_string(&out_path).expect("guard drop must flush trace json");
        let decoded: OtelTraceExport = serde_json::from_str(&raw_json).expect("decode guard trace json");
        assert_eq!(decoded.schema, OTEL_TRACE_SCHEMA_V1);
        assert_eq!(decoded.recorded_spans, 1);
        assert_eq!(decoded.spans[0].name, "guard_drop_span");

        // Fail-open when target directory does not exist (must not panic on drop).
        let bad_path = dir.path().join("nonexistent-dir").join("trace.json");
        let bad_guard = OtelTraceGuard::new(collector, Some(bad_path.clone()), false);
        drop(bad_guard);
        assert!(!bad_path.exists());
    }

    #[test]
    fn debug_span_flood_never_evicts_recorded_info_spans() {
        let collector = ComponentSpanCollector::new();
        let subscriber = ComponentSpanSubscriber::new(collector.clone());

        tracing::subscriber::with_default(subscriber, || {
            for stage in ["build_linux", "finish_build", "export"] {
                let span = tracing::info_span!("pipeline_stage", component = "crunch_pipeline", stage = stage);
                let _guard = span.enter();
            }
            for idx in 0..10_000u64 {
                let span = tracing::debug_span!("noisy_castore_op", component = "snix_castore", idx = idx);
                let _guard = span.enter();
            }
        });

        let retained = collector.recorded_spans_snapshot();
        assert_eq!(retained.len(), MAX_RECORDED_SPANS);
        assert_eq!(collector.dropped_spans(), u64::try_from(10_003 - MAX_RECORDED_SPANS).unwrap_or(u64::MAX));

        let retained_stages: Vec<&str> = retained
            .iter()
            .filter(|s| !s.is_debug && s.name == "pipeline_stage")
            .filter_map(|s| s.fields.get("stage").map(String::as_str))
            .collect();
        assert_eq!(retained_stages, vec!["build_linux", "finish_build", "export"]);

        // When the buffer is 100% full of INFO+ spans, incoming DEBUG spans are dropped
        // without touching any INFO+ span.
        let small = ComponentSpanCollector::with_capacity(None, 4);
        let small_sub = ComponentSpanSubscriber::new(small.clone());
        tracing::subscriber::with_default(small_sub, || {
            for i in 0..4u64 {
                let span = tracing::info_span!("keep_info", idx = i);
                let _g = span.enter();
            }
            for i in 0..50u64 {
                let span = tracing::debug_span!("drop_debug", idx = i);
                let _g = span.enter();
            }
        });
        let small_retained = small.recorded_spans_snapshot();
        assert_eq!(small_retained.len(), 4);
        assert!(small_retained.iter().all(|s| !s.is_debug && s.name == "keep_info"));
        assert_eq!(small.dropped_spans(), 50);

        // When an INFO+ span arrives at capacity and DEBUG spans are present,
        // the oldest DEBUG span is evicted before any INFO+ span.
        let mixed = ComponentSpanCollector::with_capacity(None, 4);
        let mixed_sub = ComponentSpanSubscriber::new(mixed.clone());
        tracing::subscriber::with_default(mixed_sub, || {
            {
                let s = tracing::info_span!("info_1");
                let _g = s.enter();
            }
            {
                let s = tracing::debug_span!("debug_1");
                let _g = s.enter();
            }
            {
                let s = tracing::info_span!("info_2");
                let _g = s.enter();
            }
            {
                let s = tracing::debug_span!("debug_2");
                let _g = s.enter();
            }
            {
                let s = tracing::info_span!("info_3");
                let _g = s.enter();
            }
        });
        let mixed_retained = mixed.recorded_spans_snapshot();
        let mixed_names: Vec<&str> = mixed_retained.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(mixed_names, vec!["info_1", "info_2", "debug_2", "info_3"]);
        assert_eq!(mixed.dropped_spans(), 1);
    }

    #[test]
    fn active_debug_span_flood_reserves_headroom_for_info_spans() {
        let collector = ComponentSpanCollector::new();
        let subscriber = ComponentSpanSubscriber::new(collector.clone());

        tracing::subscriber::with_default(subscriber, || {
            // Saturate active spans with noisy DEBUG spans beyond MAX_ACTIVE_SPANS.
            let mut open_debug_spans = Vec::with_capacity(MAX_ACTIVE_SPANS + 128);
            for idx in 0..(MAX_ACTIVE_SPANS + 128) {
                open_debug_spans.push(tracing::debug_span!("open_noisy_debug", idx = idx));
            }

            // While DEBUG spans are still active, INFO+ pipeline spans must still
            // be admitted into the reserved headroom and recorded cleanly.
            for stage in ["build_linux", "finish_build", "export"] {
                let span = tracing::info_span!("outer_pipeline", component = "crunch_pipeline", stage = stage);
                let _guard = span.enter();
            }

            // Drop the held DEBUG spans now so they close too.
            drop(open_debug_spans);
        });

        let retained = collector.recorded_spans_snapshot();
        let retained_stages: Vec<&str> = retained
            .iter()
            .filter(|s| !s.is_debug && s.name == "outer_pipeline")
            .filter_map(|s| s.fields.get("stage").map(String::as_str))
            .collect();
        assert_eq!(retained_stages, vec!["build_linux", "finish_build", "export"]);
        assert!(
            collector.dropped_spans() >= u64::try_from(ACTIVE_SPAN_INFO_HEADROOM + 128).unwrap_or(0),
            "expected excess active DEBUG spans to be dropped, got {}",
            collector.dropped_spans()
        );
    }
}
