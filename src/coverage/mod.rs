use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use thiserror::Error;

use crate::graph::{DependencyGraph, EdgeData, EdgeKind, SymbolSet};

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum CoverageError {
    #[error("Failed to read coverage file: {0}")]
    IoError(String),
    #[error("Failed to parse coverage JSON: {0}")]
    ParseError(String),
}

/// Loads runtime coverage edges `(test_rel_path, source_rel_path)` from a JSON file
/// or directory of JSON files, auto-detecting per-test maps, wrapped test lists,
/// V8 coverage payloads, and Istanbul `coverage-final.json` files.
///
/// Returned edges are normalized relative to `root`, filtered to exclude
/// `node_modules`, paths outside `root`, and self-edges, then deduplicated and
/// sorted deterministically.
pub fn load_coverage_edges(
    coverage_path: &Path,
    root: &Path,
) -> Result<Vec<(PathBuf, PathBuf)>, CoverageError> {
    let root_ctx = RootContext::new(root);
    let mut edges = Vec::new();

    if coverage_path.is_dir() {
        let mut json_files = Vec::new();
        collect_json_files(coverage_path, &mut json_files)?;
        json_files.sort();
        for file_path in json_files {
            load_single_coverage_file(&file_path, &root_ctx, &mut edges)?;
        }
    } else {
        load_single_coverage_file(coverage_path, &root_ctx, &mut edges)?;
    }

    edges.sort();
    edges.dedup();
    Ok(edges)
}

/// Merges runtime coverage `(test_path, source_path)` edges into `graph`.
///
/// For each pair where both files exist in `graph` (resolved relative to `root`),
/// adds or merges edge `test_id -> source_id` with
/// `EdgeData { kind: EdgeKind::RuntimeCoverage, symbols: SymbolSet::All }`.
/// Returns the count of newly added edges.
pub fn merge_coverage_into_graph(
    graph: &mut DependencyGraph,
    root: &Path,
    edges: &[(PathBuf, PathBuf)],
) -> usize {
    let mut added = 0;

    for (test_path, source_path) in edges {
        let Some(test_id) = graph.get_file_id_relative(root, test_path) else {
            continue;
        };
        let Some(source_id) = graph.get_file_id_relative(root, source_path) else {
            continue;
        };
        if test_id == source_id {
            continue;
        }

        let already_exists = graph.inner_graph().find_edge(test_id, source_id).is_some();
        graph.add_dependency_with_data(
            test_id,
            source_id,
            EdgeData {
                kind: EdgeKind::RuntimeCoverage,
                symbols: SymbolSet::All,
            },
        );
        if !already_exists {
            added += 1;
        }
    }

    added
}

struct RootContext {
    norm_root: PathBuf,
    norm_canon_root: Option<PathBuf>,
}

impl RootContext {
    fn new(root: &Path) -> Self {
        let norm_root = DependencyGraph::normalize_rel_path(root);
        let norm_canon_root = std::fs::canonicalize(root)
            .ok()
            .map(|p| DependencyGraph::normalize_rel_path(&p));
        Self {
            norm_root,
            norm_canon_root,
        }
    }

    fn normalize_path(&self, raw: &str) -> Option<PathBuf> {
        let parsed = parse_coverage_path(raw)?;
        let norm = DependencyGraph::normalize_rel_path(Path::new(&parsed));
        if norm.as_os_str().is_empty() || norm == Path::new(".") {
            return None;
        }

        let rel = if is_absolute_normalized(&norm) {
            self.strip_root_from_abs(&norm)?
        } else {
            norm
        };

        if rel.as_os_str().is_empty()
            || rel == Path::new(".")
            || is_absolute_normalized(&rel)
            || has_parent_dir(&rel)
            || is_in_node_modules(&rel)
        {
            return None;
        }

        Some(rel)
    }

    fn strip_root_from_abs(&self, norm_abs: &Path) -> Option<PathBuf> {
        if let Some(rel) = strip_normalized_prefix(norm_abs, &self.norm_root) {
            return Some(rel);
        }
        if let Some(ref canon_root) = self.norm_canon_root
            && let Some(rel) = strip_normalized_prefix(norm_abs, canon_root)
        {
            return Some(rel);
        }
        if let Ok(canon_path) = std::fs::canonicalize(norm_abs) {
            let norm_canon_path = DependencyGraph::normalize_rel_path(&canon_path);
            if let Some(ref canon_root) = self.norm_canon_root
                && let Some(rel) = strip_normalized_prefix(&norm_canon_path, canon_root)
            {
                return Some(rel);
            }
            if let Some(rel) = strip_normalized_prefix(&norm_canon_path, &self.norm_root) {
                return Some(rel);
            }
        }
        None
    }
}

