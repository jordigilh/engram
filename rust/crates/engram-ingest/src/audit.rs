//! Append-only audit events for ingestion rejections (issue #263 / C5).
//!
//! A rejected PDF aborts the whole source snapshot so the manifest is never
//! partially applied. The operator still needs durable evidence of the event
//! (NIST AU-2/AU-3/AU-12; ASVS 16.3.3/16.3.4): what happened, when, where,
//! which source and file, the rejected bytes' SHA-256, and an error class.
//!
//! [`IngestEvent`] is persisted in `engram_ingest.ingest_events` by the store
//! layer. [`IngestEvent::log_json`] is the same record as one structured JSON
//! line on stderr; JSON encoding prevents log injection (ASVS 16.4.1).
//! [`AuditMetrics`] exposes a Prometheus counter so scraper-side alerting does
//! not have to parse logs.

use std::collections::BTreeMap;
use std::sync::Mutex;

use chrono::{DateTime, Duration as ChronoDuration, Utc};

use crate::hashing::ContentHash;

/// Event type for a rejected document (parse failure or over the size cap).
pub const EVENT_DOCUMENT_REJECTED: &str = "document_rejected";
/// Event type for a whole-source skip that is not a parse rejection.
pub const EVENT_SOURCE_SKIPPED: &str = "source_skipped";

/// Bound on stored/logged detail so a crafted parser message cannot fill the
/// audit table or dominate a log line. Error classes remain exact.
pub const MAX_DETAIL_BYTES: usize = 512;

/// One audit record, ready to persist and to log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestEvent {
    pub event_type: &'static str,
    /// Path relative to the source root; the root itself lives on the source
    /// row, so audit readers never need an absolute deployment path.
    pub relative_path: Option<String>,
    pub content_sha256: Option<ContentHash>,
    pub size_bytes: Option<i64>,
    /// Stable lowercase taxonomy, for example `pdf_parse` or `pdf_too_large`.
    pub error_class: &'static str,
    pub detail: String,
}

impl IngestEvent {
    /// A rejected PDF with the hash of the bytes as they were read.
    pub fn rejected_pdf(
        relative_path: impl Into<String>,
        content_sha256: ContentHash,
        size_bytes: i64,
        error_class: &'static str,
        detail: &str,
    ) -> Self {
        Self {
            event_type: EVENT_DOCUMENT_REJECTED,
            relative_path: Some(relative_path.into()),
            content_sha256: Some(content_sha256),
            size_bytes: Some(size_bytes),
            error_class,
            detail: bounded_detail(detail),
        }
    }

    /// A rejected PDF that failed before its bytes were read (size cap), so
    /// there is no content hash to record.
    pub fn rejected_pdf_unread(
        relative_path: impl Into<String>,
        size_bytes: i64,
        error_class: &'static str,
        detail: &str,
    ) -> Self {
        Self {
            event_type: EVENT_DOCUMENT_REJECTED,
            relative_path: Some(relative_path.into()),
            content_sha256: None,
            size_bytes: Some(size_bytes),
            error_class,
            detail: bounded_detail(detail),
        }
    }

    /// One structured JSON log line. JSON escaping encodes newlines and other
    /// control characters, so a parser message or path cannot forge a record.
    pub fn log_json(
        &self,
        project: &str,
        tag: &str,
        root: &str,
        occurred_at: DateTime<Utc>,
    ) -> String {
        serde_json::json!({
            "event": "ingest_audit",
            "event_type": self.event_type,
            "project": project,
            "tag": tag,
            "root": root,
            "path": self.relative_path,
            "content_sha256": self.content_sha256.map(ContentHash::to_hex),
            "size_bytes": self.size_bytes,
            "error_class": self.error_class,
            "detail": self.detail,
            "occurred_at": occurred_at.to_rfc3339(),
        })
        .to_string()
    }
}

