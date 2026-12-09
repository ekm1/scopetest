use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use ignore::WalkBuilder;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Decorator, Expression, MemberExpression, ObjectProperty, ObjectPropertyKind, PropertyKey,
    StringLiteral,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::SourceType;

use crate::config::Config;
use crate::graph::{DependencyGraph, EdgeData, EdgeKind, FileId, FileNode, NodeKind, SymbolSet};
use crate::resolver::{PathResolver, ResolveOutcome};

const FALLBACK_EXTENSIONS: &[&str] =
    &[".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];

const CONVENTION_STEMS: &[&str] = &[
    "layout",
    "template",
    "error",
    "loading",
    "not-found",
    "middleware",
    "_app",
    "_document",
    "+layout",
    "+layout.server",
    "+error",
];

/// Returns `true` if `path` has a `.vue` or `.svelte` extension (case-insensitive).
pub fn is_sfc_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("vue") || ext.eq_ignore_ascii_case("svelte"))
}

/// Returns `true` if any non-comment `<script>` block in an SFC declares TypeScript
/// (`lang="ts"`, `lang='ts'`, `lang="tsx"`, or `lang='tsx'`, case-insensitive).
pub fn sfc_uses_typescript(source: &str) -> bool {
    scan_sfc_script_blocks(source)
        .into_iter()
        .any(|block| script_attrs_use_typescript(block.attrs))
}

/// Extracts and concatenates all `<script ...>...</script>` block bodies from a Vue or
/// Svelte SFC, skipping HTML comments (`<!-- ... -->`) and handling multiple script blocks.
pub fn extract_sfc_scripts(source: &str) -> String {
    let blocks = scan_sfc_script_blocks(source);
    let mut out = String::new();
    for block in blocks {
        let trimmed = block.body.trim_matches(['\r', '\n']);
        if trimmed.trim().is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(trimmed);
    }
    out
}

struct SfcScriptBlock<'a> {
    attrs: &'a str,
    body: &'a str,
}

fn scan_sfc_script_blocks(source: &str) -> Vec<SfcScriptBlock<'_>> {
    let mut blocks = Vec::new();
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;

    while pos < len {
        if bytes[pos] != b'<' {
            match source[pos..].find('<') {
                Some(offset) => pos += offset,
                None => break,
            }
        }

        if source[pos..].starts_with("<!--") {
            match source[pos + 4..].find("-->") {
                Some(end_rel) => {
                    pos = pos + 4 + end_rel + 3;
                    continue;
                }
                None => break,
            }
        }

        if len - pos >= 7
            && bytes[pos..pos + 7].eq_ignore_ascii_case(b"<script")
            && (pos + 7 == len
                || bytes[pos + 7].is_ascii_whitespace()
                || bytes[pos + 7] == b'>'
                || bytes[pos + 7] == b'/')
        {
            let Some((tag_end, self_closing)) = find_html_tag_end(source, pos + 7) else {
                break;
            };
            let raw_attrs = &source[pos + 7..tag_end];
            let attrs = if self_closing {
                raw_attrs.trim_end().strip_suffix('/').unwrap_or(raw_attrs)
            } else {
                raw_attrs
            };

            if self_closing {
                blocks.push(SfcScriptBlock { attrs, body: "" });
                pos = tag_end + 1;
                continue;
            }

            let body_start = tag_end + 1;
            if let Some((body_end, close_tag_end)) = find_closing_script_tag(source, body_start) {
                blocks.push(SfcScriptBlock {
                    attrs,
                    body: &source[body_start..body_end],
                });
                pos = close_tag_end + 1;
            } else {
                blocks.push(SfcScriptBlock {
                    attrs,
                    body: &source[body_start..],
                });
                break;
            }
            continue;
        }

        pos += 1;
    }

    blocks
}

fn find_html_tag_end(source: &str, start: usize) -> Option<(usize, bool)> {
    let bytes = source.as_bytes();
    let mut quote: Option<u8> = None;
    for (offset, &b) in bytes[start..].iter().enumerate() {
        let idx = start + offset;
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            let self_closing = source[start..idx].trim_end().ends_with('/');
            return Some((idx, self_closing));
        }
    }
    None
}

fn find_closing_script_tag(source: &str, start: usize) -> Option<(usize, usize)> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = start;

    while i + 8 <= len {
        let rel = source[i..].find('<')?;
        i += rel;
        if i + 8 < len
            && bytes[i..i + 8].eq_ignore_ascii_case(b"</script")
            && (bytes[i + 8] == b'>' || bytes[i + 8].is_ascii_whitespace())
        {
            let after = i + 8;
            for (offset, &b) in bytes[after..].iter().enumerate() {
                if b == b'>' {
                    return Some((i, after + offset));
                }
            }
            return None;
        }
        i += 1;
    }

    None
}

fn script_attrs_use_typescript(attrs: &str) -> bool {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }

        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let name = &attrs[name_start..i];

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= len {
                break;
            }

            let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                let val_end = i;
                if i < len {
                    i += 1;
                }
                &attrs[val_start..val_end]
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                &attrs[val_start..i]
            };

            if name.eq_ignore_ascii_case("lang") {
                let trimmed = val.trim();
                if trimmed.eq_ignore_ascii_case("ts") || trimmed.eq_ignore_ascii_case("tsx") {
                    return true;
                }
            }
        }
    }

    false
}

#[derive(Default)]
struct WalkDiscovery {
    snapshots: Vec<PathBuf>,
    mocks: Vec<PathBuf>,
    test_configs: Vec<PathBuf>,
    convention_files: Vec<PathBuf>,
}

/// Applies implicit framework and asset dependency edges to `graph` and returns the
/// number of new edges added.
pub fn apply_framework_edges(
    root: &Path,
    config: &Config,
    graph: &mut DependencyGraph,
    resolver: &PathResolver,
) -> usize {
    apply_framework_edges_for_parsed(root, config, graph, resolver, None)
}

/// Applies implicit framework and asset dependency edges to `graph`.
///
/// When `angular_assets` is `Some(map)`, Angular component asset edges are resolved directly
/// from the pre-extracted URL map instead of re-reading every TypeScript file on disk.
/// When `angular_assets` is `None`, falls back to scanning `.ts` nodes on disk.
pub fn apply_framework_edges_for_parsed(
    root: &Path,
    config: &Config,
    graph: &mut DependencyGraph,
    resolver: &PathResolver,
    angular_assets: Option<&HashMap<PathBuf, Vec<String>>>,
) -> usize {
    let discovery = discover_framework_files(root, config);
    let initial_nodes = collect_initial_nodes(graph);

    let mut added = 0usize;
    added += apply_snapshot_edges(root, graph, &discovery.snapshots);
    added += apply_mock_edges(root, config, graph, resolver, &discovery.mocks);
    added += apply_convention_edges(
        root,
        config,
        graph,
        resolver,
        &initial_nodes,
        &discovery.convention_files,
    );
    added += apply_angular_component_edges(
        root,
        config,
        graph,
        resolver,
        &initial_nodes,
        angular_assets,
    );
    added += apply_test_config_edges(root, config, graph, resolver, &discovery.test_configs);

    added
}

/// Incrementally applies implicit framework and asset dependency edges for `touched_rel_paths`.
///
/// Always applies any pre-extracted `angular_assets` entries (`O(len(angular_assets))`), and
/// skips the repository directory walk completely when none of `touched_rel_paths` can affect
/// snapshots, `__mocks__`, framework conventions, or test config `setupFiles`.
pub fn apply_framework_edges_incremental(
    root: &Path,
    config: &Config,
    graph: &mut DependencyGraph,
    resolver: &PathResolver,
    touched_rel_paths: &[PathBuf],
    angular_assets: &HashMap<PathBuf, Vec<String>>,
) -> usize {
    let mut added =
        apply_angular_component_edges_from_map(root, config, graph, resolver, angular_assets);

    let mut need_snapshots = false;
    let mut need_mocks = false;
    let mut need_conventions = false;
    let mut need_test_configs = false;

    for raw_path in touched_rel_paths {
        let norm = DependencyGraph::normalize_rel_path(raw_path);
        let is_test = config.is_test_file(&norm)
            || graph
                .get_file_id_relative(root, &norm)
                .and_then(|id| graph.get_file_node(id))
                .is_some_and(|node| node.is_test || node.kind == NodeKind::Test);

        if is_snapshot_file(&norm) || is_test {
            need_snapshots = true;
        }
        if has_dir_component(&norm, "__mocks__") {
            need_mocks = true;
        }
        if convention_stem(&norm, config).is_some() || is_in_convention_dir(&norm) {
            need_conventions = true;
        }
        if is_test_config_file(&norm) || is_test {
            need_test_configs = true;
        }
    }

    if !need_snapshots && !need_mocks && !need_conventions && !need_test_configs {
        return added;
    }

    let discovery = discover_framework_files(root, config);

    if need_snapshots {
        added += apply_snapshot_edges(root, graph, &discovery.snapshots);
    }
    if need_mocks {
        added += apply_mock_edges(root, config, graph, resolver, &discovery.mocks);
    }
    if need_conventions {
        let initial_nodes = collect_initial_nodes(graph);
        added += apply_convention_edges(
            root,
            config,
            graph,
            resolver,
            &initial_nodes,
            &discovery.convention_files,
        );
    }
    if need_test_configs {
        added += apply_test_config_edges(root, config, graph, resolver, &discovery.test_configs);
    }

    added
}