fn collect_json_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), CoverageError> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| CoverageError::IoError(format!("{}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| CoverageError::IoError(format!("{}: {e}", dir.display())))?;
        let path = entry.path();
        if path.is_dir() {
            collect_json_files(&path, out)?;
        } else if path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            out.push(path);
        }
    }
    Ok(())
}

fn load_single_coverage_file(
    path: &Path,
    root_ctx: &RootContext,
    edges: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), CoverageError> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| CoverageError::IoError(format!("{}: {e}", path.display())))?;
    let value: Value = serde_json::from_str(&content)
        .map_err(|e| CoverageError::ParseError(format!("{}: {e}", path.display())))?;
    extract_edges_from_value(&value, None, root_ctx, edges)
}

fn extract_edges_from_value(
    value: &Value,
    default_test: Option<&str>,
    root_ctx: &RootContext,
    edges: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), CoverageError> {
    match value {
        Value::Array(items) => {
            for item in items {
                let Some(obj) = item.as_object() else {
                    return Err(CoverageError::ParseError(
                        "Expected object entries in coverage array".to_string(),
                    ));
                };
                extract_from_test_record(obj, default_test, root_ctx, edges)?;
            }
            Ok(())
        }
        Value::Object(map) => extract_from_object(map, default_test, root_ctx, edges),
        _ => Err(CoverageError::ParseError(
            "Coverage JSON root must be an object or array".to_string(),
        )),
    }
}