/// Truncate on a UTF-8 boundary and mark the cut. Bounded detail keeps the
/// audit row small without dropping the error class or identity fields.
pub fn bounded_detail(value: &str) -> String {
    if value.len() <= MAX_DETAIL_BYTES {
        return value.to_string();
    }
    let mut end = MAX_DETAIL_BYTES;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

/// UTC cutoff for a retention window. `None` means the requested window falls
/// outside Chrono's representable range; callers must reject it instead of
/// panicking in the subtraction (issue #263 review).
pub fn retention_cutoff(now: DateTime<Utc>, days: u32) -> Option<DateTime<Utc>> {
    now.checked_sub_signed(ChronoDuration::days(i64::from(days)))
}

/// Per-process counters by `(event_type, error_class)`.
#[derive(Debug, Default)]
pub struct AuditMetrics {
    counts: Mutex<BTreeMap<(&'static str, &'static str), u64>>,
}

impl AuditMetrics {
    pub fn record(&self, event_type: &'static str, error_class: &'static str) {
        let mut counts = self.counts.lock().expect("audit metrics lock");
        *counts.entry((event_type, error_class)).or_insert(0) += 1;
    }

    pub fn count(&self, event_type: &str, error_class: &str) -> u64 {
        let counts = self.counts.lock().expect("audit metrics lock");
        counts
            .iter()
            .find(|((recorded_type, recorded_class), _)| {
                *recorded_type == event_type && *recorded_class == error_class
            })
            .map(|(_, count)| *count)
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.counts.lock().expect("audit metrics lock").is_empty()
    }

    /// Prometheus text for the counters recorded in this process.
    pub fn prometheus(&self) -> String {
        let counts = self.counts.lock().expect("audit metrics lock");
        let mut output = String::from(
            "# HELP engram_ingest_audit_events_total Ingest audit events by type and error class.\n\
             # TYPE engram_ingest_audit_events_total counter\n",
        );
        for ((event_type, error_class), count) in counts.iter() {
            output.push_str(&counter_line(event_type, error_class, *count));
        }
        output
    }

    /// The current counter line for one event class, for log-based monitoring
    /// between process starts/shutdowns.
    pub fn prometheus_counter_line(
        &self,
        event_type: &'static str,
        error_class: &'static str,
    ) -> Option<String> {
        let count = self.count(event_type, error_class);
        (count > 0).then(|| counter_line(event_type, error_class, count))
    }
}

fn counter_line(event_type: &str, error_class: &str, count: u64) -> String {
    format!(
        "engram_ingest_audit_events_total{{event_type=\"{event_type}\",error_class=\"{error_class}\"}} {count}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_is_bounded_on_a_character_boundary() {
        let long = format!("{}é", "x".repeat(MAX_DETAIL_BYTES - 1));
        let bounded = bounded_detail(&long);
        assert!(bounded.len() <= MAX_DETAIL_BYTES + '…'.len_utf8());
        assert!(bounded.ends_with('…'));
        assert!(bounded.is_char_boundary(bounded.len()));
        assert_eq!(bounded_detail("short"), "short");
    }

    #[test]
    fn json_log_encodes_injection_and_identity_fields() {
        let event = IngestEvent::rejected_pdf(
            "docs/evil\nforged.pdf",
            ContentHash::of(b"not a pdf"),
            9,
            "pdf_parse",
            "cannot extract PDF text: bad\n{\"event\":\"forged\"}",
        );
        let line = event.log_json(
            "example",
            "repo",
            "/srv/docs",
            DateTime::parse_from_rfc3339("2026-11-28T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        );
        assert!(!line.contains('\n'), "{line}");
        let value: serde_json::Value = serde_json::from_str(&line).expect("valid json");
        assert_eq!(value["event_type"], EVENT_DOCUMENT_REJECTED);
        assert_eq!(value["path"], "docs/evil\nforged.pdf");
        assert_eq!(
            value["content_sha256"],
            ContentHash::of(b"not a pdf").to_hex()
        );
        assert_eq!(value["size_bytes"], 9);
        assert_eq!(value["error_class"], "pdf_parse");
        assert_eq!(value["occurred_at"], "2026-11-28T00:00:00+00:00");
    }

    #[test]
    fn retention_cutoff_rejects_out_of_range_windows() {
        let now = DateTime::parse_from_rfc3339("2026-11-28T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            retention_cutoff(now, 90),
            Some(now - ChronoDuration::days(90))
        );
        assert_eq!(retention_cutoff(now, u32::MAX), None);
    }

    #[test]
    fn unread_rejection_has_no_hash() {
        let event =
            IngestEvent::rejected_pdf_unread("huge.pdf", i64::MAX, "pdf_too_large", "above limit");
        assert_eq!(event.content_sha256, None);
        assert_eq!(event.size_bytes, Some(i64::MAX));
        assert_eq!(event.event_type, EVENT_DOCUMENT_REJECTED);
    }

    #[test]
    fn metrics_are_counted_and_rendered() {
        let metrics = AuditMetrics::default();
        assert!(metrics
            .prometheus()
            .contains("# TYPE engram_ingest_audit_events_total counter"));
        metrics.record(EVENT_DOCUMENT_REJECTED, "pdf_parse");
        metrics.record(EVENT_DOCUMENT_REJECTED, "pdf_parse");
        metrics.record(EVENT_DOCUMENT_REJECTED, "pdf_too_large");
        assert_eq!(metrics.count(EVENT_DOCUMENT_REJECTED, "pdf_parse"), 2);
        assert_eq!(metrics.count(EVENT_DOCUMENT_REJECTED, "absent"), 0);
        let rendered = metrics.prometheus();
        assert!(rendered.contains(
            "engram_ingest_audit_events_total{event_type=\"document_rejected\",error_class=\"pdf_parse\"} 2"
        ));
        assert!(rendered.contains("error_class=\"pdf_too_large\"} 1"));
        assert_eq!(
            metrics.prometheus_counter_line(EVENT_DOCUMENT_REJECTED, "pdf_parse"),
            Some(
                "engram_ingest_audit_events_total{event_type=\"document_rejected\",error_class=\"pdf_parse\"} 2\n"
                    .to_string()
            )
        );
        assert_eq!(
            metrics.prometheus_counter_line(EVENT_SOURCE_SKIPPED, "absent"),
            None
        );
    }
}
