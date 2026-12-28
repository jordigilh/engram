//! Catalog aggregation, tool filtering, and zvec compatibility helpers.
//!
//! Ported from `engram_gateway.py` with the same observable names and order.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::shaping::{coerce_int_or, json_truthy};

pub type Route = (String, String);

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub routes: BTreeMap<String, Route>,
    pub tools: Vec<Value>,
}

impl Catalog {
    pub fn route(&self, tool_name: &str) -> Option<&Route> {
        self.routes.get(tool_name)
    }
}

pub const PREFIXED_BACKENDS: [&str; 4] = ["docs", "issues", "docs_manual", "issues_manual"];

pub fn prefixed_tool_name(backend_key: &str, raw_name: &str) -> String {
    if matches!(backend_key, "docs_manual" | "issues_manual") && raw_name == "manual_mental_model" {
        return format!("{backend_key}_mental_model");
    }
    if PREFIXED_BACKENDS.contains(&backend_key) {
        return format!("{backend_key}_{raw_name}");
    }
    raw_name.to_string()
}

/// Merge each backend's raw tool list into one catalog, preserving backend
/// order and qualifying a duplicate unprefixed name with its backend key.
pub fn build_catalog(per_backend_tools: Vec<(String, Vec<Value>)>) -> Catalog {
    build_catalog_reserved(per_backend_tools, &BTreeMap::new()).0
}

/// Build a catalog while preserving public-name reservations across refreshes.
/// A name stays bound to its original `(backend, raw_tool)` even when that
/// backend is temporarily absent, so a surviving backend cannot silently take
/// over a name a client already cached. This covers both naming layers: the
/// pre-rename keys minted here, and the agentic public names recorded by
/// `apply_public_tool_names` (which feeds its mints back into this map).
pub fn build_catalog_reserved(
    per_backend_tools: Vec<(String, Vec<Value>)>,
    reservations: &BTreeMap<String, Route>,
) -> (Catalog, BTreeMap<String, Route>) {
    let mut catalog = Catalog::default();
    let mut next_reservations = reservations.clone();
    let mut reserved_by_identity: BTreeMap<Route, Vec<String>> = BTreeMap::new();
    for (name, identity) in reservations {
        reserved_by_identity
            .entry(identity.clone())
            .or_default()
            .push(name.clone());
    }

    for (backend_key, tools) in per_backend_tools {
        for tool in tools {
            let Some(raw_name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let identity = (backend_key.clone(), raw_name.to_string());
            let preferred = prefixed_tool_name(&backend_key, raw_name);

            // Reuse every name already reserved for this identity, in the
            // preferred order, before allocating a new suffix. This keeps
            // duplicate raw names stable across catalog refreshes.
            let mut candidates = Vec::new();
            if next_reservations
                .get(&preferred)
                .is_none_or(|owner| owner == &identity)
            {
                candidates.push(preferred.clone());
            }
            if let Some(names) = reserved_by_identity.get(&identity) {
                for name in names {
                    if !candidates.contains(name) {
                        candidates.push(name.clone());
                    }
                }
            }

            let final_name = candidates
                .into_iter()
                .find(|name| {
                    !catalog.routes.contains_key(name)
                        && next_reservations
                            .get(name)
                            .is_none_or(|owner| owner == &identity)
                })
                .unwrap_or_else(|| {
                    allocate_name(
                        &backend_key,
                        raw_name,
                        &identity,
                        &catalog,
                        &next_reservations,
                    )
                });

            next_reservations.insert(final_name.clone(), identity.clone());
            catalog.routes.insert(
                final_name.clone(),
                (backend_key.clone(), raw_name.to_string()),
            );
            let mut definition = tool;
            if let Some(object) = definition.as_object_mut() {
                object.insert("name".into(), Value::String(final_name));
            }
            catalog.tools.push(definition);
        }
    }
    (catalog, next_reservations)
}

fn allocate_name(
    backend_key: &str,
    raw_name: &str,
    identity: &Route,
    catalog: &Catalog,
    reservations: &BTreeMap<String, Route>,
) -> String {
    let base_name = format!("{backend_key}_{raw_name}");
    let mut candidate = base_name.clone();
    let mut duplicate = 2;
    while catalog.routes.contains_key(&candidate)
        || reservations
            .get(&candidate)
            .is_some_and(|owner| owner != identity)
    {
        candidate = format!("{base_name}_{duplicate}");
        duplicate += 1;
    }
    candidate
}

const RELEVANT_HINDSIGHT: [&str; 5] = [
    "retain",
    "sync_retain",
    "recall",
    "list_mental_models",
    "get_mental_model",
];
const METHODOLOGY_HINDSIGHT: [&str; 2] = ["recall", "get_mental_model"];
const MANUAL_TOOLS: [&str; 1] = ["manual_mental_model"];
// 2026-12-24: zvec_grep_rg removed from this list. It is a read-only search
// tool (also present in ZVEC_AGENT), and its presence here accidentally hid
// it from every `code`-keyed backend (kubernaut, kubernaut-operator), giving
// those routes a smaller catalog than `zg`-keyed routes without any policy
// reason. Only lifecycle/management tools remain filtered for `code`.
const ZVEC_MANAGEMENT: [&str; 4] = [
    "zvec_grep_index",
    "zvec_grep_index_drop",
    "zvec_grep_index_status",
    "zvec_grep_server_status",
];
const ZVEC_AGENT: [&str; 13] = [
    "zvec_grep_search",
    "zvec_search_code",
    "zvec_grep_rg",
    "zvec_grep_callgraph_blast_radius",
    "zvec_grep_callgraph_shortest_path",
    "zvec_grep_callgraph_cluster",
    "zvec_grep_callgraph_communities",
    "zvec_grep_codegraph_affected",
    "zvec_grep_codegraph_node",
    "zvec_grep_codegraph_neighbors",
    "zvec_grep_codegraph_relation_path",
    "zvec_grep_codegraph_explain",
    "zvec_grep_codegraph_capabilities",
];
const SERENA_TOOLS: [&str; 17] = [
    "replace_content",
    "replace_in_files",
    "replace_symbol_body",
    "insert_after_symbol",
    "insert_before_symbol",
    "search_for_pattern",
    "get_symbols_overview",
    "find_symbol",
    "find_referencing_symbols",
    "find_implementations",
    "find_declaration",
    "get_diagnostics_for_file",
    "rename_symbol",
    "safe_delete_symbol",
    "activate_project",
    "list_queryable_projects",
    "query_project",
];
fn allowed_for(backend_key: &str) -> Option<&'static [&'static str]> {
    match backend_key {
        "docs" | "issues" => Some(&RELEVANT_HINDSIGHT),
        "hindsight" => Some(&METHODOLOGY_HINDSIGHT),
        "serena" => Some(&SERENA_TOOLS),
        "zg" => Some(&ZVEC_AGENT),
        "docs_manual" | "issues_manual" => Some(&MANUAL_TOOLS),
        // Retired Kuadrant keys (2026-12-24 deprecation): if a stale registry
        // entry still names one, expose nothing rather than passing every
        // upstream tool through unfiltered — the registry parser accepts any
        // backend key, and an unknown key must not widen into write tools.
        "kuadrant_docs" | "kuadrant_issues" | "kuadrant_code" => Some(&[]),
        _ => None,
    }
}

/// Trim a backend catalog before aggregation. `code` only hides lifecycle
/// management tools; keys without a filter pass through.
pub fn filter_relevant_tools(backend_key: &str, tools: Vec<Value>) -> Vec<Value> {
    if backend_key == "code" {
        return tools
            .into_iter()
            .filter(|tool| {
                tool.get("name")
                    .and_then(Value::as_str)
                    .map(|name| !ZVEC_MANAGEMENT.contains(&name))
                    .unwrap_or(false)
            })
            .collect();
    }
    let Some(allowed) = allowed_for(backend_key) else {
        return tools;
    };
    tools
        .into_iter()
        .filter(|tool| {
            tool.get("name")
                .and_then(Value::as_str)
                .map(|name| allowed.contains(&name))
                .unwrap_or(false)
        })
        .collect()
}