fn collect_initial_nodes(graph: &DependencyGraph) -> Vec<(FileId, PathBuf, NodeKind, bool)> {
    let mut initial_nodes: Vec<(FileId, PathBuf, NodeKind, bool)> = graph
        .get_all_files()
        .into_iter()
        .filter_map(|id| {
            let node = graph.get_file_node(id)?;
            Some((id, node.path.clone(), node.kind, node.is_test))
        })
        .collect();
    initial_nodes.sort_by(|a, b| a.1.cmp(&b.1));
    initial_nodes
}

fn is_snapshot_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("snap"))
}

fn is_test_config_file(path: &Path) -> bool {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    file_name.starts_with("jest.config.")
        || file_name.starts_with("vitest.config.")
        || matches!(
            file_name,
            "vite.config.ts"
                | "vite.config.mts"
                | "vite.config.cts"
                | "vite.config.js"
                | "vite.config.mjs"
                | "vite.config.cjs"
                | "package.json"
        )
}

fn is_in_convention_dir(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    has_dir_component(parent, "app")
        || has_dir_component(parent, "pages")
        || has_dir_component(parent, "routes")
}

fn discover_framework_files(root: &Path, config: &Config) -> WalkDiscovery {
    let mut discovery = WalkDiscovery::default();
    let walk_root = root.to_path_buf();
    let filter_config = config.clone();

    let walker = WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }

            let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
            if is_dir
                && let Some(name) = entry.file_name().to_str()
                && matches!(
                    name,
                    "node_modules" | "dist" | "build" | ".git" | "coverage" | ".scopetest"
                )
            {
                return false;
            }

            let rel = entry
                .path()
                .strip_prefix(&walk_root)
                .unwrap_or(entry.path());
            let norm_rel = DependencyGraph::normalize_rel_path(rel);
            if filter_config.should_ignore(&norm_rel) {
                return false;
            }

            if is_dir && filter_config.should_ignore(&norm_rel.join("__scopetest_dir_probe__")) {
                return false;
            }

            true
        })
        .build();

    for entry in walker.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }

        let rel = path.strip_prefix(root).unwrap_or(path);
        let norm_rel = DependencyGraph::normalize_rel_path(rel);
        if config.should_ignore(&norm_rel) {
            continue;
        }

        if is_snapshot_file(&norm_rel) {
            discovery.snapshots.push(norm_rel.clone());
        }

        if has_dir_component(&norm_rel, "__mocks__") && is_supported_js_ts(&norm_rel, config) {
            discovery.mocks.push(norm_rel.clone());
        }

        if is_test_config_file(&norm_rel) {
            discovery.test_configs.push(norm_rel.clone());
        }

        if convention_stem(&norm_rel, config).is_some() {
            discovery.convention_files.push(norm_rel);
        }
    }

    discovery.snapshots.sort();
    discovery.snapshots.dedup();
    discovery.mocks.sort();
    discovery.mocks.dedup();
    discovery.test_configs.sort();
    discovery.test_configs.dedup();
    discovery.convention_files.sort();
    discovery.convention_files.dedup();

    discovery
}

fn get_or_add_asset_node(root: &Path, graph: &mut DependencyGraph, rel_path: &Path) -> FileId {
    let norm_rel = DependencyGraph::normalize_rel_path(rel_path);
    if let Some(id) = graph.get_file_id_relative(root, &norm_rel) {
        return id;
    }
    let node = FileNode::from_disk(root, norm_rel, false, NodeKind::Asset);
    graph.add_file_node(node)
}

fn add_edge_counted(
    graph: &mut DependencyGraph,
    from: FileId,
    to: FileId,
    kind: EdgeKind,
) -> usize {
    if from == to {
        return 0;
    }
    let before = graph.edge_count();
    graph.add_dependency_with_data(
        from,
        to,
        EdgeData {
            kind,
            symbols: SymbolSet::All,
        },
    );
    usize::from(graph.edge_count() > before)
}

fn is_in_dir(path: &Path, dir: &Path) -> bool {
    if dir.as_os_str().is_empty() || dir == Path::new(".") {
        !path.is_absolute()
    } else {
        path.starts_with(dir)
    }
}

fn has_dir_component(path: &Path, target: &str) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(part) if part == target))
}

fn is_supported_js_ts(path: &Path, config: &Config) -> bool {
    if config.is_supported_extension(path) {
        return true;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            let dot_ext = format!(".{}", ext.to_ascii_lowercase());
            FALLBACK_EXTENSIONS.contains(&dot_ext.as_str())
        })
}

fn collect_probe_extensions(config: &Config) -> Vec<String> {
    let mut exts = Vec::new();
    let mut seen = HashSet::new();
    for raw in config
        .extensions
        .iter()
        .map(String::as_str)
        .chain(FALLBACK_EXTENSIONS.iter().copied())
    {
        let normalized = if raw.starts_with('.') {
            raw.to_string()
        } else {
            format!(".{raw}")
        };
        if seen.insert(normalized.clone()) {
            exts.push(normalized);
        }
    }
    exts
}

fn is_package_root(root: &Path, resolver: &PathResolver, dir: &Path) -> bool {
    if dir.as_os_str().is_empty() || dir == Path::new(".") {
        return true;
    }
    let norm_dir = DependencyGraph::normalize_rel_path(dir);
    if resolver
        .workspace_packages()
        .values()
        .any(|pkg_rel| DependencyGraph::normalize_rel_path(pkg_rel) == norm_dir)
    {
        return true;
    }
    root.join(&norm_dir).join("package.json").is_file()
}

// ============================================================================
// Adapter A: Co-located __snapshots__/*.snap and *.snap
// ============================================================================

fn apply_snapshot_edges(root: &Path, graph: &mut DependencyGraph, snapshots: &[PathBuf]) -> usize {
    if snapshots.is_empty() {
        return 0;
    }

    let mut test_nodes: Vec<(FileId, PathBuf)> = graph
        .get_test_files()
        .into_iter()
        .filter_map(|id| {
            let path = graph.get_file_path(id)?;
            Some((id, path.to_path_buf()))
        })
        .collect();
    test_nodes.sort_by(|a, b| a.1.cmp(&b.1));

    let mut added = 0usize;

    for snap_rel in snapshots {
        let Some(snap_name) = snap_rel.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if snap_name.len() <= 5 || !snap_name[snap_name.len() - 5..].eq_ignore_ascii_case(".snap") {
            continue;
        }
        let target_name = &snap_name[..snap_name.len() - 5];

        let comps: Vec<Component<'_>> = snap_rel.components().collect();
        let snap_dir_pos = comps
            .iter()
            .rposition(|c| matches!(c, Component::Normal(s) if *s == "__snapshots__"));

        let mut candidates: Vec<PathBuf> = Vec::new();
        let search_base: PathBuf;

        if let Some(idx) = snap_dir_pos {
            let before_dir: PathBuf = comps[..idx].iter().collect();
            search_base = before_dir.clone();
            let after_comps = &comps[idx + 1..];
            if after_comps.len() > 1 {
                let after_sub: PathBuf = after_comps[..after_comps.len() - 1].iter().collect();
                candidates.push(before_dir.join(after_sub).join(target_name));
            }
            candidates.push(before_dir.join(target_name));
            if let Some(parent) = before_dir.parent()
                && !before_dir.as_os_str().is_empty()
            {
                candidates.push(parent.join(target_name));
            }
        } else {
            let parent_dir = snap_rel.parent().unwrap_or(Path::new(""));
            search_base = parent_dir.to_path_buf();
            candidates.push(parent_dir.join(target_name));
            if let Some(grandparent) = parent_dir.parent()
                && !parent_dir.as_os_str().is_empty()
            {
                candidates.push(grandparent.join(target_name));
            }
        }

        let mut matched_test_id: Option<FileId> = None;
        for cand in candidates {
            let norm_cand = DependencyGraph::normalize_rel_path(&cand);
            if let Some(id) = graph.get_file_id_relative(root, &norm_cand)
                && graph
                    .get_file_node(id)
                    .is_some_and(|n| n.kind != NodeKind::Asset)
            {
                matched_test_id = Some(id);
                break;
            }
        }

        if matched_test_id.is_none() && snap_dir_pos.is_some() {
            matched_test_id = test_nodes
                .iter()
                .find(|(_, path)| {
                    is_in_dir(path, &search_base)
                        && path.file_name().and_then(|n| n.to_str()) == Some(target_name)
                })
                .map(|(id, _)| *id);
        }

        if let Some(test_id) = matched_test_id {
            let snap_id = get_or_add_asset_node(root, graph, snap_rel);
            added += add_edge_counted(graph, test_id, snap_id, EdgeKind::Framework);
        }
    }

    added
}

// ============================================================================
// Adapter B: Jest manual __mocks__
// ============================================================================