fn extract_from_object(
    map: &serde_json::Map<String, Value>,
    default_test: Option<&str>,
    root_ctx: &RootContext,
    edges: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), CoverageError> {
    // Format C: Single V8 coverage object `{ "test": "...", "result": [...] }`.
    if let Some(result_arr) = map.get("result").and_then(Value::as_array)
        && (extract_test_name(map).is_some()
            || default_test.is_some()
            || result_arr.iter().any(Value::is_object))
    {
        if let Some(test_name) = extract_test_name(map).or(default_test) {
            extract_v8_result(test_name, result_arr, root_ctx, edges);
        }
        return Ok(());
    }

    // Single wrapped test record `{ "test": "...", "files": [...] }` or `{ "test": "...", "coverageMap": ... }`.
    if let Some(test_name) = extract_test_name(map) {
        if let Some(files) = map.get("files").and_then(Value::as_array) {
            extract_file_list(test_name, files, root_ctx, edges);
            return Ok(());
        }
        if let Some(cov_map) = map.get("coverageMap").or_else(|| map.get("coverage"))
            && (cov_map.is_object() || cov_map.is_array())
        {
            return extract_edges_from_value(cov_map, Some(test_name), root_ctx, edges);
        }
    }

    // Format B: Wrapped `{ "tests": [...] }` or `{ "coverageMap": ... }`.
    if !is_istanbul_file_entry_without_tests(map)
        && let Some(tests_val) = map.get("tests")
    {
        if let Some(arr) = tests_val.as_array()
            && (arr.is_empty() || arr.iter().any(Value::is_object))
        {
            for item in arr {
                if let Some(obj) = item.as_object() {
                    extract_from_test_record(obj, default_test, root_ctx, edges)?;
                }
            }
            return Ok(());
        }
        if let Some(obj) = tests_val.as_object() {
            return extract_from_object(obj, default_test, root_ctx, edges);
        }
    }

    if let Some(cov_map) = map.get("coverageMap")
        && (cov_map.is_object() || cov_map.is_array())
    {
        return extract_edges_from_value(cov_map, default_test, root_ctx, edges);
    }

    // Format A (per-test map) and Format D (Istanbul coverage-final.json).
    for (key, val) in map {
        match val {
            Value::Array(items) => {
                extract_file_list(key, items, root_ctx, edges);
            }
            Value::Object(obj) => {
                if let Some(files) = obj.get("files").and_then(Value::as_array) {
                    extract_file_list(key, files, root_ctx, edges);
                } else if let Some(result) = obj.get("result").and_then(Value::as_array) {
                    extract_v8_result(key, result, root_ctx, edges);
                } else if let Some(cov_map) = obj.get("coverageMap")
                    && (cov_map.is_object() || cov_map.is_array())
                {
                    extract_edges_from_value(cov_map, Some(key), root_ctx, edges)?;
                } else if is_istanbul_file_entry(obj) {
                    extract_istanbul_file_entry(key, obj, default_test, root_ctx, edges);
                } else {
                    // Format A with nested Istanbul file map keyed by path.
                    for (nested_key, nested_val) in obj {
                        if let Some(nested_obj) = nested_val.as_object()
                            && is_istanbul_file_entry(nested_obj)
                        {
                            extract_istanbul_file_entry(
                                nested_key,
                                nested_obj,
                                Some(key),
                                root_ctx,
                                edges,
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }

    Ok(())
}

fn extract_from_test_record(
    obj: &serde_json::Map<String, Value>,
    default_test: Option<&str>,
    root_ctx: &RootContext,
    edges: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), CoverageError> {
    let test_name = extract_test_name(obj).or(default_test);

    if let Some(result) = obj.get("result").and_then(Value::as_array)
        && let Some(test_name) = test_name
    {
        extract_v8_result(test_name, result, root_ctx, edges);
    }

    if let Some(files) = obj.get("files").and_then(Value::as_array)
        && let Some(test_name) = test_name
    {
        extract_file_list(test_name, files, root_ctx, edges);
    }

    if let Some(cov_map) = obj.get("coverageMap").or_else(|| obj.get("coverage"))
        && (cov_map.is_object() || cov_map.is_array())
    {
        extract_edges_from_value(cov_map, test_name, root_ctx, edges)?;
    }

    Ok(())
}

fn extract_test_name(obj: &serde_json::Map<String, Value>) -> Option<&str> {
    ["test", "testFile", "testPath"]
        .into_iter()
        .find_map(|key| {
            obj.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
}

fn extract_file_list(
    raw_test: &str,
    items: &[Value],
    root_ctx: &RootContext,
    edges: &mut Vec<(PathBuf, PathBuf)>,
) {
    for item in items {
        match item {
            Value::String(src) => push_edge(raw_test, src, root_ctx, edges),
            Value::Object(obj) if obj.get("url").is_some() => {
                if is_v8_script_executed(obj)
                    && let Some(url) = obj.get("url").and_then(Value::as_str)
                {
                    push_edge(raw_test, url, root_ctx, edges);
                }
            }
            _ => {}
        }
    }
}

fn extract_v8_result(
    raw_test: &str,
    scripts: &[Value],
    root_ctx: &RootContext,
    edges: &mut Vec<(PathBuf, PathBuf)>,
) {
    for script in scripts {
        let Some(obj) = script.as_object() else {
            continue;
        };
        if !is_v8_script_executed(obj) {
            continue;
        }
        if let Some(url) = obj.get("url").and_then(Value::as_str) {
            push_edge(raw_test, url, root_ctx, edges);
        }
    }
}

fn is_v8_script_executed(entry: &serde_json::Map<String, Value>) -> bool {
    let Some(functions) = entry.get("functions").and_then(Value::as_array) else {
        return false;
    };
    functions.iter().any(|func| {
        func.get("ranges")
            .and_then(Value::as_array)
            .is_some_and(|ranges| {
                ranges
                    .iter()
                    .any(|range| range.get("count").is_some_and(json_count_is_positive))
            })
    })
}

fn is_istanbul_file_entry_without_tests(obj: &serde_json::Map<String, Value>) -> bool {
    obj.get("s").is_some_and(Value::is_object)
        || obj.get("f").is_some_and(Value::is_object)
        || obj.get("b").is_some_and(Value::is_object)
        || obj.get("statementMap").is_some_and(Value::is_object)
        || obj.get("fnMap").is_some_and(Value::is_object)
        || obj.get("branchMap").is_some_and(Value::is_object)
        || obj
            .get("coveredBy")
            .is_some_and(|v| v.is_array() || v.is_string())
        || obj.get("path").is_some_and(Value::is_string)
}

fn is_istanbul_file_entry(obj: &serde_json::Map<String, Value>) -> bool {
    is_istanbul_file_entry_without_tests(obj)
        || obj.get("tests").is_some_and(|v| {
            v.is_string()
                || v.as_array()
                    .is_some_and(|arr| arr.iter().all(Value::is_string))
        })
}

fn is_istanbul_entry_executed(obj: &serde_json::Map<String, Value>) -> bool {
    let s_map = obj.get("s").and_then(Value::as_object);
    let f_map = obj.get("f").and_then(Value::as_object);
    let b_map = obj.get("b").and_then(Value::as_object);

    if s_map.is_none() && f_map.is_none() && b_map.is_none() {
        return true;
    }

    if s_map.is_some_and(|m| m.values().any(json_count_is_positive)) {
        return true;
    }
    if f_map.is_some_and(|m| m.values().any(json_count_is_positive)) {
        return true;
    }
    if b_map.is_some_and(|m| {
        m.values().any(|branch| match branch {
            Value::Array(counts) => counts.iter().any(json_count_is_positive),
            other => json_count_is_positive(other),
        })
    }) {
        return true;
    }

    false
}

fn extract_istanbul_file_entry(
    key: &str,
    obj: &serde_json::Map<String, Value>,
    default_test: Option<&str>,
    root_ctx: &RootContext,
    edges: &mut Vec<(PathBuf, PathBuf)>,
) {
    if !is_istanbul_entry_executed(obj) {
        return;
    }

    let source_path = obj
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .unwrap_or(key);

    if let Some(test_name) = default_test {
        push_edge(test_name, source_path, root_ctx, edges);
    }

    for field in ["tests", "coveredBy", "test"] {
        if let Some(val) = obj.get(field) {
            match val {
                Value::String(test_name) => push_edge(test_name, source_path, root_ctx, edges),
                Value::Array(items) => {
                    for item in items {
                        if let Some(test_name) = item.as_str() {
                            push_edge(test_name, source_path, root_ctx, edges);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn json_count_is_positive(value: &Value) -> bool {
    value.as_u64().is_some_and(|n| n > 0)
        || value.as_i64().is_some_and(|n| n > 0)
        || value.as_f64().is_some_and(|n| n > 0.0)
}

fn push_edge(
    raw_test: &str,
    raw_source: &str,
    root_ctx: &RootContext,
    edges: &mut Vec<(PathBuf, PathBuf)>,
) {
    let Some(test_rel) = root_ctx.normalize_path(raw_test) else {
        return;
    };
    let Some(source_rel) = root_ctx.normalize_path(raw_source) else {
        return;
    };
    if test_rel != source_rel {
        edges.push((test_rel, source_rel));
    }
}

fn parse_coverage_path(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }

    if raw.len() >= 7 && raw.as_bytes()[..7].eq_ignore_ascii_case(b"file://") {
        let mut rest = &raw[7..];
        if let Some(pos) = rest.find(['?', '#']) {
            rest = &rest[..pos];
        }
        if rest.len() >= 10
            && rest.as_bytes()[..9].eq_ignore_ascii_case(b"localhost")
            && rest.as_bytes()[9] == b'/'
        {
            rest = &rest[9..];
        }
        let decoded = percent_decode(rest);
        let bytes = decoded.as_bytes();
        let cleaned = if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
            && (bytes.len() == 3 || bytes[3] == b'/' || bytes[3] == b'\\')
        {
            decoded[1..].to_string()
        } else {
            decoded
        };
        if cleaned.is_empty() {
            return None;
        }
        return Some(cleaned);
    }

    // Reject non-file URI schemes (`node:...`, `http://...`, `webpack://...`, `data:...`),
    // while allowing Windows drive prefixes (`C:\...`, `C:/...`).
    if let Some(colon_idx) = raw.find(':') {
        let before_colon = &raw[..colon_idx];
        let has_slash_before = before_colon.contains('/') || before_colon.contains('\\');
        let is_windows_drive =
            before_colon.len() == 1 && before_colon.as_bytes()[0].is_ascii_alphabetic();
        if !has_slash_before && !is_windows_drive {
            return None;
        }
    }

    Some(raw.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn has_windows_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_absolute_normalized(path: &Path) -> bool {
    if path.is_absolute() {
        return true;
    }
    let s = path.to_string_lossy();
    s.starts_with('/') || has_windows_drive_prefix(&s)
}

fn strip_normalized_prefix(path: &Path, prefix: &Path) -> Option<PathBuf> {
    if !is_absolute_normalized(prefix) {
        return None;
    }
    if let Ok(rel) = path.strip_prefix(prefix) {
        let norm_rel = DependencyGraph::normalize_rel_path(rel);
        return (!norm_rel.as_os_str().is_empty() && norm_rel != Path::new("."))
            .then_some(norm_rel);
    }

    let path_str = path.to_string_lossy();
    let prefix_str = prefix.to_string_lossy();
    if has_windows_drive_prefix(&path_str)
        && has_windows_drive_prefix(&prefix_str)
        && path_str.as_bytes()[0].eq_ignore_ascii_case(&prefix_str.as_bytes()[0])
    {
        let mut adjusted = String::with_capacity(path_str.len());
        adjusted.push(prefix_str.as_bytes()[0] as char);
        adjusted.push_str(&path_str[1..]);
        if let Ok(rel) = Path::new(&adjusted).strip_prefix(prefix) {
            let norm_rel = DependencyGraph::normalize_rel_path(rel);
            return (!norm_rel.as_os_str().is_empty() && norm_rel != Path::new("."))
                .then_some(norm_rel);
        }
    }

    None
}

fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

fn is_in_node_modules(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(seg) if seg == "node_modules"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::affected::AffectedTestFinder;
    use crate::git::ChangeSet;
    use tempfile::TempDir;

    #[test]
    fn loads_per_test_coverage_map_and_variants() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        let cov_file = root.join("coverage.json");

        let hit_path = root
            .join("src/istanbul_hit.ts")
            .to_string_lossy()
            .into_owned();
        let miss_path = root
            .join("src/istanbul_miss.ts")
            .to_string_lossy()
            .into_owned();
        let mut nested_istanbul = serde_json::Map::new();
        nested_istanbul.insert(
            hit_path.clone(),
            serde_json::json!({
                "path": hit_path,
                "s": { "0": 2 }
            }),
        );
        nested_istanbul.insert(
            miss_path.clone(),
            serde_json::json!({
                "path": miss_path,
                "s": { "0": 0 }
            }),
        );

        let payload = serde_json::json!({
            "src/b.spec.ts": ["./src/plugin.ts", "src/helper.ts", "src/plugin.ts"],
            "src/a.spec.ts": {
                "files": ["src/runtime_plugin.ts"]
            },
            "src/c.spec.ts": Value::Object(nested_istanbul)
        });
        std::fs::write(&cov_file, serde_json::to_string_pretty(&payload).unwrap()).unwrap();

        let edges = load_coverage_edges(&cov_file, root).expect("load coverage edges");
        assert_eq!(
            edges,
            vec![
                (
                    PathBuf::from("src/a.spec.ts"),
                    PathBuf::from("src/runtime_plugin.ts")
                ),
                (
                    PathBuf::from("src/b.spec.ts"),
                    PathBuf::from("src/helper.ts")
                ),
                (
                    PathBuf::from("src/b.spec.ts"),
                    PathBuf::from("src/plugin.ts")
                ),
                (
                    PathBuf::from("src/c.spec.ts"),
                    PathBuf::from("src/istanbul_hit.ts")
                ),
            ]
        );
    }

    #[test]
    fn loads_wrapped_per_test_list_and_coverage_map() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();

        let wrapped_tests = root.join("wrapped-tests.json");
        std::fs::write(
            &wrapped_tests,
            r#"{
                "tests": [
                    { "test": "src/a.spec.ts", "files": ["src/x.ts", "src/y.ts"] },
                    { "test": "src/b.spec.ts", "files": ["src/z.ts"] }
                ]
            }"#,
        )
        .unwrap();

        let edges = load_coverage_edges(&wrapped_tests, root).unwrap();
        assert_eq!(
            edges,
            vec![
                (PathBuf::from("src/a.spec.ts"), PathBuf::from("src/x.ts")),
                (PathBuf::from("src/a.spec.ts"), PathBuf::from("src/y.ts")),
                (PathBuf::from("src/b.spec.ts"), PathBuf::from("src/z.ts")),
            ]
        );

        let wrapped_map = root.join("wrapped-map.json");
        std::fs::write(
            &wrapped_map,
            r#"{
                "coverageMap": {
                    "src/a.spec.ts": ["src/x.ts"]
                }
            }"#,
        )
        .unwrap();

        let map_edges = load_coverage_edges(&wrapped_map, root).unwrap();
        assert_eq!(
            map_edges,
            vec![(PathBuf::from("src/a.spec.ts"), PathBuf::from("src/x.ts"))]
        );
    }

    #[test]
    fn loads_v8_coverage_with_file_urls_percent_encoding_and_counts() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        let norm_root = DependencyGraph::normalize_rel_path(root);
        let root_str = norm_root.to_string_lossy();
        let file_prefix = if root_str.starts_with('/') {
            format!("file://{root_str}")
        } else {
            format!("file:///{root_str}")
        };

        let cov_dir = root.join("v8-cov");
        std::fs::create_dir_all(&cov_dir).unwrap();

        let v8_single = serde_json::json!({
            "test": format!("{file_prefix}/src/a.spec.ts"),
            "result": [
                {
                    "url": format!("{file_prefix}/src/my%20plugin.ts"),
                    "functions": [
                        { "ranges": [{ "startOffset": 0, "endOffset": 10, "count": 0 }] },
                        { "ranges": [{ "startOffset": 10, "endOffset": 50, "count": 3 }] }
                    ]
                },
                {
                    "url": format!("{file_prefix}/src/never_executed.ts"),
                    "functions": [
                        { "ranges": [{ "startOffset": 0, "endOffset": 20, "count": 0 }] }
                    ]
                },
                {
                    "url": "node:internal/modules/cjs/loader",
                    "functions": [
                        { "ranges": [{ "count": 5 }] }
                    ]
                }
            ]
        });
        std::fs::write(
            cov_dir.join("run1.json"),
            serde_json::to_string_pretty(&v8_single).unwrap(),
        )
        .unwrap();

        let v8_array = serde_json::json!([
            {
                "test": "src/b.spec.ts",
                "result": [
                    {
                        "url": format!("{file_prefix}/src/dynamic.ts?v=42"),
                        "functions": [{ "ranges": [{ "count": 1 }] }]
                    }
                ]
            }
        ]);
        std::fs::write(
            cov_dir.join("run2.json"),
            serde_json::to_string_pretty(&v8_array).unwrap(),
        )
        .unwrap();

        let edges = load_coverage_edges(&cov_dir, root).expect("load v8 directory");
        assert_eq!(
            edges,
            vec![
                (
                    PathBuf::from("src/a.spec.ts"),
                    PathBuf::from("src/my plugin.ts")
                ),
                (
                    PathBuf::from("src/b.spec.ts"),
                    PathBuf::from("src/dynamic.ts")
                ),
            ]
        );
    }

    #[test]
    fn handles_windows_file_urls_cleanly() {
        let ctx = RootContext::new(Path::new("C:/repo/app"));
        assert_eq!(
            ctx.normalize_path("file:///C:/repo/app/src/my%20file.ts"),
            Some(PathBuf::from("src/my file.ts"))
        );
        assert_eq!(
            ctx.normalize_path("file:///c%3A/repo/app/src/other.ts"),
            Some(PathBuf::from("src/other.ts"))
        );
        assert_eq!(ctx.normalize_path("file:///D:/outside/src/x.ts"), None);
    }

    #[test]
    fn loads_istanbul_coverage_with_tests_and_covered_by_attribution() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        let cov_file = root.join("coverage-final.json");

        let hit_stmt = root.join("src/stmt.ts").to_string_lossy().into_owned();
        let hit_branch = root.join("src/branch.ts").to_string_lossy().into_owned();
        let unexecuted = root.join("src/dead.ts").to_string_lossy().into_owned();
        let meta_only = root.join("src/meta.ts").to_string_lossy().into_owned();

        let mut payload_map = serde_json::Map::new();
        payload_map.insert(
            hit_stmt.clone(),
            serde_json::json!({
                "path": hit_stmt,
                "s": { "0": 1, "1": 0 },
                "f": { "0": 0 },
                "tests": ["src/a.spec.ts"]
            }),
        );
        payload_map.insert(
            hit_branch.clone(),
            serde_json::json!({
                "path": hit_branch,
                "s": { "0": 0 },
                "b": { "0": [0, 2] },
                "coveredBy": ["src/b.spec.ts", "src/a.spec.ts"]
            }),
        );
        payload_map.insert(
            unexecuted.clone(),
            serde_json::json!({
                "path": unexecuted,
                "s": { "0": 0 },
                "f": { "0": 0 },
                "b": { "0": [0, 0] },
                "tests": ["src/a.spec.ts"]
            }),
        );
        payload_map.insert(
            meta_only.clone(),
            serde_json::json!({
                "path": meta_only,
                "coveredBy": ["src/c.spec.ts"]
            }),
        );
        let payload = Value::Object(payload_map);
        std::fs::write(&cov_file, serde_json::to_string_pretty(&payload).unwrap()).unwrap();

        let edges = load_coverage_edges(&cov_file, root).expect("load istanbul");
        assert_eq!(
            edges,
            vec![
                (
                    PathBuf::from("src/a.spec.ts"),
                    PathBuf::from("src/branch.ts")
                ),
                (PathBuf::from("src/a.spec.ts"), PathBuf::from("src/stmt.ts")),
                (
                    PathBuf::from("src/b.spec.ts"),
                    PathBuf::from("src/branch.ts")
                ),
                (PathBuf::from("src/c.spec.ts"), PathBuf::from("src/meta.ts")),
            ]
        );
    }

    #[test]
    fn filters_node_modules_outside_root_and_self_edges() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        let cov_file = root.join("coverage.json");

        let payload = serde_json::json!({
            "src/a.spec.ts": [
                "src/a.spec.ts",
                root.join("src/a.spec.ts").to_string_lossy().to_string(),
                "node_modules/lodash/index.js",
                "packages/web/node_modules/pkg/index.js",
                "/completely/outside/project/src/other.ts",
                "../outside/file.ts",
                "node:fs",
                "src/valid.ts"
            ]
        });
        std::fs::write(&cov_file, serde_json::to_string_pretty(&payload).unwrap()).unwrap();

        let edges = load_coverage_edges(&cov_file, root).unwrap();
        assert_eq!(
            edges,
            vec![(
                PathBuf::from("src/a.spec.ts"),
                PathBuf::from("src/valid.ts")
            )]
        );
    }

    #[test]
    fn merge_coverage_into_graph_links_runtime_only_dependency_for_affected_finder() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();

        let mut graph = DependencyGraph::new();
        let test_id = graph.add_file(PathBuf::from("src/plugin.spec.ts"), true);
        let runtime_id = graph.add_file(PathBuf::from("src/runtime_plugin.ts"), false);
        let _unrelated_id = graph.add_file(PathBuf::from("src/unrelated.spec.ts"), true);

        // Zero static imports exist before merging coverage.
        let changes = ChangeSet {
            modified: vec![PathBuf::from("src/runtime_plugin.ts")],
            ..Default::default()
        };
        let before = AffectedTestFinder::new(&graph).find_affected(&changes);
        assert!(before.tests.is_empty());

        let edges = vec![
            (
                PathBuf::from("src/plugin.spec.ts"),
                PathBuf::from("src/runtime_plugin.ts"),
            ),
            // Unknown file not in graph should be skipped gracefully.
            (
                PathBuf::from("src/plugin.spec.ts"),
                PathBuf::from("src/not_in_graph.ts"),
            ),
        ];

        let added = merge_coverage_into_graph(&mut graph, root, &edges);
        assert_eq!(added, 1);

        // Re-merging identical edges adds 0 new edges.
        let added_again = merge_coverage_into_graph(&mut graph, root, &edges);
        assert_eq!(added_again, 0);

        let edge_data = graph
            .get_dependencies_with_edges(test_id)
            .into_iter()
            .find(|(dep, _)| *dep == runtime_id)
            .map(|(_, data)| data.clone());
        assert_eq!(
            edge_data,
            Some(EdgeData {
                kind: EdgeKind::RuntimeCoverage,
                symbols: SymbolSet::All,
            })
        );

        let after = AffectedTestFinder::new(&graph).find_affected(&changes);
        assert_eq!(after.tests, vec![PathBuf::from("src/plugin.spec.ts")]);
    }

    #[test]
    fn returns_errors_for_missing_or_invalid_coverage_files() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();

        let missing = root.join("does-not-exist.json");
        assert!(matches!(
            load_coverage_edges(&missing, root),
            Err(CoverageError::IoError(_))
        ));

        let invalid = root.join("broken.json");
        std::fs::write(&invalid, "{ not valid json").unwrap();
        assert!(matches!(
            load_coverage_edges(&invalid, root),
            Err(CoverageError::ParseError(_))
        ));
    }
}