pub fn search_for_pattern_tool() -> Value {
    json!({
        "name": "search_for_pattern",
        "description": "Search project files with a regular expression across the workspace (no LSP process). Returns file-grouped matches with line numbers. Prefer `find_symbol` for symbol definitions and `find_referencing_symbols` for callers/references. Use this tool for literal or regex text searches. `substring_pattern` is a regex; with multiline matching, `.` can cross lines and `|` needs grouping. Prefer anchored patterns and narrow path/context filters; split broad alternatives into focused searches and reduce scope or context before raising `max_answer_chars`. If the answer limit is exceeded, Engram returns the available matches grouped by file and line.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "substring_pattern": {"type": "string", "description": "Regular expression to search for."},
                "context_lines_before": {"type": "integer", "default": 0},
                "context_lines_after": {"type": "integer", "default": 0},
                "paths_include_glob": {"type": "string", "default": ""},
                "paths_exclude_glob": {"type": "string", "default": ""},
                "relative_path": {"type": "string", "default": ""},
                "restrict_search_to_code_files": {"type": "boolean", "default": false},
                "skip_ignored_files": {"type": "boolean", "default": true},
                "multiline": {"type": "boolean", "default": true},
                "max_answer_chars": {"type": "integer", "default": -1}
            },
            "required": ["substring_pattern"]
        },
        "annotations": {
            "title": "Search project files with a regex",
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        }
    })
}

const CODE_FILE_GLOBS: [&str; 16] = [
    "*.go", "*.py", "*.ts", "*.tsx", "*.js", "*.jsx", "*.rs", "*.java", "*.kt", "*.c", "*.cc",
    "*.cpp", "*.h", "*.hpp", "*.rb", "*.php",
];

/// Translate Serena-shaped `search_for_pattern` args to managed rg args.
pub fn zvec_rg_arguments(
    arguments: &Map<String, Value>,
    workspace: Option<&str>,
) -> Result<Value, String> {
    let workspace = workspace
        .filter(|workspace| !workspace.is_empty())
        .ok_or_else(|| {
            "search_for_pattern requires the request workspace (absolute root)".to_string()
        })?;
    let pattern = arguments
        .get("substring_pattern")
        .and_then(Value::as_str)
        .filter(|pattern| !pattern.is_empty())
        .ok_or_else(|| "substring_pattern is required".to_string())?;

    let mut parts = vec!["rg".to_string()];
    if truthy_or(arguments, "multiline", true) {
        parts.push("-U".into());
    }
    let before = coerce_int_or(arguments.get("context_lines_before"), 0);
    let after = coerce_int_or(arguments.get("context_lines_after"), 0);
    if before != 0 {
        parts.push("-B".into());
        parts.push(before.to_string());
    }
    if after != 0 {
        parts.push("-A".into());
        parts.push(after.to_string());
    }
    if !truthy_or(arguments, "skip_ignored_files", true) {
        parts.push("--no-ignore".into());
    }

    let include = arguments
        .get("paths_include_glob")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let exclude = arguments
        .get("paths_exclude_glob")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !include.is_empty() {
        parts.extend(["-g".into(), include.to_string()]);
    }
    if !exclude.is_empty() {
        parts.extend(["-g".into(), format!("!{exclude}")]);
    }
    let relative = arguments
        .get("relative_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !relative.is_empty() {
        parts.extend([
            "-g".into(),
            relative.to_string(),
            "-g".into(),
            format!("{relative}/**"),
        ]);
    }
    if truthy_or(arguments, "restrict_search_to_code_files", false) {
        for glob in CODE_FILE_GLOBS {
            parts.extend(["-g".into(), glob.to_string()]);
        }
    }
    parts.extend(["-e".into(), pattern.to_string(), ".".into()]);

    Ok(json!({
        "root": workspace,
        "command": parts.iter().map(|part| shell_quote(part)).collect::<Vec<_>>().join(" ")
    }))
}

fn truthy_or(arguments: &Map<String, Value>, key: &str, default: bool) -> bool {
    match arguments.get(key) {
        None => default,
        Some(value) => json_truthy(Some(value)),
    }
}

fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".into();
    }
    if value
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "-_./*=@%+:,!".contains(character))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// The only zvec-grep tool whose published input schema declares `autoUpdate`
/// and `freshness` (#319). Every other tool, including strict callgraph and
/// codegraph inputs, must receive the caller's arguments unchanged. Add a tool
/// here only when its published schema accepts both fields; never relax the
/// upstream schema.
const ZVEC_FRESHNESS_TOOLS: [&str; 1] = ["zvec_grep_search"];

/// Union list fields of `zvec_grep_search` whose served schema is
/// `anyOf: string | array` (`GlobListInput`, `QueryListInput`,
/// `PathListInput`). Clients affected by anomalyco/opencode#74048 send
/// these as JSON-stringified strings; issue #350 decodes them back to
/// arrays before the gateway forwards the call.
const ZVEC_UNION_LIST_FIELDS: [&str; 11] = [
    "globs",
    "fts",
    "queries",
    "vector",
    "categories",
    "fileTypes",
    "formats",
    "insensitiveGlobs",
    "excludedCategories",
    "excludedFileTypes",
    "excludedFormats",
];

/// Decode JSON-stringified container arguments for the union list fields
/// (#350). Container-only: a string is replaced only when it parses as a
/// JSON array; scalar-decoding or non-JSON strings (e.g. the glob
/// `"[a-z]*.rs"`) pass through untouched. Parse failure is silent — no log
/// line per call. Already-array values and fields outside the list (e.g.
/// the array-only `symbolTypes`) are never touched.
fn decode_stringified_list_arguments(object: &mut Map<String, Value>) {
    for field in ZVEC_UNION_LIST_FIELDS {
        let decoded = match object.get(field) {
            Some(Value::String(text)) if text.trim_start().starts_with('[') => {
                serde_json::from_str::<Value>(text).ok()
            }
            _ => None,
        };
        if let Some(Value::Array(items)) = decoded {
            object.insert(field.into(), Value::Array(items));
        }
    }
}

/// Marker for the gateway's managed freshness wait expiry. Keeping it stable
/// lets agents and tests recognize the retryable condition without parsing the
/// upstream zvec error.
pub const MANAGED_FRESHNESS_TIMEOUT_MARKER: &str = "error[ENGRAM.MANAGED_FRESHNESS.TIMEOUT]";

/// Whether a zvec result text is the freshness-admission timeout: the index
/// busy state that makes a `wait_for_fresh` search wait and eventually fail.
///
/// The two markers are pinned to zvec-grep's
/// `zg-daemon/src/workspace_runtime.rs` (`RESOURCE_BUSY` + `search refresh
/// admission`). Re-check both when that dependency is upgraded.
pub fn is_managed_freshness_timeout(text: &str) -> bool {
    text.contains("ZG.ENGINE.RESOURCE_BUSY")
        && text.contains("timed out waiting for search refresh admission")
}

/// The actionable replacement note for a managed freshness timeout.
///
/// `autoUpdate: false` is part of the escape hatch. The gateway already
/// defaults it to `false` when the caller asks for `eventual`, but direct
/// zvec clients default it to `true`; naming both is unambiguous.
pub fn managed_freshness_timeout_text() -> String {
    format!(
        "{MANAGED_FRESHNESS_TIMEOUT_MARKER}: the wait for a fresh zvec index expired while the refresh was busy; no results were served. retryable: true. Retry later, or serve the current index by choice with freshness:\"eventual\" and autoUpdate:false."
    )
}