fn apply_mock_edges(
    root: &Path,
    config: &Config,
    graph: &mut DependencyGraph,
    resolver: &PathResolver,
    mocks: &[PathBuf],
) -> usize {
    if mocks.is_empty() {
        return 0;
    }

    let probe_exts = collect_probe_extensions(config);
    let mut added = 0usize;

    for mock_rel in mocks {
        let comps: Vec<Component<'_>> = mock_rel.components().collect();
        let Some(mocks_idx) = comps
            .iter()
            .rposition(|c| matches!(c, Component::Normal(s) if *s == "__mocks__"))
        else {
            continue;
        };

        let after_strs: Vec<&str> = comps[mocks_idx + 1..]
            .iter()
            .filter_map(|c| match c {
                Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect();
        if after_strs.is_empty() {
            continue;
        }

        let prefix_dir: PathBuf = comps[..mocks_idx].iter().collect();
        let mock_subpath: PathBuf = comps[mocks_idx + 1..].iter().collect();
        let mock_id = get_or_add_asset_node(root, graph, mock_rel);

        let local_targets =
            find_local_mock_targets(root, graph, &prefix_dir, &mock_subpath, &probe_exts);

        if !local_targets.is_empty() {
            for target_id in local_targets {
                if target_id == mock_id {
                    continue;
                }
                added += add_edge_counted(graph, target_id, mock_id, EdgeKind::Framework);
                let dependents = graph.get_dependents(target_id);
                for dep_id in dependents {
                    added += add_edge_counted(graph, dep_id, mock_id, EdgeKind::Framework);
                }
            }
            continue;
        }

        if (prefix_dir.as_os_str().is_empty() || is_package_root(root, resolver, &prefix_dir))
            && let Some(pkg_name) = extract_mock_package_name(&after_strs)
        {
            let mut importers: Vec<PathBuf> = graph
                .external_deps()
                .iter()
                .filter(|(importer_rel, deps)| {
                    (prefix_dir.as_os_str().is_empty() || is_in_dir(importer_rel, &prefix_dir))
                        && deps.iter().any(|d| d == &pkg_name)
                })
                .map(|(importer_rel, _)| importer_rel.clone())
                .collect();
            importers.sort();

            for importer_rel in importers {
                if let Some(importer_id) = graph.get_file_id_relative(root, &importer_rel) {
                    added += add_edge_counted(graph, importer_id, mock_id, EdgeKind::Framework);
                }
            }
        }
    }

    added
}

fn find_local_mock_targets(
    root: &Path,
    graph: &DependencyGraph,
    prefix_dir: &Path,
    mock_subpath: &Path,
    probe_exts: &[String],
) -> Vec<FileId> {
    let mut candidates = Vec::new();
    candidates.push(prefix_dir.join(mock_subpath));

    if let Some(stem_rel) = strip_path_extension(mock_subpath) {
        let stem_str = stem_rel.to_string_lossy();
        for ext in probe_exts {
            candidates.push(prefix_dir.join(format!("{stem_str}{ext}")));
            candidates.push(prefix_dir.join(&stem_rel).join(format!("index{ext}")));
        }

        if stem_rel.file_name().is_some_and(|n| n == "index")
            && let Some(parent_stem) = stem_rel.parent()
            && !parent_stem.as_os_str().is_empty()
        {
            let parent_str = parent_stem.to_string_lossy();
            for ext in probe_exts {
                candidates.push(prefix_dir.join(format!("{parent_str}{ext}")));
            }
        }
    }

    let mut matched = Vec::new();
    let mut seen = HashSet::new();
    for cand in candidates {
        let norm_cand = DependencyGraph::normalize_rel_path(&cand);
        if let Some(id) = graph.get_file_id_relative(root, &norm_cand)
            && seen.insert(id)
        {
            matched.push(id);
        }
    }
    matched
}

fn strip_path_extension(path: &Path) -> Option<PathBuf> {
    let file_stem = path.file_stem()?.to_str()?;
    let parent = path.parent().unwrap_or(Path::new(""));
    Some(if parent.as_os_str().is_empty() {
        PathBuf::from(file_stem)
    } else {
        parent.join(file_stem)
    })
}

fn extract_mock_package_name(after_mocks: &[&str]) -> Option<String> {
    let first = *after_mocks.first()?;
    if first.starts_with('@') {
        let second = *after_mocks.get(1)?;
        let second_name = if after_mocks.len() == 2 {
            strip_file_extension_str(second)
        } else {
            second
        };
        if second_name.is_empty() {
            None
        } else {
            Some(format!("{first}/{second_name}"))
        }
    } else {
        let pkg = if after_mocks.len() == 1 {
            strip_file_extension_str(first)
        } else {
            first
        };
        if pkg.is_empty() {
            None
        } else {
            Some(pkg.to_string())
        }
    }
}

fn strip_file_extension_str(file_name: &str) -> &str {
    Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name)
}

// ============================================================================
// Adapter C: Next.js / Remix / SvelteKit convention files
// ============================================================================

fn apply_convention_edges(
    root: &Path,
    config: &Config,
    graph: &mut DependencyGraph,
    resolver: &PathResolver,
    initial_nodes: &[(FileId, PathBuf, NodeKind, bool)],
    discovered_conventions: &[PathBuf],
) -> usize {
    let mut conventions: Vec<(FileId, PathBuf, String)> = Vec::new();
    let mut seen_ids = HashSet::new();

    for (id, path, kind, _) in initial_nodes {
        if *kind == NodeKind::Asset {
            continue;
        }
        if let Some(stem) = convention_stem(path, config)
            && seen_ids.insert(*id)
        {
            conventions.push((*id, path.clone(), stem));
        }
    }

    for conv_rel in discovered_conventions {
        let Some(stem) = convention_stem(conv_rel, config) else {
            continue;
        };
        let norm_rel = DependencyGraph::normalize_rel_path(conv_rel);
        let conv_id = get_or_add_asset_node(root, graph, &norm_rel);
        if seen_ids.insert(conv_id) {
            conventions.push((conv_id, norm_rel, stem));
        }
    }

    conventions.sort_by(|a, b| a.1.cmp(&b.1));

    let mut added = 0usize;

    for (conv_id, conv_path, stem) in conventions {
        let conv_dir = conv_path.parent().unwrap_or(Path::new(""));
        if !is_valid_convention_dir(root, resolver, conv_dir, &stem) {
            continue;
        }

        for &(node_id, ref node_path, node_kind, is_test) in initial_nodes {
            if node_id == conv_id {
                continue;
            }
            if node_kind == NodeKind::Asset && !is_test {
                continue;
            }
            if is_in_dir(node_path, conv_dir) {
                added += add_edge_counted(graph, node_id, conv_id, EdgeKind::Framework);
            }
        }
    }

    added
}

fn convention_stem(path: &Path, config: &Config) -> Option<String> {
    if config.is_test_file(path) {
        return None;
    }
    if !(is_supported_js_ts(path, config) || is_sfc_file(path)) {
        return None;
    }
    let file_name = path.file_name()?.to_str()?;
    let stem = Path::new(file_name).file_stem()?.to_str()?;
    if CONVENTION_STEMS.contains(&stem) {
        Some(stem.to_string())
    } else if stem.starts_with('+')
        && let Some(base) = stem.strip_suffix(".server")
        && CONVENTION_STEMS.contains(&base)
    {
        Some(stem.to_string())
    } else {
        None
    }
}

fn is_valid_convention_dir(
    root: &Path,
    resolver: &PathResolver,
    conv_dir: &Path,
    stem: &str,
) -> bool {
    let is_root = conv_dir.as_os_str().is_empty() || conv_dir == Path::new(".");
    match stem {
        "middleware" => {
            if is_root || conv_dir == Path::new("src") {
                return true;
            }
            if is_package_root(root, resolver, conv_dir) {
                return true;
            }
            if conv_dir.file_name().is_some_and(|n| n == "src")
                && let Some(parent) = conv_dir.parent()
                && !parent.as_os_str().is_empty()
                && is_package_root(root, resolver, parent)
            {
                return true;
            }
            false
        }
        "_app" | "_document" => has_dir_component(conv_dir, "pages"),
        s if s.starts_with('+') => has_dir_component(conv_dir, "routes") || !is_root,
        _ => {
            has_dir_component(conv_dir, "app")
                || has_dir_component(conv_dir, "pages")
                || has_dir_component(conv_dir, "routes")
        }
    }
}

// ============================================================================
// Adapter D: Angular @Component({ templateUrl, styleUrls, styleUrl })
// ============================================================================

fn apply_angular_component_edges(
    root: &Path,
    config: &Config,
    graph: &mut DependencyGraph,
    resolver: &PathResolver,
    initial_nodes: &[(FileId, PathBuf, NodeKind, bool)],
    angular_assets: Option<&HashMap<PathBuf, Vec<String>>>,
) -> usize {
    if let Some(assets_map) = angular_assets {
        return apply_angular_component_edges_from_map(root, config, graph, resolver, assets_map);
    }

    let mut added = 0usize;

    for &(comp_id, ref comp_rel, node_kind, _) in initial_nodes {
        if node_kind == NodeKind::Asset {
            continue;
        }
        if !is_typescript_source_file(comp_rel) {
            continue;
        }

        let abs_comp_path = root.join(comp_rel);
        let Ok(source) = std::fs::read_to_string(&abs_comp_path) else {
            continue;
        };
        if !source.contains("@Component") {
            continue;
        }

        let urls = extract_angular_component_urls(&source, &abs_comp_path);
        for url in urls {
            let trimmed = url.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(asset_rel) =
                resolve_component_asset(root, config, resolver, comp_rel, &abs_comp_path, trimmed)
            {
                let asset_id = get_or_add_asset_node(root, graph, &asset_rel);
                added += add_edge_counted(graph, comp_id, asset_id, EdgeKind::Asset);
            }
        }
    }

    added
}

fn apply_angular_component_edges_from_map(
    root: &Path,
    config: &Config,
    graph: &mut DependencyGraph,
    resolver: &PathResolver,
    angular_assets: &HashMap<PathBuf, Vec<String>>,
) -> usize {
    if angular_assets.is_empty() {
        return 0;
    }

    let mut entries: Vec<(&PathBuf, &Vec<String>)> = angular_assets.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));

    let mut added = 0usize;
    for (comp_rel, urls) in entries {
        if urls.is_empty() {
            continue;
        }
        let norm_comp = DependencyGraph::normalize_rel_path(comp_rel);
        let Some(comp_id) = graph.get_file_id_relative(root, &norm_comp) else {
            continue;
        };
        if graph
            .get_file_node(comp_id)
            .is_none_or(|node| node.kind == NodeKind::Asset)
        {
            continue;
        }

        let abs_comp_path = root.join(&norm_comp);
        for url in urls {
            let trimmed = url.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(asset_rel) =
                resolve_component_asset(root, config, resolver, &norm_comp, &abs_comp_path, trimmed)
            {
                let asset_id = get_or_add_asset_node(root, graph, &asset_rel);
                added += add_edge_counted(graph, comp_id, asset_id, EdgeKind::Asset);
            }
        }
    }

    added
}

