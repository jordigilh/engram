//! Parity against frozen fixtures produced by the Python docs flow
//! (Python 3.14.6, sklearn 1.9.1, networkx 3.7). See `fixtures/README.md`.

use std::collections::BTreeMap;

use engram_ingest::{
    analyze, document_base_id, plan_document, split_markdown_sections, stable_section_key,
    synthesize_document,
};
use serde::Deserialize;

const GOLDENS: &str = include_str!("../fixtures/goldens.json");

#[derive(Debug, Deserialize)]
struct Goldens {
    provenance: Provenance,
    base_ids: Vec<BaseIdCase>,
    chunking: Vec<ChunkingCase>,
    documents: Vec<DocumentCase>,
    synthesis: Vec<SynthesisCase>,
}

#[derive(Debug, Deserialize)]
struct Provenance {
    python: String,
    sklearn: String,
    networkx: String,
}

#[derive(Debug, Deserialize)]
struct BaseIdCase {
    source_tag: String,
    relative: String,
    expected: String,
}

#[derive(Debug, Deserialize)]
struct ChunkingCase {
    name: String,
    content: String,
    chunk_size: usize,
    chunk_overlap: usize,
    expected: Vec<(String, String)>,
}

#[derive(Debug, Deserialize)]
struct DocumentCase {
    name: String,
    source_tag: String,
    relative: String,
    content: String,
    timestamp: Option<String>,
    expected: Vec<ExpectedCall>,
}

#[derive(Debug, Deserialize)]
struct ExpectedCall {
    document_id: String,
    content: String,
    metadata: BTreeMap<String, String>,
    tags: Vec<String>,
    timestamp: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SynthesisCase {
    name: String,
    doc_id: String,
    text: String,
    expected: ExpectedSynthesis,
}

#[derive(Debug, Deserialize)]
struct ExpectedSynthesis {
    key_sentences: Vec<String>,
    keywords: Vec<String>,
    stats: ExpectedStats,
    analysis: ExpectedAnalysis,
}

#[derive(Debug, Deserialize)]
struct ExpectedStats {
    n_sentences: usize,
    source_chars: usize,
    coverage_chars: usize,
}

#[derive(Debug, Deserialize)]
struct ExpectedAnalysis {
    sentences: Vec<String>,
    vocabulary: Vec<String>,
    n_keep: usize,
    tfidf: Vec<Vec<f64>>,
    row_sums: Vec<f64>,
    ranks: Vec<f64>,
    keyword_scores: Vec<f64>,
    key_indices: Vec<usize>,
    keyword_indices: Vec<usize>,
    empty_vocabulary: bool,
}

fn goldens() -> Goldens {
    let goldens: Goldens = serde_json::from_str(GOLDENS).expect("goldens parse");
    assert!(
        goldens.provenance.python.starts_with("3.14"),
        "goldens were generated with Python {}, expected 3.14.x",
        goldens.provenance.python
    );
    assert_eq!(goldens.provenance.sklearn, "1.9.1");
    assert_eq!(goldens.provenance.networkx, "3.7");
    goldens
}

fn assert_close(actual: &[f64], expected: &[f64], tolerance: f64, context: &str) {
    assert_eq!(actual.len(), expected.len(), "length mismatch: {context}");
    for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
        let difference = (actual - expected).abs();
        assert!(
            difference <= tolerance,
            "{context}[{index}] differs: actual={actual} expected={expected} diff={difference}"
        );
    }
}

#[test]
fn base_ids_match_python() {
    for case in goldens().base_ids {
        assert_eq!(
            document_base_id(&case.source_tag, &case.relative),
            case.expected,
            "base id for {} / {}",
            case.source_tag,
            case.relative
        );
    }
}

#[test]
fn chunking_matches_python() {
    for case in goldens().chunking {
        assert_eq!(
            split_markdown_sections(&case.content, case.chunk_size, case.chunk_overlap),
            case.expected,
            "chunking case {}",
            case.name
        );
    }
}

#[test]
fn document_plans_match_python() {
    for case in goldens().documents {
        let calls = plan_document(
            &case.source_tag,
            &case.relative,
            &case.content,
            case.timestamp.clone(),
        )
        .unwrap();
        assert_eq!(calls.len(), case.expected.len(), "case {}", case.name);
        for (actual, expected) in calls.iter().zip(&case.expected) {
            assert_eq!(
                actual.document_id, expected.document_id,
                "case {}",
                case.name
            );
            assert_eq!(actual.content, expected.content, "case {}", case.name);
            assert_eq!(actual.metadata, expected.metadata, "case {}", case.name);
            assert_eq!(actual.tags, expected.tags, "case {}", case.name);
            assert_eq!(actual.timestamp, expected.timestamp, "case {}", case.name);
        }
    }
}

fn chunk_key_containing<'a>(chunks: &'a [(String, String)], marker: &str) -> &'a str {
    &chunks
        .iter()
        .rev()
        .find(|(_, text)| text.contains(marker))
        .unwrap_or_else(|| panic!("no chunk contains {marker}"))
        .0
}