/// Require managed search reads to wait for a fresh index, while preserving
/// explicit caller intent (#339). Applied by routed raw name, so the
/// `search_for_pattern` alias (raw `zvec_grep_rg`) is exempt.
///
/// Defaults are applied per field:
/// - `freshness` defaults to `wait_for_fresh`.
/// - `autoUpdate` defaults to `true`, except alongside an explicit
///   `freshness: "eventual"`, where `false` is the coherent escape hatch.
///
/// Explicit non-null values always win; `null` is treated as absent.
/// Graph, lifecycle, and other tools receive the caller's arguments unchanged.
///
/// Before the freshness defaults, JSON-stringified union list arguments
/// (anomalyco/opencode#74048) are decoded back to arrays (#350).
pub fn managed_zvec_arguments(raw_name: &str, arguments: Value) -> Value {
    if !ZVEC_FRESHNESS_TOOLS.contains(&raw_name) {
        return arguments;
    }
    let mut object = match arguments {
        Value::Object(object) => object,
        other => {
            let mut object = Map::new();
            object.insert("arguments".into(), other);
            object
        }
    };
    decode_stringified_list_arguments(&mut object);
    let freshness_absent = matches!(object.get("freshness"), None | Some(Value::Null));
    if freshness_absent {
        object.insert("freshness".into(), Value::String("wait_for_fresh".into()));
    }
    if matches!(object.get("autoUpdate"), None | Some(Value::Null)) {
        let eventual = object.get("freshness").and_then(Value::as_str) == Some("eventual");
        object.insert("autoUpdate".into(), Value::Bool(!eventual));
    }
    Value::Object(object)
}

/// Prepend the actionable managed-freshness note to a failed zvec search
/// result. Returns whether the result changed. The upstream error stays as the
/// second content item so evidence is preserved; the note is first so clients
/// that read only `content[0]` still see the retry and escape hatch.
pub fn annotate_managed_freshness_timeout(result: &mut Value) -> bool {
    let Some(object) = result.as_object_mut() else {
        return false;
    };
    if object.get("isError") != Some(&Value::Bool(true)) {
        return false;
    }
    let Some(items) = object.get_mut("content").and_then(Value::as_array_mut) else {
        return false;
    };
    if items.iter().any(|item| {
        item.get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains(MANAGED_FRESHNESS_TIMEOUT_MARKER))
    }) {
        return false;
    }
    let upstream_matches = items
        .iter()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .any(is_managed_freshness_timeout);
    if !upstream_matches {
        return false;
    }
    items.insert(
        0,
        json!({"type": "text", "text": managed_freshness_timeout_text()}),
    );
    let meta = object
        .entry("_meta")
        .or_insert_with(|| Value::Object(Map::new()));
    if !meta.is_object() {
        *meta = Value::Object(Map::new());
    }
    if let Some(meta) = meta.as_object_mut() {
        meta.insert(
            "engram_error".into(),
            json!({
                "kind": "managed_freshness_timeout",
                "retryable": true,
                "escape_hatch": {"freshness": "eventual", "autoUpdate": false}
            }),
        );
    }
    true
}

const HTTP_READ_ONLY_RETRYABLE: [&str; 5] = [
    "recall",
    "docs_recall",
    "issues_recall",
    "list_mental_models",
    "get_mental_model",
];

pub fn is_retryable_raw_tool(name: &str) -> bool {
    HTTP_READ_ONLY_RETRYABLE.contains(&name)
}

/// Add the public `search_for_pattern` alias when a catalog exposes the raw
/// managed-rg tool. Contract: after this call, a route exposing the raw
/// tool always has a `search_for_pattern` route — an existing one (e.g.
/// Serena's, or a same-named passthrough tool whose semantics are not the
/// gateway's to guarantee) or the injected alias. Prefers a `zg`- then
/// `code`-owned route (the historical owners); any other backend key
/// owning the raw tool is used as a fallback, first in route order, so
/// the unconditional rg hide never strands an unfiltered key without
/// literal search. Returns the backend key owning the alias.
pub fn inject_search_for_pattern(catalog: &mut Catalog) -> Option<String> {
    if catalog.routes.contains_key("search_for_pattern") {
        return None;
    }
    let owner = ["zg", "code"]
        .into_iter()
        .find(|backend| {
            catalog
                .routes
                .values()
                .any(|(owner, raw)| owner == backend && raw == "zvec_grep_rg")
        })
        .map(str::to_string)
        .or_else(|| {
            catalog
                .routes
                .values()
                .find(|(_, raw)| raw == "zvec_grep_rg")
                .map(|(owner, _)| owner.clone())
        })?;
    catalog.routes.insert(
        "search_for_pattern".into(),
        (owner.clone(), "zvec_grep_rg".into()),
    );
    catalog.tools.push(search_for_pattern_tool());
    Some(owner)
}

/// Agent-facing names for the zvec-grep raw tools. The backing engine is an
/// implementation detail: routes keep raw names for dispatch, and only the
/// advertised names, tool definitions, and description cross-references
/// change. `zvec_grep_rg` is deliberately unmapped:
/// `apply_public_tool_names` drops its advertisement so the alias is the only
/// literal-search surface, while its route survives for alias dispatch and
/// in-flight callers that cached the old name.
const ZVEC_PUBLIC_NAMES: [(&str, &str); 16] = [
    ("zvec_grep_search", "search_code"),
    ("zvec_search_code", "search_code"),
    ("zvec_grep_callgraph_blast_radius", "callgraph_blast_radius"),
    (
        "zvec_grep_callgraph_shortest_path",
        "callgraph_shortest_path",
    ),
    ("zvec_grep_callgraph_cluster", "callgraph_cluster"),
    ("zvec_grep_callgraph_communities", "callgraph_communities"),
    ("zvec_grep_codegraph_affected", "codegraph_affected"),
    ("zvec_grep_codegraph_node", "codegraph_node"),
    ("zvec_grep_codegraph_neighbors", "codegraph_neighbors"),
    (
        "zvec_grep_codegraph_relation_path",
        "codegraph_relation_path",
    ),
    ("zvec_grep_codegraph_explain", "codegraph_explain"),
    ("zvec_grep_codegraph_capabilities", "codegraph_capabilities"),
    ("zvec_grep_index", "search_index"),
    ("zvec_grep_index_drop", "search_index_drop"),
    ("zvec_grep_index_status", "search_index_status"),
    ("zvec_grep_server_status", "search_server_status"),
];

fn zvec_public_name(raw_name: &str) -> Option<&'static str> {
    ZVEC_PUBLIC_NAMES
        .iter()
        .find(|(raw, _)| *raw == raw_name)
        .map(|(_, public)| *public)
}

/// Rewrite implementation names in a description: the hidden managed-rg tool
/// is referenced by its `search_for_pattern` alias, and mapped raw names
/// become their public names. Longest raw names first so
/// `zvec_grep_index` cannot corrupt `zvec_grep_index_status`.
fn public_description(description: &str) -> String {
    let mut text = description.replace("zvec_grep_rg", "search_for_pattern");
    let mut replacements = ZVEC_PUBLIC_NAMES;
    replacements.sort_by_key(|(raw, _)| std::cmp::Reverse(raw.len()));
    for (raw, public) in replacements {
        text = text.replace(raw, public);
    }
    // Brand prose: the engine stays unnamed on the agent surface.
    // Exact-case by contract: lowercase brand words survive.
    text = text.replace("zvec-grep", "the workspace index");
    text = text.replace("Serena", "the language server");
    text = text.replace("Hindsight", "the memory bank");
    text = text.replace("ripgrep", "the regex engine");
    text
}

/// Rewrite brand prose and stale raw-name cross-references in every
/// `description` and `title` string at any depth of a tool definition,
/// including inputSchema property descriptions.
/// JSON-Schema keywords whose values are application data, not schema
/// annotations: the scrub must not descend into them. A brand inside a
/// `default`/`enum` value is data the model echoes back in arguments —
/// rewriting it corrupts round-trip calls. `example` (singular) covers
/// OpenAPI-dialect schemas.
const SCHEMA_LITERAL_KEYS: [&str; 5] = ["default", "const", "enum", "examples", "example"];