fn is_typescript_source_file(path: &Path) -> bool {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".d.ts") || lower.ends_with(".d.mts") || lower.ends_with(".d.cts") {
        return false;
    }
    lower.ends_with(".ts") || lower.ends_with(".mts") || lower.ends_with(".cts")
}

struct AngularComponentVisitor {
    asset_urls: Vec<String>,
}

impl<'a> Visit<'a> for AngularComponentVisitor {
    fn visit_decorator(&mut self, it: &Decorator<'a>) {
        if let Expression::CallExpression(call) = it.expression.get_inner_expression()
            && is_component_callee(&call.callee)
            && let Some(arg0) = call.arguments.first().and_then(|a| a.as_expression())
            && let Expression::ObjectExpression(obj) = arg0.get_inner_expression()
        {
            for prop_kind in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(prop) = prop_kind else {
                    continue;
                };
                let Some(key_name) = property_key_name(&prop.key) else {
                    continue;
                };
                match key_name.as_str() {
                    "templateUrl" | "styleUrl" => {
                        if let Some(val) = extract_static_string_expr(&prop.value) {
                            self.asset_urls.push(val);
                        }
                    }
                    "styleUrls" => {
                        if let Expression::ArrayExpression(arr) = prop.value.get_inner_expression()
                        {
                            for elem in &arr.elements {
                                if let Some(val) =
                                    elem.as_expression().and_then(extract_static_string_expr)
                                {
                                    self.asset_urls.push(val);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        walk::walk_decorator(self, it);
    }
}

fn is_component_callee(callee: &Expression<'_>) -> bool {
    let inner = callee.get_inner_expression();
    if let Expression::Identifier(id) = inner {
        return id.name == "Component";
    }
    if let Some(MemberExpression::StaticMemberExpression(member)) = inner.get_member_expr() {
        return member.property.name == "Component";
    }
    false
}

fn extract_angular_component_urls(source: &str, abs_path: &Path) -> Vec<String> {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(abs_path).unwrap_or_else(|_| SourceType::ts());
    let parsed = Parser::new(&allocator, source, source_type).parse();

    let mut visitor = AngularComponentVisitor {
        asset_urls: Vec::new(),
    };
    visitor.visit_program(&parsed.program);

    if visitor.asset_urls.is_empty() && parsed.fatal_error {
        let patched = format!("{source}\nclass __ScopetestPlaceholder__ {{}}");
        let patched_alloc = Allocator::default();
        let reparsed = Parser::new(&patched_alloc, &patched, source_type).parse();
        visitor.visit_program(&reparsed.program);
    }

    visitor.asset_urls
}

fn resolve_component_asset(
    root: &Path,
    config: &Config,
    resolver: &PathResolver,
    comp_rel: &Path,
    abs_comp_path: &Path,
    url: &str,
) -> Option<PathBuf> {
    let cleaned = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim()
        .replace('\\', "/");
    if cleaned.is_empty() {
        return None;
    }

    if let ResolveOutcome::Internal(resolved_rel) =
        resolver.resolve_outcome(abs_comp_path, &cleaned)
    {
        let norm = DependencyGraph::normalize_rel_path(&resolved_rel);
        if !config.should_ignore(&norm) && root.join(&norm).is_file() {
            return Some(norm);
        }
    }

    let comp_dir = comp_rel.parent().unwrap_or(Path::new(""));
    let cand = if cleaned.starts_with('/') {
        DependencyGraph::normalize_rel_path(Path::new(cleaned.trim_start_matches('/')))
    } else {
        DependencyGraph::normalize_rel_path(&comp_dir.join(&cleaned))
    };

    if cand.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }

    if !config.should_ignore(&cand) && root.join(&cand).is_file() {
        Some(cand)
    } else {
        None
    }
}

// ============================================================================
// Adapter E: Jest / Vitest config setupFiles & setupFilesAfterEnv
// ============================================================================

fn apply_test_config_edges(
    root: &Path,
    config: &Config,
    graph: &mut DependencyGraph,
    resolver: &PathResolver,
    test_configs: &[PathBuf],
) -> usize {
    if test_configs.is_empty() {
        return 0;
    }

    let mut test_nodes: Vec<(FileId, PathBuf)> = graph
        .get_test_files()
        .into_iter()
        .filter_map(|id| {
            let path = graph.get_file_path(id)?;
            Some((id, path.to_path_buf()))
        })
        .collect();
    test_nodes.sort_by(|a, b| a.1.cmp(&b.1));

    if test_nodes.is_empty() {
        return 0;
    }

    let probe_exts = collect_probe_extensions(config);
    let mut added = 0usize;

    for config_rel in test_configs {
        let abs_config_path = root.join(config_rel);
        let Ok(source) = std::fs::read_to_string(&abs_config_path) else {
            continue;
        };

        let pkg_dir = config_rel.parent().unwrap_or(Path::new(""));
        let setup_entries = extract_setup_entries(&source, &abs_config_path);

        for raw_entry in setup_entries {
            let Some(setup_id) = resolve_setup_file_id(
                root,
                config,
                graph,
                resolver,
                pkg_dir,
                &abs_config_path,
                &raw_entry,
                &probe_exts,
            ) else {
                continue;
            };

            for &(test_id, ref test_path) in &test_nodes {
                if is_in_dir(test_path, pkg_dir) {
                    added += add_edge_counted(graph, test_id, setup_id, EdgeKind::Framework);
                }
            }
        }
    }

    added
}

struct SetupFilesVisitor {
    entries: Vec<String>,
}

impl<'a> Visit<'a> for SetupFilesVisitor {
    fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
        if let Some(key_name) = property_key_name(&it.key)
            && (key_name == "setupFiles" || key_name == "setupFilesAfterEnv")
        {
            collect_setup_expr(&it.value, &mut self.entries);
        }
        walk::walk_object_property(self, it);
    }
}

fn collect_setup_expr(expr: &Expression<'_>, entries: &mut Vec<String>) {
    let inner = expr.get_inner_expression();
    if let Some(s) = extract_setup_item_string(inner) {
        entries.push(s);
        return;
    }
    if let Expression::ArrayExpression(arr) = inner {
        for elem in &arr.elements {
            if let Some(item_expr) = elem.as_expression()
                && let Some(s) = extract_setup_item_string(item_expr)
            {
                entries.push(s);
            }
        }
    }
}

fn extract_setup_item_string(expr: &Expression<'_>) -> Option<String> {
    let inner = expr.get_inner_expression();
    if let Some(s) = extract_static_string_expr(inner) {
        return Some(s);
    }
    if let Expression::CallExpression(call) = inner
        && let Some(MemberExpression::StaticMemberExpression(member)) =
            call.callee.get_inner_expression().get_member_expr()
        && let Expression::Identifier(obj) = member.object.get_inner_expression()
    {
        if obj.name == "require"
            && member.property.name == "resolve"
            && let Some(arg0) = call.arguments.first().and_then(|a| a.as_expression())
        {
            return extract_static_string_expr(arg0);
        }
        if obj.name == "path"
            && (member.property.name == "resolve" || member.property.name == "join")
            && call.arguments.len() >= 2
            && let Some(Expression::Identifier(first_id)) = call.arguments[0]
                .as_expression()
                .map(Expression::get_inner_expression)
            && first_id.name == "__dirname"
        {
            let mut parts = Vec::new();
            for arg in &call.arguments[1..] {
                let s = arg.as_expression().and_then(extract_static_string_expr)?;
                let trimmed = s.trim_start_matches(['.', '/']);
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            }
            if !parts.is_empty() {
                return Some(format!("./{}", parts.join("/")));
            }
        }
    }
    None
}

fn extract_setup_entries(source: &str, abs_path: &Path) -> Vec<String> {
    if !source.contains("setupFiles") {
        return Vec::new();
    }

    let is_json = abs_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));

    let mut entries = if is_json {
        let is_package_json = abs_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "package.json");
        extract_setup_files_from_json(source, is_package_json)
    } else {
        let allocator = Allocator::default();
        let source_type = SourceType::from_path(abs_path).unwrap_or_else(|_| SourceType::ts());
        let parsed = Parser::new(&allocator, source, source_type).parse();
        let mut visitor = SetupFilesVisitor {
            entries: Vec::new(),
        };
        visitor.visit_program(&parsed.program);
        visitor.entries
    };

    let mut seen = HashSet::new();
    entries.retain(|e| {
        let trimmed = e.trim();
        !trimmed.is_empty() && seen.insert(trimmed.to_string())
    });
    entries
}

fn extract_setup_files_from_json(source: &str, is_package_json: bool) -> Vec<String> {
    let mut entries = Vec::new();
    if is_package_json && !source.contains("\"jest\"") && !source.contains("\"vitest\"") {
        return entries;
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(source) else {
        return entries;
    };
    if is_package_json {
        if let Some(jest_cfg) = val.get("jest") {
            collect_setup_from_json(jest_cfg, &mut entries);
        }
        if let Some(vitest_cfg) = val.get("vitest") {
            collect_setup_from_json(vitest_cfg, &mut entries);
        }
    } else {
        collect_setup_from_json(&val, &mut entries);
    }
    entries
}

fn collect_setup_from_json(value: &serde_json::Value, entries: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if k == "setupFiles" || k == "setupFilesAfterEnv" {
                    match v {
                        serde_json::Value::String(s) => entries.push(s.clone()),
                        serde_json::Value::Array(arr) => {
                            for item in arr {
                                if let Some(s) = item.as_str() {
                                    entries.push(s.to_string());
                                }
                            }
                        }
                        _ => {}
                    }
                } else {
                    collect_setup_from_json(v, entries);
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_setup_from_json(item, entries);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_setup_file_id(
    root: &Path,
    config: &Config,
    graph: &mut DependencyGraph,
    resolver: &PathResolver,
    pkg_dir: &Path,
    abs_config_path: &Path,
    raw_entry: &str,
    probe_exts: &[String],
) -> Option<FileId> {
    let trimmed = raw_entry.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return None;
    }

    let (has_root_dir, normalized_spec, rel_candidate) =
        if let Some(after_root_dir) = trimmed.strip_prefix("<rootDir>") {
            let rest = after_root_dir.trim_start_matches('/');
            if rest.is_empty() {
                return None;
            }
            (true, format!("./{rest}"), Some(pkg_dir.join(rest)))
        } else if trimmed.starts_with("./") || trimmed.starts_with("../") {
            (false, trimmed.clone(), Some(pkg_dir.join(&trimmed)))
        } else {
            (false, trimmed.clone(), None)
        };

    if let ResolveOutcome::Internal(resolved_rel) =
        resolver.resolve_outcome(abs_config_path, &normalized_spec)
    {
        let norm = DependencyGraph::normalize_rel_path(&resolved_rel);
        if !config.should_ignore(&norm) {
            if let Some(id) = graph.get_file_id_relative(root, &norm) {
                return Some(id);
            }
            if root.join(&norm).is_file() {
                return Some(get_or_add_asset_node(root, graph, &norm));
            }
        }
    }

    if !has_root_dir && rel_candidate.is_none() && looks_like_rel_file_path(&trimmed) {
        let dot_rel = format!("./{}", trimmed.trim_start_matches('/'));
        if let ResolveOutcome::Internal(resolved_rel) =
            resolver.resolve_outcome(abs_config_path, &dot_rel)
        {
            let norm = DependencyGraph::normalize_rel_path(&resolved_rel);
            if !config.should_ignore(&norm) {
                if let Some(id) = graph.get_file_id_relative(root, &norm) {
                    return Some(id);
                }
                if root.join(&norm).is_file() {
                    return Some(get_or_add_asset_node(root, graph, &norm));
                }
            }
        }
    }

    let base_rel = rel_candidate.or_else(|| {
        if looks_like_rel_file_path(&trimmed) {
            Some(pkg_dir.join(trimmed.trim_start_matches('/')))
        } else {
            None
        }
    })?;

    let mut candidates = vec![base_rel.clone()];
    if base_rel.extension().is_none() {
        let base_str = base_rel.to_string_lossy();
        for ext in probe_exts {
            candidates.push(PathBuf::from(format!("{base_str}{ext}")));
            candidates.push(base_rel.join(format!("index{ext}")));
        }
    }

    for cand in candidates {
        let norm = DependencyGraph::normalize_rel_path(&cand);
        if norm.components().any(|c| matches!(c, Component::ParentDir))
            || config.should_ignore(&norm)
        {
            continue;
        }
        if let Some(id) = graph.get_file_id_relative(root, &norm) {
            return Some(id);
        }
        if root.join(&norm).is_file() {
            return Some(get_or_add_asset_node(root, graph, &norm));
        }
    }

    None
}

fn looks_like_rel_file_path(spec: &str) -> bool {
    if spec.starts_with('@') && spec.matches('/').count() <= 1 {
        return false;
    }
    spec.contains('/') || FALLBACK_EXTENSIONS.iter().any(|ext| spec.ends_with(ext))
}

// ============================================================================
// Shared AST Helpers
// ============================================================================

fn property_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.to_string()),
        PropertyKey::StaticStringLiteral(lit) | PropertyKey::StringLiteral(lit) => {
            Some(string_lit_to_string(lit))
        }
        _ => None,
    }
}