fn ordinal_after(key: &str, prefix: &str) -> usize {
    key.strip_prefix(prefix)
        .and_then(|suffix| suffix.parse().ok())
        .unwrap_or_else(|| panic!("{key:?} does not start with {prefix:?} followed by a number"))
}

/// #259 / G1: heading-less documents keep the Python positional keys, so an
/// edit renumbers them. The accepted exception is explicit and pinned here:
/// the base id stays stable, while the same logical line can move from one
/// `chunk{i}` to another. An edit outside a heading section leaves that
/// section's heading-derived key stable.
#[test]
fn headingless_chunk_ids_renumber_but_heading_ids_stay_stable() {
    let body: String = (0..240)
        .map(|index| format!("MARKER-{index:03} line content for positional chunking\n"))
        .collect();
    let shift = "inserted preface line\n".repeat(60);
    assert!(shift.len() > 800, "the edit must cross a chunk boundary");

    let before = split_markdown_sections(&body, 800, 200);
    let after = split_markdown_sections(&format!("{shift}\n{body}"), 800, 200);
    assert!(before.len() > 3 && after.len() > before.len());
    let before_key = chunk_key_containing(&before, "MARKER-120");
    let after_key = chunk_key_containing(&after, "MARKER-120");
    assert_ne!(
        before_key, after_key,
        "heading-less positional keys are expected to renumber after an edit"
    );
    assert!(
        ordinal_after(after_key, "chunk") > ordinal_after(before_key, "chunk"),
        "the same line must move to a later positional chunk: {before_key} -> {after_key}"
    );

    let heading_before =
        split_markdown_sections(&format!("Preamble.\n\n## Stable\n\n{body}"), 800, 200);
    let heading_after =
        split_markdown_sections(&format!("{shift}\n\n## Stable\n\n{body}"), 800, 200);
    assert_eq!(
        chunk_key_containing(&heading_before, "MARKER-120"),
        chunk_key_containing(&heading_after, "MARKER-120"),
        "an edit outside the section must not change the heading-derived key"
    );
}

/// #259 / G1: `-part{n}` is positional even under a stable heading key, so an
/// edit inside an oversized section can move the same logical line to another
/// part. The heading-derived prefix stays stable; the ordinal suffix does not.
#[test]
fn heading_part_suffixes_are_positional_inside_an_oversized_section() {
    let body: String = (0..240)
        .map(|index| format!("MARKER-{index:03} line content for oversized sections\n"))
        .collect();
    let insertion = "inserted inside the section\n".repeat(60);
    let before = split_markdown_sections(&format!("Preamble.\n\n## Stable\n\n{body}"), 800, 200);
    let after = split_markdown_sections(
        &format!("Preamble.\n\n## Stable\n\n{insertion}\n{body}"),
        800,
        200,
    );
    let heading_key = stable_section_key("## Stable");
    let before_key = chunk_key_containing(&before, "MARKER-120");
    let after_key = chunk_key_containing(&after, "MARKER-120");
    assert!(before_key.starts_with(&heading_key));
    assert!(after_key.starts_with(&heading_key));
    let part_prefix = format!("{heading_key}-part");
    assert!(
        ordinal_after(after_key, &part_prefix) > ordinal_after(before_key, &part_prefix),
        "the same line must move to a later hashed-section part: {before_key} -> {after_key}"
    );
}

/// #259 / G1: the empty-key first section uses bare `part{n}` (no heading
/// prefix), so an edit inside that section moves the same line to a later
/// part. This covers a leading heading without a preamble; the oversized-
/// preamble case is pinned by `oversized_preamble_part_suffixes_are_positional`.
#[test]
fn empty_key_part_suffixes_are_positional() {
    let body: String = (0..240)
        .map(|index| format!("MARKER-{index:03} line content for empty-key parts\n"))
        .collect();
    let insertion = "inserted inside the first section\n".repeat(60);
    let before = split_markdown_sections(&format!("# Stable\n\n{body}"), 800, 200);
    let after = split_markdown_sections(&format!("# Stable\n\n{insertion}\n{body}"), 800, 200);
    let before_key = chunk_key_containing(&before, "MARKER-120");
    let after_key = chunk_key_containing(&after, "MARKER-120");
    assert!(
        ordinal_after(after_key, "part") > ordinal_after(before_key, "part"),
        "the same line must move to a later empty-key part: {before_key} -> {after_key}"
    );
}