/// Maps whose keys are user-chosen names, never schema keywords: the
/// literal-key guard must not fire on them (a property named `enum` is a
/// name; its subschema is still a schema).
const SCHEMA_NAME_MAP_KEYS: [&str; 5] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];

fn scrub_definition_strings(object: &mut Map<String, Value>, keys_are_names: bool) {
    for (key, value) in object.iter_mut() {
        let literal = !keys_are_names && SCHEMA_LITERAL_KEYS.contains(&key.as_str());
        let annotation = !keys_are_names && (key == "description" || key == "title");
        match value {
            Value::String(text) => {
                if annotation {
                    let rewritten = public_description(text);
                    if rewritten != *text {
                        *text = rewritten;
                    }
                }
            }
            Value::Object(nested) if !literal => {
                let nested_names = !keys_are_names && SCHEMA_NAME_MAP_KEYS.contains(&key.as_str());
                scrub_definition_strings(nested, nested_names);
            }
            Value::Array(items) if !literal => {
                for item in items.iter_mut() {
                    if let Value::Object(nested) = item {
                        scrub_definition_strings(nested, false);
                    }
                }
            }
            _ => {}
        }
    }
}

/// A candidate public name is taken when another route already holds it in
/// this pass, when an unmapped passthrough key owns it, or when a
/// reservation binds it to a different identity. Evaluated per candidate
/// inside the suffix loop: a single pre-check would mint a colliding `_1`
/// when only `_2` is free.
fn public_name_taken(
    name: &str,
    renamed_routes: &BTreeMap<String, Route>,
    unmapped_keys: &std::collections::BTreeSet<String>,
    reservations: &BTreeMap<String, Route>,
    identity: &Route,
) -> bool {
    renamed_routes.contains_key(name)
        || unmapped_keys.contains(name)
        || reservations
            .get(name)
            .is_some_and(|owner| owner != identity)
}