fn extract_static_string_expr(expr: &Expression<'_>) -> Option<String> {
    match expr.get_inner_expression() {
        Expression::StringLiteral(lit) => Some(string_lit_to_string(lit)),
        Expression::TemplateLiteral(tpl) => tpl.single_quasi().map(|q| {
            q.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| q.display().to_string())
        }),
        _ => None,
    }
}

fn string_lit_to_string(lit: &StringLiteral<'_>) -> String {
    lit.value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| lit.value.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    use crate::affected::AffectedTestFinder;
    use crate::builder::GraphBuilder;
    use crate::git::ChangeSet;
    use crate::parser;

    #[test]
    fn test_is_sfc_file() {
        assert!(is_sfc_file(Path::new("App.vue")));
        assert!(is_sfc_file(Path::new("src/components/Button.VUE")));
        assert!(is_sfc_file(Path::new("src/routes/+page.svelte")));
        assert!(is_sfc_file(Path::new("Widget.Svelte")));
        assert!(!is_sfc_file(Path::new("src/App.tsx")));
        assert!(!is_sfc_file(Path::new("src/App.ts")));
        assert!(!is_sfc_file(Path::new("vue")));
    }

    #[test]
    fn test_vue_sfc_dual_script_ts_extraction_and_comments() {
        let vue_source = r#"
<template>
  <!-- <script lang="ts">import { Fake } from './fake';</script> -->
  <div>{{ msg }}</div>
</template>

<script>
import { LegacyHelper } from './legacy';
export default {
  name: 'MyWidget',
};
</script>

<script setup lang="ts" generic="T extends Record<string, unknown>">
import { useState } from './state';
const props = defineProps<{ items: T[] }>();
</script>
"#;

        assert!(sfc_uses_typescript(vue_source));

        let extracted = extract_sfc_scripts(vue_source);
        assert!(extracted.contains("import { LegacyHelper } from './legacy';"));
        assert!(extracted.contains("import { useState } from './state';"));
        assert!(!extracted.contains("./fake"));

        let parsed = parser::parse_source_full(&extracted, Path::new("MyWidget.ts")).unwrap();
        let sources: Vec<&str> = parsed.imports.iter().map(|i| i.source.as_str()).collect();
        assert_eq!(sources, vec!["./legacy", "./state"]);
    }

    #[test]
    fn test_svelte_sfc_scripts_and_lang_detection() {
        let svelte_js = r#"
<!-- <script lang="ts">const ignored = true;</script> -->
<script context="module">
import { loadData } from './loader';
</script>
<script>
import Child from './Child.svelte';
export let title;
</script>
<main>{title}</main>
"#;

        assert!(!sfc_uses_typescript(svelte_js));
        let extracted = extract_sfc_scripts(svelte_js);
        assert!(extracted.contains("import { loadData } from './loader';"));
        assert!(extracted.contains("import Child from './Child.svelte';"));
        assert!(!extracted.contains("const ignored"));

        let parsed = parser::parse_source_full(&extracted, Path::new("Page.js")).unwrap();
        let sources: Vec<&str> = parsed.imports.iter().map(|i| i.source.as_str()).collect();
        assert_eq!(sources, vec!["./loader", "./Child.svelte"]);

        assert!(sfc_uses_typescript(
            r#"<script lang='tsx'>export const x = 1;</script>"#
        ));
        assert!(sfc_uses_typescript(
            r#"<SCRIPT SETUP LANG = "TS">const a = 1;</SCRIPT>"#
        ));
        assert!(!sfc_uses_typescript(
            r#"<script data-lang="ts">const a = 1;</script>"#
        ));
    }

    #[test]
    fn test_adapter_snapshots_link_to_tests() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::create_dir_all(root.join("src/__snapshots__")).unwrap();
        fs::create_dir_all(root.join("__snapshots__")).unwrap();
        fs::write(root.join("src/foo.spec.ts"), "describe('foo', () => {});").unwrap();
        fs::write(
            root.join("src/__snapshots__/foo.spec.ts.snap"),
            "exports[`foo 1`] = `\"ok\"`;",
        )
        .unwrap();
        fs::write(root.join("root.spec.ts"), "describe('root', () => {});").unwrap();
        fs::write(
            root.join("__snapshots__/root.spec.ts.snap"),
            "exports[`root 1`] = `\"ok\"`;",
        )
        .unwrap();

        let config = Config::default();
        let mut graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::with_extensions(
            root.to_path_buf(),
            config.extensions.clone(),
            config.asset_extensions.clone(),
        );

        // GraphBuilder::build() already applies framework edges; a second pass is idempotent.
        let added = apply_framework_edges(root, &config, &mut graph, &resolver);
        assert_eq!(added, 0);

        let foo_test = graph.get_file_id(Path::new("src/foo.spec.ts")).unwrap();
        let foo_snap = graph
            .get_file_id(Path::new("src/__snapshots__/foo.spec.ts.snap"))
            .unwrap();
        assert_eq!(graph.get_file_node(foo_snap).unwrap().kind, NodeKind::Asset);

        let foo_edges = graph.get_dependencies_with_edges(foo_test);
        assert!(foo_edges.iter().any(|(id, data)| {
            *id == foo_snap && data.kind == EdgeKind::Framework && data.symbols == SymbolSet::All
        }));

        let root_test = graph.get_file_id(Path::new("root.spec.ts")).unwrap();
        let root_snap = graph
            .get_file_id(Path::new("__snapshots__/root.spec.ts.snap"))
            .unwrap();
        assert!(graph.get_dependencies(root_test).contains(&root_snap));

        // Verify modifying snapshot affects foo.spec.ts
        let finder = AffectedTestFinder::new(&graph);
        let affected = finder.find_affected(&ChangeSet {
            modified: vec![PathBuf::from("src/__snapshots__/foo.spec.ts.snap")],
            ..Default::default()
        });
        assert_eq!(affected.tests, vec![PathBuf::from("src/foo.spec.ts")]);
    }

    #[test]
    fn test_adapter_manual_mocks_local_and_external() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::create_dir_all(root.join("utils/__mocks__")).unwrap();
        fs::create_dir_all(root.join("__mocks__/@scope")).unwrap();

        fs::write(
            root.join("utils/api.ts"),
            "export const fetchUser = () => 'real';",
        )
        .unwrap();
        fs::write(
            root.join("utils/__mocks__/api.ts"),
            "export const fetchUser = () => 'mocked';",
        )
        .unwrap();
        fs::write(
            root.join("service.ts"),
            "import { fetchUser } from './utils/api'; export const run = () => fetchUser();",
        )
        .unwrap();
        fs::write(
            root.join("service.spec.ts"),
            "import { run } from './service'; describe('s', () => { run(); });",
        )
        .unwrap();

        fs::write(
            root.join("__mocks__/axios.ts"),
            "import axios from 'axios'; export default axios;",
        )
        .unwrap();
        fs::write(
            root.join("__mocks__/@scope/pkg.ts"),
            "export const helper = () => 1;",
        )
        .unwrap();
        fs::write(
            root.join("http.ts"),
            "import axios from 'axios'; export const get = () => axios;",
        )
        .unwrap();
        fs::write(
            root.join("http.spec.ts"),
            "import { get } from './http'; describe('h', () => { get(); });",
        )
        .unwrap();
        fs::write(
            root.join("scoped.spec.ts"),
            "import { helper } from '@scope/pkg'; describe('sc', () => { helper(); });",
        )
        .unwrap();

        let config = Config::default();
        let mut graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::with_extensions(
            root.to_path_buf(),
            config.extensions.clone(),
            config.asset_extensions.clone(),
        );

        // GraphBuilder::build() already applies framework edges; a second pass is idempotent.
        let added = apply_framework_edges(root, &config, &mut graph, &resolver);
        assert_eq!(added, 0);

        let api_id = graph.get_file_id(Path::new("utils/api.ts")).unwrap();
        let api_mock_id = graph
            .get_file_id(Path::new("utils/__mocks__/api.ts"))
            .unwrap();
        let service_id = graph.get_file_id(Path::new("service.ts")).unwrap();
        assert!(
            graph
                .get_dependencies_with_edges(api_id)
                .iter()
                .any(|(id, data)| *id == api_mock_id && data.kind == EdgeKind::Framework)
        );
        assert!(
            graph
                .get_dependencies_with_edges(service_id)
                .iter()
                .any(|(id, data)| *id == api_mock_id && data.kind == EdgeKind::Framework)
        );

        let axios_mock_id = graph.get_file_id(Path::new("__mocks__/axios.ts")).unwrap();
        let http_id = graph.get_file_id(Path::new("http.ts")).unwrap();
        assert!(
            graph
                .get_dependencies_with_edges(http_id)
                .iter()
                .any(|(id, data)| *id == axios_mock_id && data.kind == EdgeKind::Framework)
        );
        // No self-loop on __mocks__/axios.ts even though it imports 'axios'
        assert!(
            !graph
                .get_dependencies(axios_mock_id)
                .contains(&axios_mock_id)
        );

        let scoped_mock_id = graph
            .get_file_id(Path::new("__mocks__/@scope/pkg.ts"))
            .unwrap();
        let scoped_spec_id = graph.get_file_id(Path::new("scoped.spec.ts")).unwrap();
        assert!(
            graph
                .get_dependencies_with_edges(scoped_spec_id)
                .iter()
                .any(|(id, data)| *id == scoped_mock_id && data.kind == EdgeKind::Framework)
        );

        let finder = AffectedTestFinder::new(&graph);
        let affected_local = finder.find_affected(&ChangeSet {
            modified: vec![PathBuf::from("utils/__mocks__/api.ts")],
            ..Default::default()
        });
        assert_eq!(affected_local.tests, vec![PathBuf::from("service.spec.ts")]);

        let affected_ext = finder.find_affected(&ChangeSet {
            modified: vec![PathBuf::from("__mocks__/axios.ts")],
            ..Default::default()
        });
        assert_eq!(affected_ext.tests, vec![PathBuf::from("http.spec.ts")]);
    }

    #[test]
    fn test_adapter_convention_files_nextjs_and_sveltekit() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::create_dir_all(root.join("app/dashboard")).unwrap();
        fs::create_dir_all(root.join("pages")).unwrap();
        fs::create_dir_all(root.join("src/routes/about")).unwrap();
        fs::create_dir_all(root.join("src/utils")).unwrap();

        fs::write(
            root.join("app/layout.tsx"),
            "export default function RootLayout({ children }: any) { return children; }",
        )
        .unwrap();
        fs::write(
            root.join("app/dashboard/page.tsx"),
            "export default function DashboardPage() { return null; }",
        )
        .unwrap();
        fs::write(
            root.join("app/dashboard/page.spec.tsx"),
            "describe('dashboard', () => {});",
        )
        .unwrap();

        fs::write(
            root.join("pages/_app.tsx"),
            "export default function App() { return null; }",
        )
        .unwrap();
        fs::write(
            root.join("pages/home.spec.tsx"),
            "describe('home', () => {});",
        )
        .unwrap();

        fs::write(
            root.join("src/routes/+layout.svelte"),
            "<script>export let data;</script><slot />",
        )
        .unwrap();
        fs::write(
            root.join("src/routes/about/page.spec.ts"),
            "describe('about', () => {});",
        )
        .unwrap();

        // Non-app directory file named `error.ts` should NOT attach to unrelated files
        fs::write(root.join("src/utils/error.ts"), "export class AppError {}").unwrap();
        fs::write(
            root.join("src/utils/helper.spec.ts"),
            "describe('helper', () => {});",
        )
        .unwrap();

        let config = Config::default();
        let mut graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::with_extensions(
            root.to_path_buf(),
            config.extensions.clone(),
            config.asset_extensions.clone(),
        );

        apply_framework_edges(root, &config, &mut graph, &resolver);

        let layout_id = graph.get_file_id(Path::new("app/layout.tsx")).unwrap();
        let page_id = graph
            .get_file_id(Path::new("app/dashboard/page.tsx"))
            .unwrap();
        let page_spec_id = graph
            .get_file_id(Path::new("app/dashboard/page.spec.tsx"))
            .unwrap();
        assert!(
            graph
                .get_dependencies_with_edges(page_id)
                .iter()
                .any(|(id, data)| *id == layout_id && data.kind == EdgeKind::Framework)
        );
        assert!(
            graph
                .get_dependencies_with_edges(page_spec_id)
                .iter()
                .any(|(id, data)| *id == layout_id && data.kind == EdgeKind::Framework)
        );
        assert!(!graph.get_dependencies(layout_id).contains(&layout_id));

        let pages_app_id = graph.get_file_id(Path::new("pages/_app.tsx")).unwrap();
        let home_spec_id = graph.get_file_id(Path::new("pages/home.spec.tsx")).unwrap();
        assert!(graph.get_dependencies(home_spec_id).contains(&pages_app_id));

        let svelte_layout_id = graph
            .get_file_id(Path::new("src/routes/+layout.svelte"))
            .unwrap();
        let about_spec_id = graph
            .get_file_id(Path::new("src/routes/about/page.spec.ts"))
            .unwrap();
        assert!(
            graph
                .get_dependencies(about_spec_id)
                .contains(&svelte_layout_id)
        );

        let util_error_id = graph.get_file_id(Path::new("src/utils/error.ts")).unwrap();
        let util_spec_id = graph
            .get_file_id(Path::new("src/utils/helper.spec.ts"))
            .unwrap();
        assert!(
            !graph
                .get_dependencies(util_spec_id)
                .contains(&util_error_id)
        );
    }

    #[test]
    fn test_adapter_angular_component_templates_and_styles() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::create_dir_all(root.join("src/app")).unwrap();
        fs::write(
            root.join("src/app/app.component.ts"),
            r#"
import { Component } from '@angular/core';

@Component({
  selector: 'app-root',
  // templateUrl: './commented.html',
  /* styleUrls: ['./commented.scss'] */
  templateUrl: './app.component.html',
  styleUrls: ['./app.component.scss'],
  styleUrl: `./app.extra.css`,
})
export class AppComponent {}
"#,
        )
        .unwrap();
        fs::write(root.join("src/app/app.component.html"), "<div>Hello</div>").unwrap();
        fs::write(root.join("src/app/app.component.scss"), ".root {}").unwrap();
        fs::write(root.join("src/app/app.extra.css"), ".extra {}").unwrap();
        fs::write(root.join("src/app/commented.html"), "<div>Ignored</div>").unwrap();
        fs::write(
            root.join("src/app/app.component.spec.ts"),
            "import { AppComponent } from './app.component'; describe('app', () => { void AppComponent; });",
        )
        .unwrap();

        let config = Config::default();
        let mut graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::with_extensions(
            root.to_path_buf(),
            config.extensions.clone(),
            config.asset_extensions.clone(),
        );

        // GraphBuilder::build() already applies framework edges; a second pass is idempotent.
        let added = apply_framework_edges(root, &config, &mut graph, &resolver);
        assert_eq!(added, 0);

        let comp_id = graph
            .get_file_id(Path::new("src/app/app.component.ts"))
            .unwrap();
        let html_id = graph
            .get_file_id(Path::new("src/app/app.component.html"))
            .unwrap();
        let scss_id = graph
            .get_file_id(Path::new("src/app/app.component.scss"))
            .unwrap();
        let css_id = graph
            .get_file_id(Path::new("src/app/app.extra.css"))
            .unwrap();

        assert_eq!(graph.get_file_node(html_id).unwrap().kind, NodeKind::Asset);
        let deps = graph.get_dependencies_with_edges(comp_id);
        assert!(
            deps.iter()
                .any(|(id, data)| *id == html_id && data.kind == EdgeKind::Asset)
        );
        assert!(
            deps.iter()
                .any(|(id, data)| *id == scss_id && data.kind == EdgeKind::Asset)
        );
        assert!(
            deps.iter()
                .any(|(id, data)| *id == css_id && data.kind == EdgeKind::Asset)
        );
        assert!(
            graph
                .get_file_id(Path::new("src/app/commented.html"))
                .is_none()
        );

        let finder = AffectedTestFinder::new(&graph);
        let affected = finder.find_affected(&ChangeSet {
            modified: vec![PathBuf::from("src/app/app.component.html")],
            ..Default::default()
        });
        assert_eq!(
            affected.tests,
            vec![PathBuf::from("src/app/app.component.spec.ts")]
        );
    }

    #[test]
    fn test_adapter_jest_and_vitest_setup_files() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("packages/web/src")).unwrap();

        fs::write(
            root.join("jest.config.ts"),
            r#"
import type { Config } from 'jest';
const config: Config = {
  setupFiles: ['<rootDir>/src/polyfills.ts'],
  setupFilesAfterEnv: ['<rootDir>/src/setupTests.ts', '@testing-library/jest-dom'],
};
export default config;
"#,
        )
        .unwrap();
        fs::write(root.join("src/polyfills.ts"), "export {};").unwrap();
        fs::write(root.join("src/setupTests.ts"), "export {};").unwrap();
        fs::write(root.join("src/app.spec.ts"), "describe('app', () => {});").unwrap();

        fs::write(
            root.join("packages/web/vitest.config.ts"),
            r#"
export default {
  test: {
    setupFiles: ['./src/vitest.setup.ts'],
  },
};
"#,
        )
        .unwrap();
        fs::write(root.join("packages/web/src/vitest.setup.ts"), "export {};").unwrap();
        fs::write(
            root.join("packages/web/src/web.spec.ts"),
            "describe('web', () => {});",
        )
        .unwrap();

        let config = Config::default();
        let mut graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::with_extensions(
            root.to_path_buf(),
            config.extensions.clone(),
            config.asset_extensions.clone(),
        );

        // GraphBuilder::build() already applies framework edges; a second pass is idempotent.
        let added = apply_framework_edges(root, &config, &mut graph, &resolver);
        assert_eq!(added, 0);

        let polyfills_id = graph.get_file_id(Path::new("src/polyfills.ts")).unwrap();
        let setup_id = graph.get_file_id(Path::new("src/setupTests.ts")).unwrap();
        let app_test_id = graph.get_file_id(Path::new("src/app.spec.ts")).unwrap();
        let web_setup_id = graph
            .get_file_id(Path::new("packages/web/src/vitest.setup.ts"))
            .unwrap();
        let web_test_id = graph
            .get_file_id(Path::new("packages/web/src/web.spec.ts"))
            .unwrap();

        assert!(
            graph
                .get_dependencies_with_edges(app_test_id)
                .iter()
                .any(|(id, data)| *id == setup_id && data.kind == EdgeKind::Framework)
        );
        assert!(graph.get_dependencies(app_test_id).contains(&polyfills_id));
        assert!(!graph.get_dependencies(app_test_id).contains(&web_setup_id));

        assert!(graph.get_dependencies(web_test_id).contains(&web_setup_id));
        assert!(graph.get_dependencies(web_test_id).contains(&setup_id));

        // Idempotent on second pass
        let added_again = apply_framework_edges(root, &config, &mut graph, &resolver);
        assert_eq!(added_again, 0);
    }

    #[test]
    fn test_convention_middleware_and_plus_layout_server_and_angular_bare_relative() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::create_dir_all(root.join("src/routes/blog")).unwrap();
        fs::create_dir_all(root.join("src/widget")).unwrap();
        fs::create_dir_all(root.join("node_modules/fake/__snapshots__")).unwrap();

        fs::write(
            root.join("src/middleware.ts"),
            "export function middleware() {}",
        )
        .unwrap();
        fs::write(
            root.join("src/routes/+layout.server.ts"),
            "export const load = () => ({});",
        )
        .unwrap();
        fs::write(
            root.join("src/routes/blog/post.spec.ts"),
            "describe('post', () => {});",
        )
        .unwrap();

        // Angular templateUrl without `./` prefix
        fs::write(
            root.join("src/widget/widget.component.ts"),
            r#"
import { Component } from '@angular/core';
@Component({
  selector: 'app-widget',
  templateUrl: 'widget.component.html',
})
export class WidgetComponent {}
"#,
        )
        .unwrap();
        fs::write(
            root.join("src/widget/widget.component.html"),
            "<span>Widget</span>",
        )
        .unwrap();

        // Snapshot inside node_modules must be ignored
        fs::write(root.join("node_modules/fake/post.spec.ts.snap"), "ignored").unwrap();

        let config = Config::default();
        let mut graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();
        let resolver = PathResolver::with_extensions(
            root.to_path_buf(),
            config.extensions.clone(),
            config.asset_extensions.clone(),
        );

        apply_framework_edges(root, &config, &mut graph, &resolver);

        let middleware_id = graph.get_file_id(Path::new("src/middleware.ts")).unwrap();
        let layout_server_id = graph
            .get_file_id(Path::new("src/routes/+layout.server.ts"))
            .unwrap();
        let post_spec_id = graph
            .get_file_id(Path::new("src/routes/blog/post.spec.ts"))
            .unwrap();
        assert!(
            graph
                .get_dependencies(post_spec_id)
                .contains(&middleware_id)
        );
        assert!(
            graph
                .get_dependencies(post_spec_id)
                .contains(&layout_server_id)
        );

        let widget_id = graph
            .get_file_id(Path::new("src/widget/widget.component.ts"))
            .unwrap();
        let widget_html_id = graph
            .get_file_id(Path::new("src/widget/widget.component.html"))
            .unwrap();
        assert!(
            graph
                .get_dependencies_with_edges(widget_id)
                .iter()
                .any(|(id, data)| *id == widget_html_id && data.kind == EdgeKind::Asset)
        );
        assert!(
            graph
                .get_file_id(Path::new("node_modules/fake/post.spec.ts.snap"))
                .is_none()
        );
    }

    #[test]
    fn test_adapter_vite_config_setup_files() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("packages/ui/src")).unwrap();

        fs::write(
            root.join("vite.config.ts"),
            r#"
import { defineConfig } from 'vite';
export default defineConfig({
  test: {
    setupFiles: ['./jest.setup.ts'],
  },
});
"#,
        )
        .unwrap();
        fs::write(root.join("jest.setup.ts"), "export {};").unwrap();
        fs::write(root.join("src/app.spec.ts"), "describe('app', () => {});").unwrap();

        fs::write(
            root.join("packages/ui/vite.config.mjs"),
            r#"
export default {
  test: {
    setupFiles: ['./ui.setup.ts'],
  },
};
"#,
        )
        .unwrap();
        fs::write(root.join("packages/ui/ui.setup.ts"), "export {};").unwrap();
        fs::write(
            root.join("packages/ui/src/btn.spec.ts"),
            "describe('btn', () => {});",
        )
        .unwrap();

        let config = Config::default();
        let graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();

        let root_setup_id = graph.get_file_id(Path::new("jest.setup.ts")).unwrap();
        let ui_setup_id = graph
            .get_file_id(Path::new("packages/ui/ui.setup.ts"))
            .unwrap();
        let app_test_id = graph.get_file_id(Path::new("src/app.spec.ts")).unwrap();
        let ui_test_id = graph
            .get_file_id(Path::new("packages/ui/src/btn.spec.ts"))
            .unwrap();

        assert!(
            graph
                .get_dependencies_with_edges(app_test_id)
                .iter()
                .any(|(id, data)| *id == root_setup_id && data.kind == EdgeKind::Framework)
        );
        assert!(!graph.get_dependencies(app_test_id).contains(&ui_setup_id));

        assert!(
            graph
                .get_dependencies_with_edges(ui_test_id)
                .iter()
                .any(|(id, data)| *id == ui_setup_id && data.kind == EdgeKind::Framework)
        );
        assert!(graph.get_dependencies(ui_test_id).contains(&root_setup_id));

        let finder = AffectedTestFinder::new(&graph);
        let affected = finder.find_affected(&ChangeSet {
            modified: vec![PathBuf::from("jest.setup.ts")],
            ..Default::default()
        });
        assert!(affected.tests.contains(&PathBuf::from("src/app.spec.ts")));
        assert!(
            affected
                .tests
                .contains(&PathBuf::from("packages/ui/src/btn.spec.ts"))
        );
    }

    #[test]
    fn test_adapter_package_json_jest_and_vitest_setup_files() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("packages/web/src")).unwrap();
        fs::create_dir_all(root.join("packages/plain/src")).unwrap();

        fs::write(
            root.join("package.json"),
            r#"{
                "name": "root-app",
                "jest": {
                    "setupFilesAfterEnv": ["<rootDir>/jest.setup.ts"]
                },
                "otherTool": {
                    "setupFiles": ["./ignored.setup.ts"]
                }
            }"#,
        )
        .unwrap();
        fs::write(root.join("jest.setup.ts"), "export {};").unwrap();
        fs::write(root.join("ignored.setup.ts"), "export {};").unwrap();
        fs::write(root.join("src/app.spec.ts"), "describe('app', () => {});").unwrap();

        fs::write(
            root.join("packages/web/package.json"),
            r#"{
                "name": "@acme/web",
                "vitest": {
                    "setupFiles": ["./vitest.setup.ts"]
                }
            }"#,
        )
        .unwrap();
        fs::write(root.join("packages/web/vitest.setup.ts"), "export {};").unwrap();
        fs::write(
            root.join("packages/web/src/web.spec.ts"),
            "describe('web', () => {});",
        )
        .unwrap();

        fs::write(
            root.join("packages/plain/package.json"),
            r#"{"name": "@acme/plain"}"#,
        )
        .unwrap();
        fs::write(
            root.join("packages/plain/src/plain.spec.ts"),
            "describe('plain', () => {});",
        )
        .unwrap();

        let config = Config::default();
        let graph = GraphBuilder::new(root.to_path_buf(), config.clone())
            .build()
            .unwrap();

        let jest_setup_id = graph.get_file_id(Path::new("jest.setup.ts")).unwrap();
        let ignored_setup_id = graph.get_file_id(Path::new("ignored.setup.ts")).unwrap();
        let web_setup_id = graph
            .get_file_id(Path::new("packages/web/vitest.setup.ts"))
            .unwrap();
        let app_test_id = graph.get_file_id(Path::new("src/app.spec.ts")).unwrap();
        let web_test_id = graph
            .get_file_id(Path::new("packages/web/src/web.spec.ts"))
            .unwrap();

        assert!(
            graph
                .get_dependencies_with_edges(app_test_id)
                .iter()
                .any(|(id, data)| *id == jest_setup_id && data.kind == EdgeKind::Framework)
        );
        assert!(
            !graph
                .get_dependencies(app_test_id)
                .contains(&ignored_setup_id)
        );
        assert!(!graph.get_dependencies(app_test_id).contains(&web_setup_id));

        assert!(
            graph
                .get_dependencies_with_edges(web_test_id)
                .iter()
                .any(|(id, data)| *id == web_setup_id && data.kind == EdgeKind::Framework)
        );
        assert!(graph.get_dependencies(web_test_id).contains(&jest_setup_id));
    }

    #[test]
    fn test_apply_framework_edges_for_parsed_uses_angular_assets_without_reading_other_ts_files() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::create_dir_all(root.join("src/app")).unwrap();
        // `app.component.ts` on disk intentionally lacks `@Component` to prove edges come from `angular_assets`.
        fs::write(root.join("src/app/app.component.ts"), "export class App {}").unwrap();
        fs::write(root.join("src/app/app.component.html"), "<div>App</div>").unwrap();
        fs::write(root.join("src/app/app.component.scss"), ".app {}").unwrap();

        // `other.component.ts` on disk DOES have `@Component`, proving `Some(&angular_assets)` does NOT scan disk `.ts` files.
        fs::write(
            root.join("src/app/other.component.ts"),
            r#"
import { Component } from '@angular/core';
@Component({ selector: 'app-other', templateUrl: './other.component.html' })
export class OtherComponent {}
"#,
        )
        .unwrap();
        fs::write(root.join("src/app/other.component.html"), "<p>Other</p>").unwrap();

        let config = Config::default();
        let resolver = PathResolver::with_extensions(
            root.to_path_buf(),
            config.extensions.clone(),
            config.asset_extensions.clone(),
        );

        let mut graph = DependencyGraph::new();
        let app_id = graph.add_file(PathBuf::from("src/app/app.component.ts"), false);
        let other_id = graph.add_file(PathBuf::from("src/app/other.component.ts"), false);

        let mut angular_assets = HashMap::new();
        angular_assets.insert(
            PathBuf::from("src/app/app.component.ts"),
            vec![
                "./app.component.html".to_string(),
                "./app.component.scss".to_string(),
            ],
        );

        let added = apply_framework_edges_for_parsed(
            root,
            &config,
            &mut graph,
            &resolver,
            Some(&angular_assets),
        );
        assert_eq!(added, 2);

        let html_id = graph
            .get_file_id(Path::new("src/app/app.component.html"))
            .unwrap();
        let scss_id = graph
            .get_file_id(Path::new("src/app/app.component.scss"))
            .unwrap();
        assert!(
            graph
                .get_dependencies_with_edges(app_id)
                .iter()
                .any(|(id, data)| *id == html_id && data.kind == EdgeKind::Asset)
        );
        assert!(
            graph
                .get_dependencies_with_edges(app_id)
                .iter()
                .any(|(id, data)| *id == scss_id && data.kind == EdgeKind::Asset)
        );
        assert!(
            graph
                .get_file_id(Path::new("src/app/other.component.html"))
                .is_none(),
            "Some(&angular_assets) should not scan other .ts files on disk"
        );

        // Passing None preserves the fallback disk scan for legacy callers.
        let fallback_added =
            apply_framework_edges_for_parsed(root, &config, &mut graph, &resolver, None);
        assert_eq!(fallback_added, 1);
        let other_html_id = graph
            .get_file_id(Path::new("src/app/other.component.html"))
            .unwrap();
        assert!(
            graph
                .get_dependencies_with_edges(other_id)
                .iter()
                .any(|(id, data)| *id == other_html_id && data.kind == EdgeKind::Asset)
        );
    }

    #[test]
    fn test_apply_framework_edges_incremental_fast_path_and_selective_triggers() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::create_dir_all(root.join("src/__snapshots__")).unwrap();
        fs::create_dir_all(root.join("src/widget")).unwrap();

        fs::write(root.join("src/mod_0.ts"), "export const x = 1;").unwrap();
        fs::write(root.join("src/foo.spec.ts"), "describe('foo', () => {});").unwrap();
        fs::write(
            root.join("src/__snapshots__/foo.spec.ts.snap"),
            "exports[`foo 1`] = `\"ok\"`;",
        )
        .unwrap();
        fs::write(
            root.join("vite.config.ts"),
            "export default { test: { setupFiles: ['./jest.setup.ts'] } };",
        )
        .unwrap();
        fs::write(root.join("jest.setup.ts"), "export {};").unwrap();
        fs::write(
            root.join("src/widget/widget.component.ts"),
            "export class Widget {}",
        )
        .unwrap();
        fs::write(
            root.join("src/widget/widget.component.html"),
            "<div>Widget</div>",
        )
        .unwrap();

        let config = Config::default();
        let resolver = PathResolver::with_extensions(
            root.to_path_buf(),
            config.extensions.clone(),
            config.asset_extensions.clone(),
        );

        let mut graph = DependencyGraph::new();
        graph.add_file(PathBuf::from("src/mod_0.ts"), false);
        let foo_test_id = graph.add_file(PathBuf::from("src/foo.spec.ts"), true);
        let setup_id = graph.add_file(PathBuf::from("jest.setup.ts"), false);
        let widget_id = graph.add_file(PathBuf::from("src/widget/widget.component.ts"), false);

        // 1. Normal source edit skips the WalkBuilder directory walk completely.
        let added_normal = apply_framework_edges_incremental(
            root,
            &config,
            &mut graph,
            &resolver,
            &[PathBuf::from("src/mod_0.ts")],
            &HashMap::new(),
        );
        assert_eq!(added_normal, 0);
        assert!(
            graph
                .get_file_id(Path::new("src/__snapshots__/foo.spec.ts.snap"))
                .is_none()
        );
        assert!(!graph.get_dependencies(foo_test_id).contains(&setup_id));

        // 2. Angular asset entries are still applied even when directory walk is skipped.
        let mut angular_assets = HashMap::new();
        angular_assets.insert(
            PathBuf::from("src/widget/widget.component.ts"),
            vec!["./widget.component.html".to_string()],
        );
        let added_ng = apply_framework_edges_incremental(
            root,
            &config,
            &mut graph,
            &resolver,
            &[PathBuf::from("src/mod_0.ts")],
            &angular_assets,
        );
        assert_eq!(added_ng, 1);
        let widget_html_id = graph
            .get_file_id(Path::new("src/widget/widget.component.html"))
            .unwrap();
        assert!(
            graph
                .get_dependencies_with_edges(widget_id)
                .iter()
                .any(|(id, data)| *id == widget_html_id && data.kind == EdgeKind::Asset)
        );
        assert!(
            graph
                .get_file_id(Path::new("src/__snapshots__/foo.spec.ts.snap"))
                .is_none()
        );

        // 3. Touching a `.snap` file triggers snapshot matching only (not test configs).
        let added_snap = apply_framework_edges_incremental(
            root,
            &config,
            &mut graph,
            &resolver,
            &[PathBuf::from("src/__snapshots__/foo.spec.ts.snap")],
            &HashMap::new(),
        );
        assert_eq!(added_snap, 1);
        let snap_id = graph
            .get_file_id(Path::new("src/__snapshots__/foo.spec.ts.snap"))
            .unwrap();
        assert!(
            graph
                .get_dependencies_with_edges(foo_test_id)
                .iter()
                .any(|(id, data)| *id == snap_id && data.kind == EdgeKind::Framework)
        );
        assert!(!graph.get_dependencies(foo_test_id).contains(&setup_id));

        // 4. Touching `vite.config.ts` triggers test config setupFiles matching.
        let added_vite = apply_framework_edges_incremental(
            root,
            &config,
            &mut graph,
            &resolver,
            &[PathBuf::from("vite.config.ts")],
            &HashMap::new(),
        );
        assert_eq!(added_vite, 1);
        assert!(
            graph
                .get_dependencies_with_edges(foo_test_id)
                .iter()
                .any(|(id, data)| *id == setup_id && data.kind == EdgeKind::Framework)
        );
    }
}