/// #259 / G1: an oversized non-empty preamble also carries the empty key and
/// uses bare `part{n}` keys, so it follows the same positional rule.
#[test]
fn oversized_preamble_part_suffixes_are_positional() {
    let preamble: String = (0..240)
        .map(|index| format!("MARKER-{index:03} line content for oversized preamble\n"))
        .collect();
    let insertion = "inserted inside the preamble\n".repeat(60);
    let section = "## Stable\n\nShort section.\n";
    let before = split_markdown_sections(&format!("{preamble}\n{section}"), 800, 200);
    let after = split_markdown_sections(&format!("{insertion}\n{preamble}\n{section}"), 800, 200);
    let before_key = chunk_key_containing(&before, "MARKER-120");
    let after_key = chunk_key_containing(&after, "MARKER-120");
    assert!(
        ordinal_after(after_key, "part") > ordinal_after(before_key, "part"),
        "the same line must move to a later preamble part: {before_key} -> {after_key}"
    );
}

/// #259 / G1: the first heading carries the bare key only when there is no
/// non-empty preamble. Removing the preamble changes a hashed heading section
/// (including its `-part{n}` suffixes) to the empty-key form.
#[test]
fn first_heading_key_changes_when_preamble_is_removed() {
    let body: String = (0..240)
        .map(|index| format!("MARKER-{index:03} line content for first-heading keys\n"))
        .collect();
    let with_preamble =
        split_markdown_sections(&format!("Preamble.\n\n## Stable\n\n{body}"), 800, 200);
    let without_preamble = split_markdown_sections(&format!("## Stable\n\n{body}"), 800, 200);
    let heading_key = stable_section_key("## Stable");
    let before_key = chunk_key_containing(&with_preamble, "MARKER-120");
    let after_key = chunk_key_containing(&without_preamble, "MARKER-120");
    assert!(
        before_key.starts_with(&format!("{heading_key}-part")),
        "the first heading under a preamble must use its hashed part key: {before_key}"
    );
    assert!(
        after_key.starts_with("part"),
        "the first heading without a preamble must use the bare part key: {after_key}"
    );
    assert_ne!(before_key, after_key);
}

#[test]
fn synthesis_matches_python() {
    for case in goldens().synthesis {
        let actual = synthesize_document(&case.doc_id, &case.text)
            .unwrap_or_else(|error| panic!("case {}: {error}", case.name));
        assert_eq!(
            actual.key_sentences, case.expected.key_sentences,
            "key sentences for {}",
            case.name
        );
        assert_eq!(
            actual.keywords, case.expected.keywords,
            "keywords for {}",
            case.name
        );
        assert_eq!(actual.stats.n_sentences, case.expected.stats.n_sentences);
        assert_eq!(actual.stats.source_chars, case.expected.stats.source_chars);
        assert_eq!(
            actual.stats.coverage_chars,
            case.expected.stats.coverage_chars
        );
    }
}

#[test]
fn synthesis_intermediates_match_python() {
    for case in goldens().synthesis {
        let expected = case.expected.analysis;
        let actual =
            analyze(&case.text).unwrap_or_else(|error| panic!("case {}: {error}", case.name));
        let context = &case.name;

        assert_eq!(actual.sentences, expected.sentences, "sentences: {context}");
        assert_eq!(actual.vocabulary, expected.vocabulary, "vocab: {context}");
        assert_eq!(actual.n_keep, expected.n_keep, "n_keep: {context}");
        assert_eq!(
            actual.empty_vocabulary, expected.empty_vocabulary,
            "empty vocab: {context}"
        );
        assert_eq!(actual.key_indices, expected.key_indices, "keys: {context}");
        assert_eq!(
            actual.keyword_indices, expected.keyword_indices,
            "keywords: {context}"
        );
        assert_eq!(actual.tfidf.len(), expected.tfidf.len(), "rows: {context}");
        for (row, (actual, expected)) in actual.tfidf.iter().zip(&expected.tfidf).enumerate() {
            let expected_sparse: Vec<(usize, f64)> = expected
                .iter()
                .enumerate()
                .filter(|(_, value)| **value != 0.0)
                .map(|(index, value)| (index, *value))
                .collect();
            assert_eq!(
                actual.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
                expected_sparse
                    .iter()
                    .map(|(index, _)| *index)
                    .collect::<Vec<_>>(),
                "{context} tfidf columns row {row}"
            );
            assert_close(
                &actual.iter().map(|(_, value)| *value).collect::<Vec<_>>(),
                &expected_sparse
                    .iter()
                    .map(|(_, value)| *value)
                    .collect::<Vec<_>>(),
                1.0e-9,
                &format!("{context} tfidf row {row}"),
            );
        }
        assert_close(&actual.row_sums, &expected.row_sums, 1.0e-9, context);
        assert_close(&actual.ranks, &expected.ranks, 1.0e-6, context);
        assert_close(
            &actual.keyword_scores,
            &expected.keyword_scores,
            1.0e-9,
            context,
        );
    }
}

#[test]
fn single_sentence_document_uses_row_mass_fallback() {
    // A one-node graph has no edges, so this verifies the fallback path does
    // not produce a convergence error for documents Python can synthesize.
    let result = synthesize_document(
        "doc",
        "Only one long enough sentence exists in this document.",
    );
    assert!(result.is_ok());
}