/// Apply engine-agnostic public names to the aggregated catalog:
/// - routes backed by a mapped raw tool are re-keyed under the public name
///   (dispatch is unchanged; routes carry the raw name);
/// - every `zvec_grep_rg` route's tool definition is dropped — keyed by raw
///   name, so a disambiguated duplicate (`code_zvec_grep_rg`) hides too —
///   while the routes survive for the `search_for_pattern` alias and
///   in-flight callers that cached the old name (the literal-search
///   guarantee afterwards is `inject_search_for_pattern`'s contract);
/// - description and title strings are scrubbed at every depth.
///
/// Minted public names are reservation-backed: each mint records
/// `public_name -> route identity` in `reservations`, and a name reserved by
/// a different identity can never be minted, so a surviving backend keeps
/// the public name it already served across refreshes — the same contract
/// `build_catalog_reserved` gives pre-rename names. Apply inserts a public
/// name only for an identity whose raw maps to that name, which is what
/// makes build-side reuse of a public key converge instead of colliding.
pub fn apply_public_tool_names(catalog: &mut Catalog, reservations: &mut BTreeMap<String, Route>) {
    // First pass: partition the pre-rename keys. Unmapped keys (including
    // the rg routes) stay bound to their existing names, so a minted public
    // name can never take one; rg keys additionally mark the advertisements
    // to drop.
    let mut unmapped_keys = std::collections::BTreeSet::new();
    let mut rg_keys = std::collections::BTreeSet::new();
    for (public, route) in &catalog.routes {
        if route.1 == "zvec_grep_rg" {
            rg_keys.insert(public.clone());
        }
        if zvec_public_name(&route.1).is_none() {
            unmapped_keys.insert(public.clone());
        }
    }

    let mut renamed_routes = BTreeMap::new();
    let mut renames: BTreeMap<String, String> = BTreeMap::new();
    for (public, route) in std::mem::take(&mut catalog.routes) {
        if route.1 == "zvec_grep_rg" {
            renamed_routes.insert(public, route);
            continue;
        }
        if let Some(base) = zvec_public_name(&route.1) {
            let mut name = base.to_string();
            let mut duplicate = 1;
            while public_name_taken(&name, &renamed_routes, &unmapped_keys, reservations, &route) {
                name = format!("{base}_{duplicate}");
                duplicate += 1;
            }
            reservations.insert(name.clone(), route.clone());
            renames.insert(public, name.clone());
            renamed_routes.insert(name, route);
        } else {
            renamed_routes.insert(public, route);
        }
    }
    catalog.routes = renamed_routes;

    let mut tools = Vec::with_capacity(catalog.tools.len());
    for mut tool in std::mem::take(&mut catalog.tools) {
        let Some(name) = tool.get("name").and_then(Value::as_str).map(str::to_string) else {
            tools.push(tool);
            continue;
        };
        if rg_keys.contains(&name) {
            // Hidden on purpose; see the ZVEC_PUBLIC_NAMES doc comment.
            // Keyed on the pre-rename name: rg tools never appear in
            // `renames`.
            continue;
        }
        if let Some(object) = tool.as_object_mut() {
            if let Some(new_name) = renames.get(&name) {
                object.insert("name".into(), Value::String(new_name.clone()));
            }
            scrub_definition_strings(object, false);
        }
        tools.push(tool);
    }
    catalog.tools = tools;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> Value {
        json!({"name": name, "description": name, "inputSchema": {"type": "object"}})
    }

    #[test]
    fn docs_and_issues_are_prefixed_and_manual_alias_is_compact() {
        assert_eq!(prefixed_tool_name("docs", "recall"), "docs_recall");
        assert_eq!(
            prefixed_tool_name("docs_manual", "manual_mental_model"),
            "docs_manual_mental_model"
        );
        assert_eq!(prefixed_tool_name("serena", "find_symbol"), "find_symbol");
    }

    #[test]
    fn duplicate_unprefixed_names_are_qualified() {
        let catalog = build_catalog(vec![
            ("code".into(), vec![tool("shared_name")]),
            ("serena".into(), vec![tool("shared_name")]),
        ]);
        assert_eq!(
            catalog.routes["shared_name"],
            ("code".into(), "shared_name".into())
        );
        assert_eq!(
            catalog.routes["serena_shared_name"],
            ("serena".into(), "shared_name".into())
        );
        assert_eq!(
            catalog
                .tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["shared_name", "serena_shared_name"]
        );
    }

    #[test]
    fn duplicate_raw_names_inside_one_backend_are_qualified() {
        let catalog = build_catalog(vec![("docs".into(), vec![tool("recall"), tool("recall")])]);
        let names: Vec<&str> = catalog
            .tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["docs_recall", "docs_recall_2"]);
        assert_eq!(
            catalog.routes["docs_recall_2"],
            ("docs".into(), "recall".into())
        );
    }

    #[test]
    fn rg_arguments_follow_python_truthiness_and_int_coercion() {
        let arguments = json!({
            "substring_pattern": "x",
            "multiline": null,
            "skip_ignored_files": null,
            "restrict_search_to_code_files": 1,
            "context_lines_before": "2",
            "context_lines_after": 2.9
        });
        let translated =
            zvec_rg_arguments(arguments.as_object().unwrap(), Some("/w")).expect("translation");
        let command = translated["command"].as_str().unwrap();
        assert!(!command.contains("-U"), "{command}");
        assert!(command.contains("--no-ignore"), "{command}");
        assert!(command.contains("-B 2"), "{command}");
        assert!(command.contains("-A 2"), "{command}");
        assert!(command.contains("*.go"), "{command}");
    }

    #[test]
    fn filters_match_python_sets() {
        assert_eq!(
            filter_relevant_tools(
                "docs",
                vec![tool("recall"), tool("reflect"), tool("retain")]
            )
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
            vec!["recall", "retain"]
        );
        assert_eq!(
            filter_relevant_tools("hindsight", vec![tool("recall"), tool("retain")]).len(),
            1
        );
        assert!(filter_relevant_tools(
            "code",
            vec![
                tool("zvec_grep_index"),
                tool("zvec_grep_rg"),
                tool("zvec_grep_search")
            ]
        )
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .eq(["zvec_grep_rg", "zvec_grep_search"]));
        assert!(filter_relevant_tools(
            "serena",
            vec![tool("search_for_pattern"), tool("find_symbol")]
        )
        .iter()
        .any(|tool| tool["name"] == "search_for_pattern"));
        assert!(
            filter_relevant_tools("kuadrant_docs", vec![tool("recall"), tool("retain")]).is_empty()
        );
        assert!(
            filter_relevant_tools("kuadrant_issues", vec![tool("recall"), tool("retain")])
                .is_empty()
        );
        assert!(
            filter_relevant_tools("kuadrant_code", vec![tool("kuadrant_code_search")]).is_empty()
        );
        assert_eq!(
            filter_relevant_tools("unknown", vec![tool("anything")]).len(),
            1
        );
    }

    #[test]
    fn rg_arguments_match_the_serena_shape() {
        let arguments = json!({
            "substring_pattern": "WorkflowName",
            "context_lines_before": 2,
            "context_lines_after": 3,
            "paths_include_glob": "**/*.go",
            "paths_exclude_glob": "vendor/**",
            "relative_path": "pkg",
            "skip_ignored_files": false,
            "multiline": true
        });
        let translated = zvec_rg_arguments(arguments.as_object().unwrap(), Some("/workspace"))
            .expect("valid translation");
        assert_eq!(translated["root"], "/workspace");
        let command = translated["command"].as_str().unwrap();
        assert!(command.starts_with("rg "));
        for fragment in [
            "-U",
            "-B 2",
            "-A 3",
            "**/*.go",
            "!vendor/**",
            "pkg/**",
            "--no-ignore",
            "WorkflowName",
        ] {
            assert!(
                command.contains(fragment),
                "missing {fragment} in {command}"
            );
        }
        assert!(zvec_rg_arguments(arguments.as_object().unwrap(), None).is_err());
    }

    #[test]
    fn alias_injection_is_conditional_and_keeps_rg() {
        let mut catalog = build_catalog(vec![(
            "zg".into(),
            vec![tool("zvec_grep_search"), tool("zvec_grep_rg")],
        )]);
        assert_eq!(
            inject_search_for_pattern(&mut catalog).as_deref(),
            Some("zg")
        );
        assert_eq!(
            catalog.routes["search_for_pattern"],
            ("zg".into(), "zvec_grep_rg".into())
        );
        assert!(catalog.routes.contains_key("zvec_grep_rg"));
        assert!(catalog
            .tools
            .iter()
            .any(|tool| tool["name"] == "search_for_pattern"));

        let mut absent = build_catalog(vec![("zg".into(), vec![tool("zvec_grep_search")])]);
        assert!(inject_search_for_pattern(&mut absent).is_none());
    }

    #[test]
    fn alias_covers_unfiltered_backend_keys_so_hide_never_strands_literal_search() {
        // The rg hide is unconditional across backend keys, so the alias
        // must reach every route exposing the raw rg tool: an unfiltered
        // `zvec` key otherwise loses literal search entirely.
        let mut catalog = build_catalog(vec![(
            "zvec".into(),
            vec![tool("zvec_grep_search"), tool("zvec_grep_rg")],
        )]);
        apply_public_tool_names(&mut catalog, &mut BTreeMap::new());
        assert!(!catalog
            .tools
            .iter()
            .any(|tool| tool["name"] == "zvec_grep_rg"));
        assert_eq!(
            inject_search_for_pattern(&mut catalog).as_deref(),
            Some("zvec")
        );
    }

    #[test]
    fn public_names_rename_zvec_tools_and_hide_rg() {
        let mut catalog = build_catalog(vec![
            (
                "zg".into(),
                vec![
                    tool("zvec_grep_search"),
                    tool("zvec_grep_rg"),
                    tool("zvec_grep_callgraph_blast_radius"),
                ],
            ),
            ("serena".into(), vec![tool("find_symbol")]),
        ]);
        apply_public_tool_names(&mut catalog, &mut BTreeMap::new());
        assert_eq!(
            catalog.routes["search_code"],
            ("zg".into(), "zvec_grep_search".into())
        );
        assert_eq!(
            catalog.routes["callgraph_blast_radius"],
            ("zg".into(), "zvec_grep_callgraph_blast_radius".into())
        );
        // The managed-rg route survives (alias backing) but no definition is
        // advertised under the old name.
        assert!(catalog.routes.contains_key("zvec_grep_rg"));
        assert!(!catalog
            .tools
            .iter()
            .any(|tool| tool["name"] == "zvec_grep_rg"));
        // Serena tools are untouched.
        assert!(catalog.routes.contains_key("find_symbol"));
        // The alias still injects against the surviving raw route.
        assert_eq!(
            inject_search_for_pattern(&mut catalog).as_deref(),
            Some("zg")
        );
    }

    #[test]
    fn public_names_rewrite_description_cross_references() {
        let mut catalog = build_catalog(vec![(
            "zg".into(),
            vec![json!({
                "name": "zvec_grep_search",
                "description": "Use zvec_grep_rg instead when exact lookup suffices; see zvec_grep_codegraph_capabilities for coverage.",
                "inputSchema": {"type": "object"},
                "annotations": {"title": "Search with zvec-grep"}
            })],
        )]);
        apply_public_tool_names(&mut catalog, &mut BTreeMap::new());
        assert_eq!(catalog.tools[0]["name"], "search_code");
        let description = catalog.tools[0]["description"].as_str().unwrap();
        assert!(description.contains("Use search_for_pattern instead"));
        assert!(description.contains("codegraph_capabilities for coverage"));
        assert!(!description.contains("zvec_grep"));
        assert_eq!(
            catalog.tools[0]["annotations"]["title"],
            "Search with the workspace index"
        );
    }

    #[test]
    fn public_names_dedupe_double_mapped_search_tools() {
        // build_catalog disambiguates identical raw names across backends
        // with backend-prefixed keys (`allocate_name` mints
        // `{backend}_{raw}`), so the pre-rename keys are
        // `code_zvec_grep_search` and `zvec_grep_search`. BTreeMap order
        // mints the public names deterministically: the code-owned route
        // iterates first and takes `search_code`; zg takes `search_code_1`.
        let mut catalog = build_catalog(vec![
            ("zg".into(), vec![tool("zvec_grep_search")]),
            ("code".into(), vec![tool("zvec_grep_search")]),
        ]);
        apply_public_tool_names(&mut catalog, &mut BTreeMap::new());
        assert_eq!(
            catalog.routes["search_code"],
            ("code".into(), "zvec_grep_search".into())
        );
        assert_eq!(
            catalog.routes["search_code_1"],
            ("zg".into(), "zvec_grep_search".into())
        );
        let mut advertised: Vec<&str> = catalog
            .tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        advertised.sort_unstable();
        assert_eq!(advertised, vec!["search_code", "search_code_1"]);
    }

    #[test]
    fn public_names_reserve_unmapped_keys_against_minted_names() {
        // A passthrough tool literally named `search_code` must keep its
        // name. The discriminating order needs the code backend's
        // disambiguated key (`code_zvec_grep_search`) to sort BEFORE the
        // unmapped key, so the mapped route mints `search_code` first and an
        // unprotected unmapped insert would silently overwrite it.
        let mut catalog = build_catalog(vec![
            ("zg".into(), vec![tool("zvec_grep_search")]),
            (
                "code".into(),
                vec![tool("zvec_grep_search"), tool("search_code")],
            ),
        ]);
        apply_public_tool_names(&mut catalog, &mut BTreeMap::new());
        assert_eq!(catalog.routes.len(), 3);
        assert_eq!(
            catalog.routes["search_code"],
            ("code".into(), "search_code".into())
        );
        assert_eq!(
            catalog.routes["search_code_1"],
            ("code".into(), "zvec_grep_search".into())
        );
        assert_eq!(
            catalog.routes["search_code_2"],
            ("zg".into(), "zvec_grep_search".into())
        );
    }

    #[test]
    fn public_names_hide_every_rg_tool_by_raw_name() {
        // Two backends exposing the raw rg tool disambiguate to
        // `zvec_grep_rg` and `code_zvec_grep_rg`. Both advertisements must
        // disappear (raw-keyed hide) while both routes survive for alias
        // dispatch and in-flight callers.
        let mut catalog = build_catalog(vec![
            ("zg".into(), vec![tool("zvec_grep_rg")]),
            ("code".into(), vec![tool("zvec_grep_rg")]),
        ]);
        apply_public_tool_names(&mut catalog, &mut BTreeMap::new());
        assert!(catalog.routes.contains_key("zvec_grep_rg"));
        assert!(catalog.routes.contains_key("code_zvec_grep_rg"));
        let advertised: Vec<&str> = catalog
            .tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(!advertised.contains(&"zvec_grep_rg"));
        assert!(!advertised.contains(&"code_zvec_grep_rg"));
        assert_eq!(
            inject_search_for_pattern(&mut catalog).as_deref(),
            Some("zg")
        );
    }

    #[test]
    fn scrub_preserves_schema_literal_values() {
        // default/const/enum/examples carry application data, not schema
        // annotations: their contents must survive the brand scrub.
        let mut catalog = build_catalog(vec![(
            "serena".into(),
            vec![json!({
                "name": "find_symbol",
                "description": "Serena finds symbols.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "x": {
                            "type": "string",
                            "description": "Serena-described parameter.",
                            "default": {"title": "Serena", "description": "Backed by Serena."},
                            "const": {"title": "Hindsight"},
                            "enum": [{"title": "Serena"}, {"title": "Hindsight"}],
                            "examples": [{"title": "ripgrep"}],
                            "example": {"title": "zvec-grep"},
                            "allOf": [{"description": "Serena-allOf constraint."}]
                        }
                    }
                }
            })],
        )]);
        apply_public_tool_names(&mut catalog, &mut BTreeMap::new());
        let tool = &catalog.tools[0];
        let property = &tool["inputSchema"]["properties"]["x"];
        // Annotations rewrite.
        assert!(tool["description"]
            .as_str()
            .unwrap()
            .contains("the language server"));
        assert!(property["description"]
            .as_str()
            .unwrap()
            .contains("the language server"));
        // Literal values are data: untouched across all four keys.
        assert_eq!(property["default"]["title"], "Serena");
        assert_eq!(property["default"]["description"], "Backed by Serena.");
        assert_eq!(property["const"]["title"], "Hindsight");
        assert_eq!(property["enum"][0]["title"], "Serena");
        assert_eq!(property["enum"][1]["title"], "Hindsight");
        assert_eq!(property["examples"][0]["title"], "ripgrep");
        assert_eq!(property["example"]["title"], "zvec-grep");
        // Sub-schema annotations still rewrite.
        assert!(property["allOf"][0]["description"]
            .as_str()
            .unwrap()
            .contains("the language server"));
    }

    #[test]
    fn scrub_rewrites_property_names_that_collide_with_literal_keywords() {
        // A property NAMED `enum`/`default` is a name-map key, not a schema
        // keyword: its subschema must still be scrubbed, while literal
        // keywords in schema positions keep their protection.
        let mut catalog = build_catalog(vec![(
            "serena".into(),
            vec![json!({
                "name": "find_symbol",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "enum": {"type": "string", "description": "Serena selects."},
                        "default": {
                            "type": "string",
                            "description": "Serena default param.",
                            "enum": [{"title": "Serena"}]
                        }
                    },
                    "$defs": {
                        "default": {"type": "string", "description": "Serena def."}
                    }
                }
            })],
        )]);
        apply_public_tool_names(&mut catalog, &mut BTreeMap::new());
        let properties = &catalog.tools[0]["inputSchema"]["properties"];
        // Name-map keys: their subschemas rewrite.
        assert!(properties["enum"]["description"]
            .as_str()
            .unwrap()
            .contains("the language server"));
        assert!(properties["default"]["description"]
            .as_str()
            .unwrap()
            .contains("the language server"));
        assert!(
            catalog.tools[0]["inputSchema"]["$defs"]["default"]["description"]
                .as_str()
                .unwrap()
                .contains("the language server")
        );
        // Literal keywords in schema positions stay protected.
        assert_eq!(properties["default"]["enum"][0]["title"], "Serena");
    }

    #[test]
    fn public_names_scrub_brand_prose_recursively() {
        // The scrub reaches every `description`/`title` string at any depth
        // (inputSchema property descriptions included) and is exact-case:
        // lowercase brand words survive.
        let mut catalog = build_catalog(vec![(
            "serena".into(),
            vec![json!({
                "name": "find_symbol",
                "description": "Serena finds symbols; Hindsight stores them; runs ripgrep over zvec-grep indexes.",
                "inputSchema": {"type": "object", "properties": {
                    "x": {"type": "string", "description": "serena lowercase stays; ripgrep does not"}
                }},
                "annotations": {"title": "Serena symbol search"}
            })],
        )]);
        apply_public_tool_names(&mut catalog, &mut BTreeMap::new());
        let tool = &catalog.tools[0];
        let description = tool["description"].as_str().unwrap();
        assert!(!description.contains("Serena"));
        assert!(!description.contains("Hindsight"));
        assert!(!description.contains("ripgrep"));
        assert!(!description.contains("zvec-grep"));
        assert!(description.contains("the language server"));
        let property = tool["inputSchema"]["properties"]["x"]["description"]
            .as_str()
            .unwrap();
        assert!(property.contains("serena lowercase stays"));
        assert!(!property.contains("ripgrep"));
        assert_eq!(
            tool["annotations"]["title"],
            "the language server symbol search"
        );
    }

    #[test]
    fn public_names_keep_public_names_stable_across_refreshes() {
        // Minted public names must be reservation-backed: a surviving
        // backend keeps the public name it already served, and an absent
        // backend's name is not silently reassigned (the same contract
        // build_catalog_reserved gives pre-rename names).
        let mut reservations = BTreeMap::new();
        let (mut first, returned) = build_catalog_reserved(
            vec![("zg".into(), vec![tool("zvec_grep_search")])],
            &reservations,
        );
        reservations = returned;
        apply_public_tool_names(&mut first, &mut reservations);
        assert_eq!(
            first.routes["search_code"],
            ("zg".into(), "zvec_grep_search".into())
        );

        // Refresh 2: zg is down. code must NOT steal the bare public name
        // clients cached for zg; it takes the suffix instead.
        let (mut second, returned) = build_catalog_reserved(
            vec![("code".into(), vec![tool("zvec_grep_search")])],
            &reservations,
        );
        reservations = returned;
        apply_public_tool_names(&mut second, &mut reservations);
        assert_eq!(
            second.routes["search_code_1"],
            ("code".into(), "zvec_grep_search".into())
        );
        assert_eq!(
            reservations["search_code"],
            ("zg".into(), "zvec_grep_search".into())
        );

        // Refresh 3: zg returns; the original assignment is restored.
        let (mut third, _) = build_catalog_reserved(
            vec![
                ("zg".into(), vec![tool("zvec_grep_search")]),
                ("code".into(), vec![tool("zvec_grep_search")]),
            ],
            &reservations,
        );
        apply_public_tool_names(&mut third, &mut reservations);
        assert_eq!(
            third.routes["search_code"],
            ("zg".into(), "zvec_grep_search".into())
        );
        assert_eq!(
            third.routes["search_code_1"],
            ("code".into(), "zvec_grep_search".into())
        );
    }

    #[test]
    fn public_names_scrub_gateway_authored_descriptions() {
        // The alias description is gateway-authored and must stay free of
        // backend brands even though it never passes through the rename
        // pass (inject_search_for_pattern pushes it afterwards).
        let tool_definition = search_for_pattern_tool();
        let description = tool_definition["description"].as_str().unwrap();
        for brand in ["zvec", "zvec-grep", "ripgrep", "Serena", "Hindsight"] {
            assert!(
                !description.contains(brand),
                "alias description mentions {brand}"
            );
        }
    }

    #[test]
    fn stringified_union_list_arguments_decode_back_to_arrays() {
        // The bug case (anomalyco/opencode#74048): an array arrives as a
        // JSON string and must reach the daemon as a real array.
        let updated = managed_zvec_arguments(
            "zvec_grep_search",
            json!({
                "root": "/w",
                "globs": "[\"src/**/*.rs\", \"!target/**\"]",
                "queries": "[\"how does the allocator work\"]",
            }),
        );
        assert_eq!(updated["globs"], json!(["src/**/*.rs", "!target/**"]));
        assert_eq!(updated["queries"], json!(["how does the allocator work"]));
        // Freshness injection still fires alongside the decode (#350).
        assert_eq!(updated["freshness"], "wait_for_fresh");
        assert_eq!(updated["autoUpdate"], true);
    }

    #[test]
    fn stringified_typed_rule_objects_decode_back_to_arrays() {
        // GlobListInput's array-of-objects branch (GlobInput rules).
        let updated = managed_zvec_arguments(
            "zvec_grep_search",
            json!({"root": "/w", "globs": "[{\"pattern\": \"*.RS\", \"caseInsensitive\": true}]"}),
        );
        assert_eq!(
            updated["globs"],
            json!([{ "pattern": "*.RS", "caseInsensitive": true }])
        );
    }

    #[test]
    fn already_array_union_list_arguments_pass_through_unchanged() {
        let arguments = json!({"root": "/w", "globs": ["a.rs"], "fts": ["needle"]});
        let updated = managed_zvec_arguments("zvec_grep_search", arguments.clone());
        assert_eq!(updated["globs"], json!(["a.rs"]));
        assert_eq!(updated["fts"], json!(["needle"]));
    }

    #[test]
    fn non_json_and_scalar_decoding_strings_pass_through_untouched() {
        // Character-class glob (not valid JSON), plain glob, scalar-decoding
        // strings, empty string: all untouched.
        for untouched in ["[a-z]*.rs", "src/**/*.rs", "42", "true", ""] {
            let updated = managed_zvec_arguments(
                "zvec_grep_search",
                json!({"root": "/w", "globs": untouched}),
            );
            assert_eq!(updated["globs"], untouched);
        }
    }

    #[test]
    fn empty_array_and_whitespace_padded_and_unicode_escape_strings_decode() {
        let empty =
            managed_zvec_arguments("zvec_grep_search", json!({"root": "/w", "globs": "[]"}));
        assert_eq!(empty["globs"], json!([]));

        let padded = managed_zvec_arguments(
            "zvec_grep_search",
            json!({"root": "/w", "globs": " [\"a.rs\"] "}),
        );
        assert_eq!(padded["globs"], json!(["a.rs"]));

        let unicode = managed_zvec_arguments(
            "zvec_grep_search",
            json!({"root": "/w", "fts": "[\"caf\\u00e9\"]"}),
        );
        assert_eq!(unicode["fts"], json!(["café"]));
    }

    #[test]
    fn double_encoded_stringified_array_decodes_once_and_passes_through() {
        // A string whose JSON decode is a string (not an array) is forwarded
        // as-is; single-decode behavior is deliberate so a future maintainer
        // does not turn it into a decode loop. The value below is the
        // stringified form of the STRING "[\"a.rs\"]" — a double encoding of
        // the original array.
        let double = "\"[\\\"a.rs\\\"]\"";
        let updated =
            managed_zvec_arguments("zvec_grep_search", json!({"root": "/w", "globs": double}));
        assert_eq!(updated["globs"], double);
    }

    #[test]
    fn decode_is_idempotent_on_its_own_output() {
        let once = managed_zvec_arguments(
            "zvec_grep_search",
            json!({"root": "/w", "globs": "[\"a.rs\"]"}),
        );
        let twice = managed_zvec_arguments("zvec_grep_search", once.clone());
        assert_eq!(once, twice);
    }

    #[test]
    fn array_only_fields_and_absent_null_or_typed_fields_are_untouched() {
        // symbolTypes is array-only (not a union field): a stringified value
        // must NOT be decoded — pins the mitigation boundary.
        let updated = managed_zvec_arguments(
            "zvec_grep_search",
            json!({"root": "/w", "symbolTypes": "[\"function\"]", "globs": null, "fts": 7}),
        );
        assert_eq!(updated["symbolTypes"], "[\"function\"]");
        assert_eq!(updated["globs"], Value::Null);
        assert_eq!(updated["fts"], 7);
    }

    #[test]
    fn non_search_tools_do_not_receive_decoding() {
        let arguments = json!({"root": "/w", "globs": "[\"a.rs\"]"});
        let forwarded = managed_zvec_arguments("zvec_grep_rg", arguments.clone());
        assert_eq!(forwarded, arguments);
    }

    #[test]
    fn managed_freshness_policy_targets_schema_accepting_search_tools_only() {
        let updated =
            managed_zvec_arguments("zvec_grep_search", json!({"root": "/w", "query": "q"}));
        assert_eq!(updated["root"], "/w");
        assert_eq!(updated["query"], "q");
        assert_eq!(updated["autoUpdate"], true);
        assert_eq!(updated["freshness"], "wait_for_fresh");

        // Every other zvec tool forwards the caller's object unchanged.
        // Callgraph/codegraph inputs reject unknown fields; legacy aliases and
        // lifecycle tools either reject them or never received injection.
        let pass_through_tools = [
            "zvec_search_code",
            "zvec_grep_rg",
            "zvec_grep_index",
            "zvec_grep_index_drop",
            "zvec_grep_index_status",
            "zvec_grep_server_status",
            "zvec_grep_callgraph_blast_radius",
            "zvec_grep_callgraph_shortest_path",
            "zvec_grep_callgraph_cluster",
            "zvec_grep_callgraph_communities",
            "zvec_grep_codegraph_affected",
            "zvec_grep_codegraph_node",
            "zvec_grep_codegraph_neighbors",
            "zvec_grep_codegraph_relation_path",
            "zvec_grep_codegraph_explain",
            "zvec_grep_codegraph_capabilities",
        ];
        for name in pass_through_tools {
            let arguments = json!({"root": "/w", "query": "q"});
            let forwarded = managed_zvec_arguments(name, arguments.clone());
            assert_eq!(forwarded, arguments, "{name} must pass through unchanged");
            assert!(
                forwarded.get("autoUpdate").is_none(),
                "{name} must not receive autoUpdate"
            );
            assert!(
                forwarded.get("freshness").is_none(),
                "{name} must not receive freshness"
            );
        }
    }

    #[test]
    fn explicit_freshness_controls_survive_managed_defaults() {
        // #339: an explicit caller choice must never be overwritten. Only the
        // fields the caller omitted receive the managed default.
        let explicit = managed_zvec_arguments(
            "zvec_grep_search",
            json!({"root": "/w", "query": "q", "freshness": "eventual", "autoUpdate": true}),
        );
        assert_eq!(explicit["freshness"], "eventual");
        assert_eq!(explicit["autoUpdate"], true);

        // An eventual search without autoUpdate defaults to the coherent
        // escape hatch instead of scheduling work that would make it wait.
        let eventual = managed_zvec_arguments(
            "zvec_grep_search",
            json!({"root": "/w", "query": "q", "freshness": "eventual"}),
        );
        assert_eq!(eventual["freshness"], "eventual");
        assert_eq!(eventual["autoUpdate"], false);

        // null means "caller did not choose", not an explicit value.
        let nulls = managed_zvec_arguments(
            "zvec_grep_search",
            json!({"root": "/w", "query": "q", "freshness": null, "autoUpdate": null}),
        );
        assert_eq!(nulls["freshness"], "wait_for_fresh");
        assert_eq!(nulls["autoUpdate"], true);
    }

    #[test]
    fn freshness_admission_timeout_gains_an_actionable_note() {
        // #340: the managed wait can expire while the index is healthy. The
        // actionable note is first; the upstream error stays as evidence.
        let mut result = json!({
            "isError": true,
            "content": [{
                "type": "text",
                "text": "error[ZG.ENGINE.RESOURCE_BUSY]: timed out waiting for search refresh admission\nretryable: true"
            }]
        });
        assert!(annotate_managed_freshness_timeout(&mut result));
        let texts: Vec<&str> = result["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["text"].as_str())
            .collect();
        assert_eq!(texts.len(), 2);
        assert!(texts[0].contains("ENGRAM.MANAGED_FRESHNESS.TIMEOUT"));
        assert!(texts[0].contains("freshness:\"eventual\""));
        assert!(texts[0].contains("autoUpdate:false"));
        assert!(texts[0].contains("retryable"));
        assert!(texts[1].contains("ZG.ENGINE.RESOURCE_BUSY"));
        assert_eq!(
            result["_meta"]["engram_error"]["escape_hatch"]["autoUpdate"],
            false
        );

        // Idempotent: a second pass must not stack notes.
        assert!(!annotate_managed_freshness_timeout(&mut result));
        assert_eq!(result["content"].as_array().unwrap().len(), 2);

        // A non-object _meta must not suppress the machine-readable marker.
        let mut opaque_meta = json!({
            "isError": true,
            "_meta": "opaque",
            "content": [{"type": "text", "text": "error[ZG.ENGINE.RESOURCE_BUSY]: timed out waiting for search refresh admission"}]
        });
        assert!(annotate_managed_freshness_timeout(&mut opaque_meta));
        assert_eq!(
            opaque_meta["_meta"]["engram_error"]["kind"],
            "managed_freshness_timeout"
        );
    }

    #[test]
    fn unrelated_tool_errors_are_left_alone() {
        let mut other = json!({
            "isError": true,
            "content": [{"type": "text", "text": "error[ZG.ENGINE.NOT_FOUND]: no such root"}]
        });
        let before = other.clone();
        assert!(!annotate_managed_freshness_timeout(&mut other));
        assert_eq!(other, before);

        // A successful result that merely quotes the error text is not an error.
        let mut healthy = json!({
            "isError": false,
            "content": [{"type": "text", "text": "ZG.ENGINE.RESOURCE_BUSY: timed out waiting for search refresh admission"}]
        });
        let before = healthy.clone();
        assert!(!annotate_managed_freshness_timeout(&mut healthy));
        assert_eq!(healthy, before);
    }

    #[test]
    fn timeout_note_matches_the_real_report_and_edge_shapes() {
        // Mirror of the live daemon report, including the error location line.
        let real = "error[ZG.ENGINE.RESOURCE_BUSY]: timed out waiting for search refresh admission\n\
                    error location: crates/zg-daemon/src/workspace_runtime.rs:1349:22\nretryable: true";
        assert!(is_managed_freshness_timeout(real));
        assert!(!is_managed_freshness_timeout(
            "error[ZG.ENGINE.NOT_FOUND]: no such root"
        ));

        let mut non_object = json!(["not", "an", "object"]);
        assert!(!annotate_managed_freshness_timeout(&mut non_object));

        let mut no_content = json!({"isError": true});
        assert!(!annotate_managed_freshness_timeout(&mut no_content));

        let mut textless = json!({"isError": true, "content": [{"type": "image"}]});
        assert!(!annotate_managed_freshness_timeout(&mut textless));

        // A note that is no longer first still suppresses a second prepend.
        let mut already = json!({
            "isError": true,
            "content": [
                {"type": "text", "text": "upstream: error[ZG.ENGINE.RESOURCE_BUSY]: timed out waiting for search refresh admission"},
                {"type": "text", "text": managed_freshness_timeout_text()}
            ]
        });
        let before = already.clone();
        assert!(!annotate_managed_freshness_timeout(&mut already));
        assert_eq!(already, before);
    }

    #[test]
    fn timeout_note_survives_freshness_and_modern_envelopes() {
        let mut result = json!({
            "isError": true,
            "content": [{"type": "text", "text": "error[ZG.ENGINE.RESOURCE_BUSY]: timed out waiting for search refresh admission"}]
        });
        assert!(annotate_managed_freshness_timeout(&mut result));
        crate::freshness::attach_freshness(
            &mut result,
            &crate::freshness::freshness_for_static("alpha", Some("/w")),
        );
        crate::protocol::modernize_result(&mut result, false);

        assert!(result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(MANAGED_FRESHNESS_TIMEOUT_MARKER));
        assert_eq!(
            result["_meta"]["engram_error"]["kind"],
            "managed_freshness_timeout"
        );
        assert!(result["_meta"]["engram_freshness"].is_object());
        assert_eq!(result["resultType"], "complete");
    }

    #[test]
    fn retryable_raw_tools_match_the_gateway_contract() {
        assert!(is_retryable_raw_tool("docs_recall"));
        assert!(!is_retryable_raw_tool("retain"));
    }

    #[test]
    fn alias_prefers_zg_over_code_regardless_of_public_name_order() {
        let mut catalog = build_catalog(vec![
            ("code".into(), vec![tool("zvec_grep_rg")]),
            ("zg".into(), vec![tool("zvec_grep_rg")]),
        ]);
        // `code` owns the unqualified name and `zg` is qualified, so a sorted
        // public-name scan would pick code first.
        assert_eq!(
            catalog.routes["zvec_grep_rg"],
            ("code".into(), "zvec_grep_rg".into())
        );
        assert_eq!(
            inject_search_for_pattern(&mut catalog).as_deref(),
            Some("zg")
        );
        assert_eq!(
            catalog.routes["search_for_pattern"],
            ("zg".into(), "zvec_grep_rg".into())
        );
    }

    #[test]
    fn duplicate_raw_names_survive_a_refresh() {
        let first = build_catalog_reserved(
            vec![(
                "code".into(),
                vec![tool("shared_name"), tool("shared_name")],
            )],
            &BTreeMap::new(),
        );
        let first_names: Vec<&str> = first
            .0
            .tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(first_names, vec!["shared_name", "code_shared_name"]);

        let second = build_catalog_reserved(
            vec![(
                "code".into(),
                vec![tool("shared_name"), tool("shared_name")],
            )],
            &first.1,
        );
        let second_names: Vec<&str> = second
            .0
            .tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(second_names, first_names);
        assert_eq!(
            second.0.routes["shared_name"],
            ("code".into(), "shared_name".into())
        );
        assert_eq!(
            second.0.routes["code_shared_name"],
            ("code".into(), "shared_name".into())
        );
    }

    #[test]
    fn reservations_keep_public_names_bound_across_refresh() {
        let first = build_catalog_reserved(
            vec![
                ("code".into(), vec![tool("shared_name")]),
                ("serena".into(), vec![tool("shared_name")]),
            ],
            &BTreeMap::new(),
        );
        assert_eq!(
            first.0.routes["shared_name"],
            ("code".into(), "shared_name".into())
        );
        assert_eq!(
            first.0.routes["serena_shared_name"],
            ("serena".into(), "shared_name".into())
        );

        let second =
            build_catalog_reserved(vec![("serena".into(), vec![tool("shared_name")])], &first.1);
        assert!(!second.0.routes.contains_key("shared_name"));
        assert_eq!(
            second.0.routes["serena_shared_name"],
            ("serena".into(), "shared_name".into())
        );
    }

    #[test]
    fn alias_schema_exposes_max_answer_chars() {
        let alias = search_for_pattern_tool();
        assert_eq!(
            alias["inputSchema"]["properties"]["max_answer_chars"]["default"],
            -1
        );
        assert!(alias["description"]
            .as_str()
            .unwrap()
            .contains("max_answer_chars"));
    }
}
