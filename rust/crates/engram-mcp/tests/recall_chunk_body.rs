//! Regression for issue #317: chunked documents must return their section
//! bodies, not the file-level `key_sentences` copied onto every chunk.
//!
//! The fixture is synthetic: it models the 0058 plan shape (two distinct
//! sections, identical file-level `key_sentences`) without committing content
//! captured from the live bank. Sentinel tokens make the assertions explicit.

use engram_mcp::shaping::{
    normalize_recall_result, normalize_recall_result_with_mode, RecallSummaryMode,
};
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/recall_0058_plan_sections.json"))
        .expect("0058 plan fixture is valid JSON")
}

#[test]
fn two_0058_plan_sections_return_distinct_bodies() {
    let normalized = normalize_recall_result(fixture());
    let results = normalized["structuredContent"]["results"]
        .as_array()
        .expect("normalized results");

    assert_eq!(results.len(), 2, "both plan sections stay in the response");
    let envelope = results[0]["summary"].as_str().expect("envelope body");
    let owners = results[1]["summary"].as_str().expect("owner body");

    assert_ne!(
        envelope, owners,
        "distinct sections must not collapse to the same file-level summary"
    );
    assert!(envelope.starts_with("SECTION_ENVELOPE"), "got: {envelope}");
    assert!(owners.starts_with("SECTION_OWNER"), "got: {owners}");
    assert!(
        !envelope.contains("FILE_LEVEL_SUMMARY_SENTINEL")
            && !owners.contains("FILE_LEVEL_SUMMARY_SENTINEL"),
        "the file-level summary must not mask either section"
    );
}

#[test]
fn explicit_key_sentences_mode_remains_a_fallback_when_text_is_absent() {
    let mut payload = fixture();
    for result in payload["structuredContent"]["results"]
        .as_array_mut()
        .expect("fixture results")
    {
        result
            .as_object_mut()
            .expect("record object")
            .remove("text");
    }

    let default = normalize_recall_result(payload.clone());
    assert!(
        default["structuredContent"]["results"][0]
            .get("summary")
            .is_none(),
        "default chunk mode must not fall back to file-level key_sentences"
    );

    let explicit = normalize_recall_result_with_mode(payload, RecallSummaryMode::KeySentences);
    let summaries: Vec<&str> = explicit["structuredContent"]["results"]
        .as_array()
        .expect("explicit results")
        .iter()
        .map(|result| result["summary"].as_str().expect("fallback summary"))
        .collect();
    assert_eq!(summaries[0], summaries[1]);
    assert!(
        summaries[0].starts_with("FILE_LEVEL_SUMMARY_SENTINEL"),
        "explicit mode returns the file-level summary: {}",
        summaries[0]
    );
}
