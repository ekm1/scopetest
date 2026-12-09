//! Dependency graph analytics, visualization exporters, and PR impact reporting.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use petgraph::Direction;
use petgraph::visit::{EdgeRef, IntoEdgeReferences, NodeIndexable};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::affected::{AffectedResult, DependencyPath};
use crate::graph::{DependencyGraph, EdgeData, EdgeKind, FileId, FileNode, NodeKind, SymbolSet};
use crate::output::OutputFormatter;
use crate::symbol::ChangedSymbols;

const MAX_ORPHANS_DISPLAY: usize = 25;
const STRIPE_NODES: usize = 4096;
const STRIPE_WORDS: usize = STRIPE_NODES / 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlastRadiusEntry {
    pub path: PathBuf,
    pub reachable_tests: usize,
    pub reachable_files: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarrelImpactEntry {
    pub path: PathBuf,
    pub importer_count: usize,
    pub direct_dependent_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphStats {
    pub total_files: usize,
    pub total_tests: usize,
    pub total_sources: usize,
    pub total_assets: usize,
    pub total_edges: usize,
    pub top_blast_radius: Vec<BlastRadiusEntry>,
    pub top_barrels: Vec<BarrelImpactEntry>,
    pub circular_dependencies: Vec<Vec<PathBuf>>,
    pub orphan_sources: Vec<PathBuf>,
}

/// Computes structural statistics, blast radius rankings, barrel impact, strongly connected
/// dependency cycles (via Tarjan's SCC), and uncovered orphan source files.
pub fn compute_graph_stats(graph: &DependencyGraph, top_n: usize) -> GraphStats {
    let total_files = graph.file_count();
    let total_edges = graph.edge_count();
    let inner = graph.inner_graph();

    // Compute Tarjan SCCs once and reuse for both circular_dependencies and SCC-DAG bitset DP.
    let sccs = petgraph::algo::tarjan_scc(inner);

    let mut id_to_compact: Vec<u32> = vec![u32::MAX; inner.node_bound()];
    let mut compact_nodes: Vec<&FileNode> = Vec::with_capacity(total_files);
    for id in inner.node_indices() {
        if let Some(node) = inner.node_weight(id) {
            id_to_compact[id.index()] = compact_nodes.len() as u32;
            compact_nodes.push(node);
        }
    }

    let num_nodes = compact_nodes.len();
    let num_sccs = sccs.len();
    let mut node_to_scc: Vec<u32> = vec![0u32; num_nodes];
    let mut circular_dependencies: Vec<Vec<PathBuf>> = Vec::new();

    for (scc_idx, scc) in sccs.iter().enumerate() {
        for &id in scc {
            let compact_idx = id_to_compact[id.index()];
            if compact_idx != u32::MAX {
                node_to_scc[compact_idx as usize] = scc_idx as u32;
            }
        }

        if scc.len() > 1 {
            let mut paths: Vec<PathBuf> = scc
                .iter()
                .filter_map(|&id| graph.get_file_path(id).map(Path::to_path_buf))
                .collect();
            paths.sort();
            paths.dedup();
            if paths.len() > 1 {
                circular_dependencies.push(paths);
            }
        }
    }
    circular_dependencies.sort();

    // Build deduplicated SCC condensation DAG in the original edge direction `scc(A) -> scc(B)`
    // where A depends on B (so A is a dependent of B).
    // Kahn's topological sort yields SCCs with no incoming dependents first, so pushing
    // `bits[scc(A)]` forward into `bits[scc(B)]` accumulates exact transitive dependents.
    let mut orig_adj: Vec<Vec<u32>> = vec![Vec::new(); num_sccs];
    for edge in inner.edge_references() {
        let from_compact = id_to_compact[edge.source().index()];
        let to_compact = id_to_compact[edge.target().index()];
        if from_compact == u32::MAX || to_compact == u32::MAX {
            continue;
        }
        let scc_from = node_to_scc[from_compact as usize];
        let scc_to = node_to_scc[to_compact as usize];
        if scc_from != scc_to {
            orig_adj[scc_from as usize].push(scc_to);
        }
    }

    let mut in_deg: Vec<u32> = vec![0u32; num_sccs];
    for neighbors in &mut orig_adj {
        neighbors.sort_unstable();
        neighbors.dedup();
        for &to in neighbors.iter() {
            in_deg[to as usize] += 1;
        }
    }

    let mut queue: VecDeque<u32> = VecDeque::new();
    for (scc_idx, &deg) in in_deg.iter().enumerate() {
        if deg == 0 {
            queue.push_back(scc_idx as u32);
        }
    }
    let mut dp_order: Vec<u32> = Vec::with_capacity(num_sccs);
    while let Some(u) = queue.pop_front() {
        dp_order.push(u);
        for &v in &orig_adj[u as usize] {
            in_deg[v as usize] -= 1;
            if in_deg[v as usize] == 0 {
                queue.push_back(v);
            }
        }
    }
    debug_assert_eq!(dp_order.len(), num_sccs);

    let mut scc_reachable_files: Vec<usize> = vec![0usize; num_sccs];
    let mut scc_reachable_tests: Vec<usize> = vec![0usize; num_sccs];

    if num_nodes > 0 && num_sccs > 0 {
        let max_words = num_nodes.min(STRIPE_NODES).div_ceil(64);
        let mut bits: Vec<u64> = vec![0u64; num_sccs * max_words];

        let mut s_start = 0usize;
        while s_start < num_nodes {
            let s_end = (s_start + STRIPE_NODES).min(num_nodes);
            let words = (s_end - s_start).div_ceil(64);
            bits[..num_sccs * words].fill(0);

            let mut test_mask = [0u64; STRIPE_WORDS];
            for (local_idx, &node) in compact_nodes[s_start..s_end].iter().enumerate() {
                let scc = node_to_scc[s_start + local_idx] as usize;
                let word = local_idx >> 6;
                let bit = 1u64 << (local_idx & 63);
                bits[scc * words + word] |= bit;
                if is_test_node(node) {
                    test_mask[word] |= bit;
                }
            }

            for &u_u32 in &dp_order {
                let u = u_u32 as usize;
                let u_base = u * words;

                let mut files_in_stripe = 0usize;
                let mut tests_in_stripe = 0usize;
                for (w, &t_mask) in test_mask.iter().enumerate().take(words) {
                    let word = bits[u_base + w];
                    if word != 0 {
                        files_in_stripe += word.count_ones() as usize;
                        tests_in_stripe += (word & t_mask).count_ones() as usize;
                    }
                }
                scc_reachable_files[u] += files_in_stripe;
                scc_reachable_tests[u] += tests_in_stripe;

                for &v_u32 in &orig_adj[u] {
                    let v = v_u32 as usize;
                    let v_base = v * words;
                    for w in 0..words {
                        bits[v_base + w] |= bits[u_base + w];
                    }
                }
            }

            s_start = s_end;
        }
    }

    let mut total_tests = 0usize;
    let mut total_sources = 0usize;
    let mut total_assets = 0usize;
    let mut top_blast_radius = Vec::new();
    let mut orphan_sources = Vec::new();

    for (compact_idx, &node) in compact_nodes.iter().enumerate() {
        if is_test_node(node) {
            total_tests += 1;
            continue;
        }

        if node.kind == NodeKind::Asset {
            total_assets += 1;
            continue;
        }

        total_sources += 1;

        if node.kind != NodeKind::Source || is_in_node_modules(&node.path) {
            continue;
        }

        let scc = node_to_scc[compact_idx] as usize;
        let reachable_files = scc_reachable_files[scc].saturating_sub(1);
        let reachable_tests = scc_reachable_tests[scc];

        if reachable_tests == 0 {
            orphan_sources.push(node.path.clone());
        }

        top_blast_radius.push(BlastRadiusEntry {
            path: node.path.clone(),
            reachable_tests,
            reachable_files,
        });
    }

    top_blast_radius.sort_by(|a, b| {
        b.reachable_tests
            .cmp(&a.reachable_tests)
            .then_with(|| b.reachable_files.cmp(&a.reachable_files))
            .then_with(|| a.path.cmp(&b.path))
    });
    top_blast_radius.truncate(top_n);

    orphan_sources.sort();

    let mut top_barrels: Vec<BarrelImpactEntry> = graph
        .barrel_importers()
        .iter()
        .map(|(barrel_path, importers)| {
            let norm_path = DependencyGraph::normalize_rel_path(barrel_path);
            let direct_dependent_count = graph
                .get_file_id_exact(&norm_path)
                .or_else(|| graph.get_file_id(barrel_path))
                .map_or(0, |id| {
                    inner.neighbors_directed(id, Direction::Incoming).count()
                });
            BarrelImpactEntry {
                path: norm_path,
                importer_count: importers.len(),
                direct_dependent_count,
            }
        })
        .collect();

    top_barrels.sort_by(|a, b| {
        b.importer_count
            .cmp(&a.importer_count)
            .then_with(|| b.direct_dependent_count.cmp(&a.direct_dependent_count))
            .then_with(|| a.path.cmp(&b.path))
    });
    top_barrels.truncate(top_n);

    GraphStats {
        total_files,
        total_tests,
        total_sources,
        total_assets,
        total_edges,
        top_blast_radius,
        top_barrels,
        circular_dependencies,
        orphan_sources,
    }
}

/// Formats [`GraphStats`] into a human-readable CLI report.
pub fn format_stats_text(stats: &GraphStats) -> String {
    let mut out = String::new();
    out.push_str("Dependency Graph Statistics\n");
    out.push_str("===========================\n");
    let _ = writeln!(out, "Total files:           {}", stats.total_files);
    let _ = writeln!(out, "  Test files:          {}", stats.total_tests);
    let _ = writeln!(out, "  Source files:        {}", stats.total_sources);
    let _ = writeln!(out, "  Asset files:         {}", stats.total_assets);
    let _ = writeln!(out, "Total edges:           {}", stats.total_edges);
    let _ = writeln!(
        out,
        "Circular dependencies: {}",
        stats.circular_dependencies.len()
    );
    let _ = writeln!(out, "Orphan sources:        {}", stats.orphan_sources.len());

    if !stats.top_blast_radius.is_empty() {
        out.push_str("\nTop Blast Radius:\n");
        for (idx, entry) in stats.top_blast_radius.iter().enumerate() {
            let test_noun = if entry.reachable_tests == 1 {
                "test"
            } else {
                "tests"
            };
            let file_noun = if entry.reachable_files == 1 {
                "file"
            } else {
                "files"
            };
            let _ = writeln!(
                out,
                "  {}. {} ({} {}, {} {})",
                idx + 1,
                entry.path.to_string_lossy(),
                entry.reachable_tests,
                test_noun,
                entry.reachable_files,
                file_noun,
            );
        }
    }

    if !stats.top_barrels.is_empty() {
        out.push_str("\nTop Barrels:\n");
        for (idx, entry) in stats.top_barrels.iter().enumerate() {
            let imp_noun = if entry.importer_count == 1 {
                "importer"
            } else {
                "importers"
            };
            let dep_noun = if entry.direct_dependent_count == 1 {
                "direct dependent"
            } else {
                "direct dependents"
            };
            let _ = writeln!(
                out,
                "  {}. {} ({} {}, {} {})",
                idx + 1,
                entry.path.to_string_lossy(),
                entry.importer_count,
                imp_noun,
                entry.direct_dependent_count,
                dep_noun,
            );
        }
    }

    if !stats.circular_dependencies.is_empty() {
        out.push_str("\nCircular Dependencies:\n");
        for (idx, cycle) in stats.circular_dependencies.iter().enumerate() {
            let joined = cycle
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" <-> ");
            let _ = writeln!(out, "  {}. {}", idx + 1, joined);
        }
    }

    if !stats.orphan_sources.is_empty() {
        let _ = writeln!(out, "\nOrphan Sources ({}):", stats.orphan_sources.len());
        for path in stats.orphan_sources.iter().take(MAX_ORPHANS_DISPLAY) {
            let _ = writeln!(out, "  - {}", path.to_string_lossy());
        }
        if stats.orphan_sources.len() > MAX_ORPHANS_DISPLAY {
            let remaining = stats.orphan_sources.len() - MAX_ORPHANS_DISPLAY;
            let _ = writeln!(out, "  ... and {remaining} more");
        }
    }

    out
}

/// Exports the dependency graph (or a filtered/bounded subset) in Graphviz DOT format.
pub fn export_dot(
    graph: &DependencyGraph,
    filter_paths: Option<&HashSet<PathBuf>>,
    max_nodes: Option<usize>,
) -> String {
    let selected = select_subgraph(graph, filter_paths, max_nodes);

    let mut out = String::new();
    out.push_str("digraph scopetest {\n");
    out.push_str("  rankdir=LR;\n");
    out.push_str("  node [fontname=\"Helvetica\", fontsize=10];\n");
    out.push_str("  edge [fontname=\"Helvetica\", fontsize=9];\n");

    for (idx, (_, node)) in selected.nodes.iter().enumerate() {
        let label = escape_dot_label(&node.path.to_string_lossy());
        let attrs = if is_test_node(node) {
            "shape=ellipse, style=filled, fillcolor=\"#e6f7ea\", color=\"#2e8b57\""
        } else if node.kind == NodeKind::Asset {
            "shape=note, style=filled, fillcolor=\"#fff4e5\", color=\"#d9822b\""
        } else {
            "shape=box, style=filled, fillcolor=\"#e8f1fb\", color=\"#4a90d9\""
        };
        let _ = writeln!(out, "  n{idx} [label=\"{label}\", {attrs}];");
    }

    for (from_idx, to_idx, edge) in &selected.edges {
        let style = match &edge.kind {
            EdgeKind::Direct => None,
            EdgeKind::TypeOnly => Some("style=dashed, color=\"#7f8c8d\", label=\"type\""),
            EdgeKind::Framework => Some("style=dotted, color=\"#8e44ad\", label=\"framework\""),
            EdgeKind::RuntimeCoverage => {
                Some("style=dotted, color=\"#16a085\", label=\"coverage\"")
            }
            EdgeKind::BarrelExpanded { .. } => {
                Some("style=bold, color=\"#d35400\", label=\"barrel\"")
            }
            EdgeKind::Asset => Some("style=solid, color=\"#d9822b\", label=\"asset\""),
        };
        if let Some(attrs) = style {
            let _ = writeln!(out, "  n{from_idx} -> n{to_idx} [{attrs}];");
        } else {
            let _ = writeln!(out, "  n{from_idx} -> n{to_idx};");
        }
    }

    out.push_str("}\n");
    out
}

/// Exports the dependency graph (or a filtered/bounded subset) in Mermaid `flowchart LR` format.
pub fn export_mermaid(
    graph: &DependencyGraph,
    filter_paths: Option<&HashSet<PathBuf>>,
    max_nodes: Option<usize>,
) -> String {
    let selected = select_subgraph(graph, filter_paths, max_nodes);

    let mut out = String::from("flowchart LR\n");

    for (idx, (_, node)) in selected.nodes.iter().enumerate() {
        let label = escape_mermaid_label(&node.path.to_string_lossy());
        let _ = writeln!(out, "  n{idx}[\"{label}\"]");
    }

    for (from_idx, to_idx, edge) in &selected.edges {
        let arrow = match &edge.kind {
            EdgeKind::TypeOnly | EdgeKind::Framework | EdgeKind::RuntimeCoverage => "-.->",
            EdgeKind::Direct | EdgeKind::BarrelExpanded { .. } | EdgeKind::Asset => "-->",
        };
        let _ = writeln!(out, "  n{from_idx} {arrow} n{to_idx}");
    }

    out
}

#[derive(Debug, Serialize)]
struct ExportGraphJson {
    nodes: Vec<ExportGraphNode>,
    edges: Vec<ExportGraphEdge>,
}

#[derive(Debug, Serialize)]
struct ExportGraphNode {
    path: String,
    kind: &'static str,
    is_test: bool,
}

#[derive(Debug, Serialize)]
struct ExportGraphEdge {
    from: String,
    to: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    via: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbols: Option<Vec<String>>,
}

/// Exports the dependency graph (or a filtered/bounded subset) as JSON `{"nodes": [...], "edges": [...]}`.
pub fn export_graph_json(
    graph: &DependencyGraph,
    filter_paths: Option<&HashSet<PathBuf>>,
    max_nodes: Option<usize>,
) -> String {
    let selected = select_subgraph(graph, filter_paths, max_nodes);

    let nodes: Vec<ExportGraphNode> = selected
        .nodes
        .iter()
        .map(|(_, node)| {
            let is_test = is_test_node(node);
            let kind = if is_test {
                "test"
            } else if node.kind == NodeKind::Asset {
                "asset"
            } else {
                "source"
            };
            ExportGraphNode {
                path: node.path.to_string_lossy().into_owned(),
                kind,
                is_test,
            }
        })
        .collect();

    let edges: Vec<ExportGraphEdge> = selected
        .edges
        .iter()
        .map(|&(from_idx, to_idx, edge)| {
            let (kind, via) = match &edge.kind {
                EdgeKind::Direct => ("direct", None),
                EdgeKind::BarrelExpanded { via } => {
                    ("barrel_expanded", Some(via.to_string_lossy().into_owned()))
                }
                EdgeKind::TypeOnly => ("type_only", None),
                EdgeKind::Asset => ("asset", None),
                EdgeKind::Framework => ("framework", None),
                EdgeKind::RuntimeCoverage => ("runtime_coverage", None),
            };
            let symbols = match &edge.symbols {
                SymbolSet::All => None,
                SymbolSet::Named(names) => Some(names.clone()),
            };
            ExportGraphEdge {
                from: selected.nodes[from_idx]
                    .1
                    .path
                    .to_string_lossy()
                    .into_owned(),
                to: selected.nodes[to_idx].1.path.to_string_lossy().into_owned(),
                kind,
                via,
                symbols,
            }
        })
        .collect();

    let payload = ExportGraphJson { nodes, edges };
    serde_json::to_string_pretty(&payload)
        .unwrap_or_else(|_| "{\"nodes\":[],\"edges\":[]}".to_string())
}

/// Renders a Mermaid `flowchart LR` diagram showing all deduplicated edges along `why` dependency chains.
pub fn export_why_mermaid(paths: &[DependencyPath]) -> String {
    let mut out = String::from("flowchart LR\n");
    if paths.is_empty() {
        return out;
    }

    let mut path_to_idx: HashMap<PathBuf, usize> = HashMap::new();
    let mut ordered_nodes: Vec<PathBuf> = Vec::new();
    let mut seen_edges: HashSet<(usize, usize)> = HashSet::new();
    let mut ordered_edges: Vec<(usize, usize)> = Vec::new();

    for dep_path in paths {
        let mut chain_indices = Vec::with_capacity(dep_path.chain.len());
        for node_path in &dep_path.chain {
            let idx = if let Some(&existing) = path_to_idx.get(node_path) {
                existing
            } else {
                let next_idx = ordered_nodes.len();
                ordered_nodes.push(node_path.clone());
                path_to_idx.insert(node_path.clone(), next_idx);
                next_idx
            };
            chain_indices.push(idx);
        }

        for pair in chain_indices.windows(2) {
            let edge = (pair[0], pair[1]);
            if seen_edges.insert(edge) {
                ordered_edges.push(edge);
            }
        }
    }

    for (idx, path) in ordered_nodes.iter().enumerate() {
        let label = escape_mermaid_label(&path.to_string_lossy());
        let _ = writeln!(out, "  n{idx}[\"{label}\"]");
    }

    for (from_idx, to_idx) in ordered_edges {
        let _ = writeln!(out, "  n{from_idx} --> n{to_idx}");
    }

    out
}

/// Computes the per-file affected test blast radius for each changed path, returning
/// `(changed_file, affected_test_count)` sorted descending by count then ascending by path.
pub fn compute_change_drivers(
    graph: &DependencyGraph,
    changed_paths: &[PathBuf],
    ignore_type_only: bool,
    changed_symbols: &HashMap<PathBuf, ChangedSymbols>,
) -> Vec<(PathBuf, usize)> {
    let mut seen = HashSet::with_capacity(changed_paths.len());
    let mut resolved: Vec<(PathBuf, FileId)> = Vec::new();

    for raw_path in changed_paths {
        let norm_path = DependencyGraph::normalize_rel_path(raw_path);
        if !seen.insert(norm_path.clone()) {
            continue;
        }
        if let Some(id) = resolve_driver_file_id(graph, raw_path, &norm_path) {
            resolved.push((norm_path, id));
        }
    }

    if resolved.is_empty() {
        return Vec::new();
    }

    let mut drivers: Vec<(PathBuf, usize)> = if changed_symbols.is_empty() {
        let inner = graph.inner_graph();
        let mut masks: Vec<u64> = vec![0u64; inner.node_bound()];
        let mut visited: Vec<FileId> = Vec::new();
        let mut queue: VecDeque<FileId> = VecDeque::new();
        let mut driver_counts: Vec<usize> = vec![0usize; resolved.len()];

        for (chunk_idx, chunk) in resolved.chunks(64).enumerate() {
            let chunk_start = chunk_idx * 64;
            for (bit_idx, &(_, seed_id)) in chunk.iter().enumerate() {
                if !inner.contains_node(seed_id) {
                    continue;
                }
                let idx = seed_id.index();
                if masks[idx] == 0 {
                    visited.push(seed_id);
                    queue.push_back(seed_id);
                }
                masks[idx] |= 1u64 << bit_idx;
            }

            while let Some(curr) = queue.pop_front() {
                let curr_mask = masks[curr.index()];
                for edge in inner.edges_directed(curr, Direction::Incoming) {
                    if ignore_type_only && matches!(edge.weight().kind, EdgeKind::TypeOnly) {
                        continue;
                    }
                    let dep = edge.source();
                    let dep_idx = dep.index();
                    let old_mask = masks[dep_idx];
                    let new_mask = old_mask | curr_mask;
                    if new_mask != old_mask {
                        if old_mask == 0 {
                            visited.push(dep);
                        }
                        masks[dep_idx] = new_mask;
                        queue.push_back(dep);
                    }
                }
            }

            for &id in &visited {
                let mask = masks[id.index()];
                masks[id.index()] = 0;
                if let Some(node) = inner.node_weight(id)
                    && is_test_node(node)
                {
                    let mut remaining = mask;
                    while remaining != 0 {
                        let bit_idx = remaining.trailing_zeros() as usize;
                        driver_counts[chunk_start + bit_idx] += 1;
                        remaining &= remaining - 1;
                    }
                }
            }
            visited.clear();
        }

        resolved
            .into_iter()
            .zip(driver_counts)
            .filter_map(|((path, _), count)| (count > 0).then_some((path, count)))
            .collect()
    } else {
        let mut normalized_symbols: HashMap<PathBuf, ChangedSymbols> =
            HashMap::with_capacity(changed_symbols.len());
        for (path, syms) in changed_symbols {
            let norm = DependencyGraph::normalize_rel_path(path);
            normalized_symbols
                .entry(norm)
                .and_modify(|existing| merge_changed_symbols(existing, syms))
                .or_insert_with(|| syms.clone());
        }

        resolved
            .into_par_iter()
            .filter_map(|(norm_path, seed_id)| {
                let syms = normalized_symbols.get(&norm_path);
                let count =
                    count_affected_tests_for_single_seed(graph, seed_id, ignore_type_only, syms);
                (count > 0).then_some((norm_path, count))
            })
            .collect()
    };

    drivers.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drivers
}

fn resolve_driver_file_id(
    graph: &DependencyGraph,
    raw_path: &Path,
    norm_path: &Path,
) -> Option<FileId> {
    graph.get_file_id_exact(norm_path).or_else(|| {
        if norm_path.is_absolute() || raw_path.is_absolute() {
            graph
                .get_file_id(norm_path)
                .or_else(|| graph.get_file_id(raw_path))
        } else {
            None
        }
    })
}

fn count_affected_tests_for_single_seed(
    graph: &DependencyGraph,
    seed_id: FileId,
    ignore_type_only: bool,
    changed_symbols: Option<&ChangedSymbols>,
) -> usize {
    let inner = graph.inner_graph();
    let Some(seed_node) = inner.node_weight(seed_id) else {
        return 0;
    };

    let mut visited: HashSet<FileId> = HashSet::new();
    let mut queue: VecDeque<FileId> = VecDeque::new();

    if is_test_node(seed_node) {
        visited.insert(seed_id);
        queue.push_back(seed_id);
    } else {
        match changed_symbols {
            Some(ChangedSymbols::None) => return 0,
            Some(ChangedSymbols::Named(changed_set)) => {
                for edge in inner.edges_directed(seed_id, Direction::Incoming) {
                    let dep_id = edge.source();
                    if dep_id == seed_id {
                        continue;
                    }
                    if ignore_type_only && matches!(edge.weight().kind, EdgeKind::TypeOnly) {
                        continue;
                    }
                    let symbol_matches = match &edge.weight().symbols {
                        SymbolSet::All => true,
                        SymbolSet::Named(names) => {
                            names.iter().any(|name| changed_set.contains(name))
                        }
                    };
                    if symbol_matches && visited.insert(dep_id) {
                        queue.push_back(dep_id);
                    }
                }
            }
            Some(ChangedSymbols::All) | None => {
                visited.insert(seed_id);
                queue.push_back(seed_id);
            }
        }
    }

    let mut test_count = 0usize;
    while let Some(curr) = queue.pop_front() {
        if inner.node_weight(curr).is_some_and(is_test_node) {
            test_count += 1;
        }
        for edge in inner.edges_directed(curr, Direction::Incoming) {
            if ignore_type_only && matches!(edge.weight().kind, EdgeKind::TypeOnly) {
                continue;
            }
            let dep_id = edge.source();
            if visited.insert(dep_id) {
                queue.push_back(dep_id);
            }
        }
    }

    test_count
}

/// Formats a PR-ready Markdown impact report enriching [`OutputFormatter::format_markdown`]
/// with skipped-test savings and a distance-based impact breakdown.
pub fn format_impact_markdown(
    result: &AffectedResult,
    total_tests: usize,
    total_sources: usize,
    top_drivers: &[(PathBuf, usize)],
) -> String {
    let base = OutputFormatter::format_markdown(
        &result.tests,
        &result.sources,
        total_tests,
        total_sources,
        result.trigger_reason.as_deref(),
        top_drivers,
    );

    let skipped_tests = total_tests.saturating_sub(result.tests.len());
    let skipped_pct = percentage(skipped_tests, total_tests);

    let mut direct_modified_tests = 0usize;
    let mut direct_dependent_tests = 0usize;
    let mut transitive_tests = 0usize;

    for test_path in &result.tests {
        match result.distances.get(test_path).copied() {
            Some(0) => direct_modified_tests += 1,
            Some(1) | None => direct_dependent_tests += 1,
            Some(_) => transitive_tests += 1,
        }
    }

    let mut breakdown = String::new();
    breakdown.push_str("\n### Impact Breakdown\n\n");
    let _ = writeln!(
        breakdown,
        "- **Skipped tests:** {} / {} ({:.1}% skipped)",
        skipped_tests, total_tests, skipped_pct
    );
    let _ = writeln!(
        breakdown,
        "- **Directly modified tests:** {direct_modified_tests}"
    );
    let _ = writeln!(
        breakdown,
        "- **Direct dependent tests (hop 1):** {direct_dependent_tests}"
    );
    let _ = writeln!(
        breakdown,
        "- **Transitive dependent tests (hop 2+):** {transitive_tests}"
    );

    if let Some(sources_row_pos) = base.find("| Sources |")
        && let Some(line_end_offset) = base[sources_row_pos..].find('\n')
    {
        let insert_at = sources_row_pos + line_end_offset + 1;
        let mut out = String::with_capacity(base.len() + breakdown.len());
        out.push_str(&base[..insert_at]);
        out.push_str(&breakdown);
        out.push_str(&base[insert_at..]);
        return out;
    }

    let mut out = base;
    out.push_str(&breakdown);
    out
}

struct SelectedSubgraph<'a> {
    nodes: Vec<(FileId, &'a FileNode)>,
    edges: Vec<(usize, usize, &'a EdgeData)>,
}

fn select_subgraph<'a>(
    graph: &'a DependencyGraph,
    filter_paths: Option<&HashSet<PathBuf>>,
    max_nodes: Option<usize>,
) -> SelectedSubgraph<'a> {
    let allowed_ids: Option<HashSet<FileId>> = filter_paths.map(|paths| {
        let mut ids = HashSet::new();
        for p in paths {
            let norm = DependencyGraph::normalize_rel_path(p);
            if let Some(id) = graph.get_file_id(&norm).or_else(|| graph.get_file_id(p)) {
                ids.insert(id);
            }
        }
        ids
    });

    let mut nodes: Vec<(FileId, &'a FileNode)> = graph
        .get_all_files()
        .into_iter()
        .filter(|id| allowed_ids.as_ref().is_none_or(|set| set.contains(id)))
        .filter_map(|id| graph.get_file_node(id).map(|node| (id, node)))
        .collect();

    nodes.sort_by(|a, b| a.1.path.cmp(&b.1.path));

    if let Some(limit) = max_nodes {
        nodes.truncate(limit);
    }

    let id_to_idx: HashMap<FileId, usize> = nodes
        .iter()
        .enumerate()
        .map(|(idx, (id, _))| (*id, idx))
        .collect();

    let mut edges: Vec<(usize, usize, &'a EdgeData)> = Vec::new();
    for (from_idx, (from_id, _)) in nodes.iter().enumerate() {
        for (to_id, edge_data) in graph.get_dependencies_with_edges(*from_id) {
            if let Some(&to_idx) = id_to_idx.get(&to_id) {
                edges.push((from_idx, to_idx, edge_data));
            }
        }
    }

    edges.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    SelectedSubgraph { nodes, edges }
}

fn is_test_node(node: &FileNode) -> bool {
    node.is_test || node.kind == NodeKind::Test
}

fn is_in_node_modules(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(part) if part == "node_modules"))
}

fn escape_dot_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

fn escape_mermaid_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("&quot;"),
            '\n' | '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn percentage(part: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        (part as f64 / total as f64) * 100.0
    }
}

fn merge_changed_symbols(existing: &mut ChangedSymbols, incoming: &ChangedSymbols) {
    match (existing, incoming) {
        (ChangedSymbols::All, _) | (_, ChangedSymbols::None) => {}
        (slot, ChangedSymbols::All) => *slot = ChangedSymbols::All,
        (slot @ ChangedSymbols::None, ChangedSymbols::Named(names)) => {
            *slot = ChangedSymbols::Named(names.clone());
        }
        (ChangedSymbols::Named(existing_names), ChangedSymbols::Named(incoming_names)) => {
            existing_names.extend(incoming_names.iter().cloned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_sample_analytics_graph() -> DependencyGraph {
        let mut graph = DependencyGraph::new();

        // Core utility with largest blast radius
        let core = graph.add_file(PathBuf::from("src/core.ts"), false);
        let svc_a = graph.add_file(PathBuf::from("src/svc_a.ts"), false);
        let svc_b = graph.add_file(PathBuf::from("src/svc_b.ts"), false);
        let barrel = graph.add_file(PathBuf::from("src/index.ts"), false);
        let orphan_a = graph.add_file(PathBuf::from("src/orphan_a.ts"), false);
        let orphan_b = graph.add_file(PathBuf::from("src/orphan_b.ts"), false);

        // Node inside node_modules (excluded from blast radius & orphans)
        graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("node_modules/pkg/index.ts"),
            false,
            NodeKind::Source,
            1,
            0,
            10,
            [0; 32],
        ));

        // Asset node
        let logo = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("src/logo.svg"),
            false,
            NodeKind::Asset,
            1,
            0,
            42,
            [0; 32],
        ));

        // Test nodes
        let t1 = graph.add_file(PathBuf::from("src/svc_a.spec.ts"), true);
        let t2 = graph.add_file(PathBuf::from("src/svc_b.spec.ts"), true);
        let t3 = graph.add_file(PathBuf::from("src/core.spec.ts"), true);

        // Cycle nodes: cyc_a -> cyc_b -> cyc_c -> cyc_a (no tests reach them -> also orphans)
        let cyc_a = graph.add_file(PathBuf::from("src/cyc_a.ts"), false);
        let cyc_b = graph.add_file(PathBuf::from("src/cyc_b.ts"), false);
        let cyc_c = graph.add_file(PathBuf::from("src/cyc_c.ts"), false);

        // Dependencies (from imports to)
        graph.add_dependency(svc_a, core);
        graph.add_dependency(svc_b, core);
        graph.add_dependency(svc_b, logo);
        graph.add_dependency(t1, svc_a);
        graph.add_dependency(t2, svc_b);
        graph.add_dependency(t3, core);

        // Barrel importers
        graph.add_dependency(t1, barrel);
        graph.add_barrel_importer(
            PathBuf::from("src/index.ts"),
            PathBuf::from("src/svc_a.spec.ts"),
        );
        graph.add_barrel_importer(
            PathBuf::from("src/index.ts"),
            PathBuf::from("src/svc_b.spec.ts"),
        );
        graph.add_barrel_importer(PathBuf::from("src/index.ts"), PathBuf::from("src/app.ts"));

        // Second smaller barrel
        let small_barrel = graph.add_file(PathBuf::from("src/utils/index.ts"), false);
        graph.add_dependency(svc_a, small_barrel);
        graph.add_dependency(svc_b, small_barrel);
        graph.add_barrel_importer(
            PathBuf::from("src/utils/index.ts"),
            PathBuf::from("src/svc_a.ts"),
        );

        // Orphan chain: orphan_b -> orphan_a (still 0 reachable tests)
        graph.add_dependency(orphan_b, orphan_a);

        // Cycle edges
        graph.add_dependency(cyc_a, cyc_b);
        graph.add_dependency(cyc_b, cyc_c);
        graph.add_dependency(cyc_c, cyc_a);

        graph
    }

    #[test]
    fn test_compute_graph_stats_blast_radius_barrels_cycles_and_orphans() {
        let graph = build_sample_analytics_graph();
        let stats = compute_graph_stats(&graph, 3);

        assert_eq!(stats.total_files, graph.file_count());
        assert_eq!(stats.total_tests, 3);
        assert_eq!(stats.total_assets, 1);
        assert_eq!(
            stats.total_tests + stats.total_sources + stats.total_assets,
            stats.total_files
        );
        assert_eq!(stats.total_edges, graph.edge_count());

        // Top blast radius: src/core.ts reaches 3 tests (t1, t2, t3) and 5 files (svc_a, svc_b, t1, t2, t3)
        assert_eq!(stats.top_blast_radius.len(), 3);
        assert_eq!(
            stats.top_blast_radius[0],
            BlastRadiusEntry {
                path: PathBuf::from("src/core.ts"),
                reachable_tests: 3,
                reachable_files: 5,
            }
        );
        // src/utils/index.ts reaches 2 tests (t1, t2) and 4 files (svc_a, svc_b, t1, t2)
        assert_eq!(
            stats.top_blast_radius[1],
            BlastRadiusEntry {
                path: PathBuf::from("src/utils/index.ts"),
                reachable_tests: 2,
                reachable_files: 4,
            }
        );
        // Ensure node_modules is never included in blast radius or orphans
        assert!(
            !stats
                .orphan_sources
                .contains(&PathBuf::from("node_modules/pkg/index.ts"))
        );

        // Top barrels ranked by (importer_count, direct_dependent_count) desc
        assert_eq!(
            stats.top_barrels,
            vec![
                BarrelImpactEntry {
                    path: PathBuf::from("src/index.ts"),
                    importer_count: 3,
                    direct_dependent_count: 1,
                },
                BarrelImpactEntry {
                    path: PathBuf::from("src/utils/index.ts"),
                    importer_count: 1,
                    direct_dependent_count: 2,
                },
            ]
        );

        // Circular dependencies (Tarjan SCC with len > 1), sorted deterministically
        assert_eq!(
            stats.circular_dependencies,
            vec![vec![
                PathBuf::from("src/cyc_a.ts"),
                PathBuf::from("src/cyc_b.ts"),
                PathBuf::from("src/cyc_c.ts"),
            ]]
        );

        // Orphan sources sorted and excluding tests, assets, and node_modules
        assert_eq!(
            stats.orphan_sources,
            vec![
                PathBuf::from("src/cyc_a.ts"),
                PathBuf::from("src/cyc_b.ts"),
                PathBuf::from("src/cyc_c.ts"),
                PathBuf::from("src/orphan_a.ts"),
                PathBuf::from("src/orphan_b.ts"),
            ]
        );

        // Text formatter includes key sections and values
        let text = format_stats_text(&stats);
        assert!(text.contains("Dependency Graph Statistics"));
        assert!(text.contains("Top Blast Radius:"));
        assert!(text.contains("src/core.ts (3 tests, 5 files)"));
        assert!(text.contains("Top Barrels:"));
        assert!(text.contains("src/index.ts (3 importers, 1 direct dependent)"));
        assert!(text.contains("Circular Dependencies:"));
        assert!(text.contains("src/cyc_a.ts <-> src/cyc_b.ts <-> src/cyc_c.ts"));
        assert!(text.contains("Orphan Sources (5):"));
    }

    #[test]
    fn test_compute_graph_stats_multiple_cycles_sorted_deterministically() {
        let mut graph = DependencyGraph::new();
        let x = graph.add_file(PathBuf::from("src/z_cycle_1.ts"), false);
        let y = graph.add_file(PathBuf::from("src/z_cycle_2.ts"), false);
        let a = graph.add_file(PathBuf::from("src/a_cycle_1.ts"), false);
        let b = graph.add_file(PathBuf::from("src/a_cycle_2.ts"), false);

        graph.add_dependency(x, y);
        graph.add_dependency(y, x);
        graph.add_dependency(a, b);
        graph.add_dependency(b, a);

        let stats = compute_graph_stats(&graph, 5);
        assert_eq!(
            stats.circular_dependencies,
            vec![
                vec![
                    PathBuf::from("src/a_cycle_1.ts"),
                    PathBuf::from("src/a_cycle_2.ts"),
                ],
                vec![
                    PathBuf::from("src/z_cycle_1.ts"),
                    PathBuf::from("src/z_cycle_2.ts"),
                ],
            ]
        );
    }

    #[test]
    fn test_export_dot_shapes_edge_styles_escaping_and_filtering() {
        let mut graph = DependencyGraph::new();
        let src = graph.add_file(PathBuf::from("src/core.ts"), false);
        let types = graph.add_file(PathBuf::from("src/types.ts"), false);
        let barrel_target = graph.add_file(PathBuf::from("src/feature.ts"), false);
        let asset = graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("src/hero\"img.png"),
            false,
            NodeKind::Asset,
            0,
            0,
            0,
            [0; 32],
        ));
        let test = graph.add_file(PathBuf::from("src/core.spec.ts"), true);

        graph.add_dependency(test, src);
        graph.add_dependency_with_data(
            src,
            types,
            EdgeData {
                kind: EdgeKind::TypeOnly,
                symbols: SymbolSet::Named(vec!["Props".into()]),
            },
        );
        graph.add_dependency_with_data(
            test,
            barrel_target,
            EdgeData {
                kind: EdgeKind::BarrelExpanded {
                    via: PathBuf::from("src/index.ts"),
                },
                symbols: SymbolSet::All,
            },
        );
        graph.add_dependency_with_data(
            src,
            asset,
            EdgeData {
                kind: EdgeKind::Framework,
                symbols: SymbolSet::All,
            },
        );

        let dot = export_dot(&graph, None, None);
        assert!(dot.starts_with("digraph scopetest {\n"));
        assert!(dot.ends_with("}\n"));
        assert!(dot.contains("shape=ellipse"));
        assert!(dot.contains("shape=box"));
        assert!(dot.contains("shape=note"));
        assert!(dot.contains("src/hero\\\"img.png"));
        assert!(dot.contains("style=dashed"));
        assert!(dot.contains("style=dotted"));
        assert!(dot.contains("style=bold"));

        // Filtered subgraph
        let filter: HashSet<PathBuf> = [
            PathBuf::from("src/core.ts"),
            PathBuf::from("src/core.spec.ts"),
        ]
        .into_iter()
        .collect();
        let filtered_dot = export_dot(&graph, Some(&filter), None);
        assert!(filtered_dot.contains("src/core.ts"));
        assert!(filtered_dot.contains("src/core.spec.ts"));
        assert!(!filtered_dot.contains("src/types.ts"));
        assert!(!filtered_dot.contains("src/feature.ts"));

        // Bounded max_nodes
        let bounded_dot = export_dot(&graph, None, Some(2));
        let node_lines = bounded_dot
            .lines()
            .filter(|line| line.trim_start().starts_with('n') && line.contains("[label="))
            .count();
        assert_eq!(node_lines, 2);
    }

    #[test]
    fn test_export_mermaid_and_filtering() {
        let mut graph = DependencyGraph::new();
        let a = graph.add_file(PathBuf::from("src/a.ts"), false);
        let b = graph.add_file(PathBuf::from("src/b.ts"), false);
        let t = graph.add_file(PathBuf::from("src/a.spec.ts"), true);

        graph.add_dependency(t, a);
        graph.add_dependency_with_data(
            a,
            b,
            EdgeData {
                kind: EdgeKind::TypeOnly,
                symbols: SymbolSet::All,
            },
        );

        let mermaid = export_mermaid(&graph, None, None);
        assert!(mermaid.starts_with("flowchart LR\n"));
        // Sorted paths: n0=src/a.spec.ts, n1=src/a.ts, n2=src/b.ts
        assert!(mermaid.contains("  n0[\"src/a.spec.ts\"]\n"));
        assert!(mermaid.contains("  n1[\"src/a.ts\"]\n"));
        assert!(mermaid.contains("  n2[\"src/b.ts\"]\n"));
        assert!(mermaid.contains("  n0 --> n1\n"));
        assert!(mermaid.contains("  n1 -.-> n2\n"));

        let limited = export_mermaid(&graph, None, Some(2));
        assert!(limited.contains("n0[\"src/a.spec.ts\"]"));
        assert!(limited.contains("n1[\"src/a.ts\"]"));
        assert!(!limited.contains("src/b.ts"));
        assert!(limited.contains("n0 --> n1"));
        assert!(!limited.contains("-.->"));
    }

    #[test]
    fn test_export_graph_json_structure_and_filtering() {
        let mut graph = DependencyGraph::new();
        let a = graph.add_file(PathBuf::from("src/a.ts"), false);
        let b = graph.add_file(PathBuf::from("src/b.ts"), false);
        let t = graph.add_file(PathBuf::from("src/a.spec.ts"), true);

        graph.add_dependency_with_data(
            t,
            a,
            EdgeData {
                kind: EdgeKind::BarrelExpanded {
                    via: PathBuf::from("src/index.ts"),
                },
                symbols: SymbolSet::Named(vec!["alpha".into()]),
            },
        );
        graph.add_dependency(a, b);

        let json_str = export_graph_json(&graph, None, None);
        let val: serde_json::Value = serde_json::from_str(&json_str).unwrap();

        let nodes = val["nodes"].as_array().unwrap();
        let edges = val["edges"].as_array().unwrap();
        assert_eq!(nodes.len(), 3);
        assert_eq!(edges.len(), 2);

        assert_eq!(nodes[0]["path"], "src/a.spec.ts");
        assert_eq!(nodes[0]["kind"], "test");
        assert_eq!(nodes[0]["is_test"], true);

        assert_eq!(edges[0]["from"], "src/a.spec.ts");
        assert_eq!(edges[0]["to"], "src/a.ts");
        assert_eq!(edges[0]["kind"], "barrel_expanded");
        assert_eq!(edges[0]["via"], "src/index.ts");
        assert_eq!(edges[0]["symbols"], serde_json::json!(["alpha"]));

        let filter: HashSet<PathBuf> = [PathBuf::from("./src/a.ts"), PathBuf::from("src/b.ts")]
            .into_iter()
            .collect();
        let filtered_json = export_graph_json(&graph, Some(&filter), None);
        let filtered_val: serde_json::Value = serde_json::from_str(&filtered_json).unwrap();
        assert_eq!(filtered_val["nodes"].as_array().unwrap().len(), 2);
        assert_eq!(filtered_val["edges"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_export_why_mermaid_deduplicates_edges_and_quotes_labels() {
        let paths = vec![
            DependencyPath {
                chain: vec![
                    PathBuf::from("src/app.spec.ts"),
                    PathBuf::from("src/page.tsx"),
                    PathBuf::from("src/shared.ts"),
                ],
            },
            DependencyPath {
                chain: vec![
                    PathBuf::from("src/app.spec.ts"),
                    PathBuf::from("src/page.tsx"),
                    PathBuf::from("src/utils.ts"),
                    PathBuf::from("src/shared.ts"),
                ],
            },
        ];

        let mermaid = export_why_mermaid(&paths);
        assert!(mermaid.starts_with("flowchart LR\n"));
        assert!(mermaid.contains("  n0[\"src/app.spec.ts\"]\n"));
        assert!(mermaid.contains("  n1[\"src/page.tsx\"]\n"));
        assert!(mermaid.contains("  n2[\"src/shared.ts\"]\n"));
        assert!(mermaid.contains("  n3[\"src/utils.ts\"]\n"));

        // Shared edge n0 --> n1 must appear exactly once
        assert_eq!(mermaid.matches("n0 --> n1").count(), 1);
        assert_eq!(mermaid.matches("n1 --> n2").count(), 1);
        assert_eq!(mermaid.matches("n1 --> n3").count(), 1);
        assert_eq!(mermaid.matches("n3 --> n2").count(), 1);

        // Empty input still produces valid header
        assert_eq!(export_why_mermaid(&[]), "flowchart LR\n");
    }

    #[test]
    fn test_compute_change_drivers_respects_type_only_and_symbol_diff() {
        let mut graph = DependencyGraph::new();
        let core = graph.add_file(PathBuf::from("src/core.ts"), false);
        let helper = graph.add_file(PathBuf::from("src/helper.ts"), false);
        let types = graph.add_file(PathBuf::from("src/types.ts"), false);
        let t1 = graph.add_file(PathBuf::from("src/t1.spec.ts"), true);
        let t2 = graph.add_file(PathBuf::from("src/t2.spec.ts"), true);
        let t3 = graph.add_file(PathBuf::from("src/t3.spec.ts"), true);

        graph.add_dependency_with_data(
            t1,
            core,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["alpha".into()]),
            },
        );
        graph.add_dependency_with_data(
            t2,
            core,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["beta".into()]),
            },
        );
        graph.add_dependency(t3, helper);
        graph.add_dependency_with_data(
            t3,
            types,
            EdgeData {
                kind: EdgeKind::TypeOnly,
                symbols: SymbolSet::All,
            },
        );

        let changed = vec![
            PathBuf::from("src/helper.ts"),
            PathBuf::from("src/core.ts"),
            PathBuf::from("src/types.ts"),
            PathBuf::from("./src/core.ts"), // duplicate normalized path
        ];

        // Without ignoring type-only and without symbol filtering:
        // core -> 2 tests, helper -> 1 test, types -> 1 test
        let all_drivers = compute_change_drivers(&graph, &changed, false, &HashMap::new());
        assert_eq!(
            all_drivers,
            vec![
                (PathBuf::from("src/core.ts"), 2),
                (PathBuf::from("src/helper.ts"), 1),
                (PathBuf::from("src/types.ts"), 1),
            ]
        );

        // Ignoring type-only drops src/types.ts; symbol filtering narrows src/core.ts to 1 test (t1)
        let mut symbols = HashMap::new();
        symbols.insert(
            PathBuf::from("src/core.ts"),
            ChangedSymbols::Named(["alpha".to_string()].into_iter().collect()),
        );
        let filtered_drivers = compute_change_drivers(&graph, &changed, true, &symbols);
        assert_eq!(
            filtered_drivers,
            vec![
                (PathBuf::from("src/core.ts"), 1),
                (PathBuf::from("src/helper.ts"), 1),
            ]
        );

        // Comment-only change (`ChangedSymbols::None`) drops driver completely
        let mut none_symbols = HashMap::new();
        none_symbols.insert(PathBuf::from("src/core.ts"), ChangedSymbols::None);
        let reduced = compute_change_drivers(
            &graph,
            &[PathBuf::from("src/core.ts")],
            false,
            &none_symbols,
        );
        assert!(reduced.is_empty());
    }

    #[test]
    fn test_format_impact_markdown_includes_summary_skipped_breakdown_and_drivers() {
        let mut distances = HashMap::new();
        distances.insert(PathBuf::from("src/mod.spec.ts"), 0);
        distances.insert(PathBuf::from("src/direct.spec.ts"), 1);
        distances.insert(PathBuf::from("src/trans.spec.ts"), 3);

        let result = AffectedResult {
            tests: vec![
                PathBuf::from("src/direct.spec.ts"),
                PathBuf::from("src/mod.spec.ts"),
                PathBuf::from("src/trans.spec.ts"),
            ],
            sources: vec![PathBuf::from("src/core.ts")],
            distances,
            trigger_reason: Some("Changed base ref main".to_string()),
        };

        let drivers = vec![(PathBuf::from("src/core.ts"), 2)];
        let md = format_impact_markdown(&result, 10, 40, &drivers);

        assert!(md.contains("## Scopetest Affected Summary"));
        assert!(md.contains("Changed base ref main"));
        assert!(md.contains("| Tests | 3 | 10 | 30.0% |"));
        assert!(md.contains("| Sources | 1 | 40 | 2.5% |"));
        assert!(md.contains("### Impact Breakdown"));
        assert!(md.contains("**Skipped tests:** 7 / 10 (70.0% skipped)"));
        assert!(md.contains("**Directly modified tests:** 1"));
        assert!(md.contains("**Direct dependent tests (hop 1):** 1"));
        assert!(md.contains("**Transitive dependent tests (hop 2+):** 1"));
        assert!(md.contains("### Top Drivers"));
        assert!(md.contains("- `src/core.ts` (2 tests)"));
        assert!(md.contains("### Affected Tests (3)"));

        // Verify breakdown appears between the table and Top Drivers
        let table_pos = md.find("| Sources |").unwrap();
        let breakdown_pos = md.find("### Impact Breakdown").unwrap();
        let drivers_pos = md.find("### Top Drivers").unwrap();
        assert!(table_pos < breakdown_pos && breakdown_pos < drivers_pos);
    }

    #[test]
    fn test_scc_bitset_stats_and_bit_parallel_drivers_match_bruteforce_bfs() {
        use crate::affected::{AffectedTestFinder, FindOptions};
        use crate::git::ChangeSet;

        let mut graph = DependencyGraph::new();

        // Build a graph with cycles, diamonds, TypeOnly edges, deleted node holes, and >64 drivers
        // to exercise multi-chunk 64-bit bit-parallel BFS and SCC condensation DP.
        let base = graph.add_file(PathBuf::from("src/base.ts"), false);
        let left = graph.add_file(PathBuf::from("src/diamond_left.ts"), false);
        let right = graph.add_file(PathBuf::from("src/diamond_right.ts"), false);
        let top = graph.add_file(PathBuf::from("src/diamond_top.ts"), false);

        // Cycle 1: c1 <-> c2 <-> c3 -> base
        let c1 = graph.add_file(PathBuf::from("src/c1.ts"), false);
        let c2 = graph.add_file(PathBuf::from("src/c2.ts"), false);
        let c3 = graph.add_file(PathBuf::from("src/c3.ts"), false);

        // Cycle 2 containing a test: t_cyc -> s_cyc -> t_cyc
        let s_cyc = graph.add_file(PathBuf::from("src/s_cyc.ts"), false);
        let t_cyc = graph.add_file(PathBuf::from("src/t_cyc.spec.ts"), true);

        // Type-only branch
        let type_leaf = graph.add_file(PathBuf::from("src/type_leaf.ts"), false);
        let type_mid = graph.add_file(PathBuf::from("src/type_mid.ts"), false);
        let t_type = graph.add_file(PathBuf::from("src/t_type.spec.ts"), true);

        // Diamond + cycle tests
        let t_top = graph.add_file(PathBuf::from("src/t_top.spec.ts"), true);
        let t_c1 = graph.add_file(PathBuf::from("src/t_c1.spec.ts"), true);

        // Create a removed node hole in StableDiGraph indices
        let deleted = graph.add_file(PathBuf::from("src/deleted.ts"), false);
        graph.remove_file(deleted);

        // Diamond edges: top -> left -> base, top -> right -> base
        graph.add_dependency(left, base);
        graph.add_dependency(right, base);
        graph.add_dependency(top, left);
        graph.add_dependency(top, right);
        graph.add_dependency(t_top, top);

        // Cycle 1 edges with named symbols on one edge
        graph.add_dependency(c1, c2);
        graph.add_dependency(c2, c3);
        graph.add_dependency(c3, c1);
        graph.add_dependency(c3, base);
        graph.add_dependency_with_data(
            t_c1,
            c1,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["fnA".into()]),
            },
        );
        graph.add_dependency_with_data(
            left,
            c2,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["fnB".into()]),
            },
        );

        // Cycle 2 edges (source & test mutual dependency)
        graph.add_dependency(t_cyc, s_cyc);
        graph.add_dependency(s_cyc, t_cyc);

        // TypeOnly edges: t_type -type-> type_mid -> type_leaf, and top -type-> type_leaf
        graph.add_dependency(type_mid, type_leaf);
        graph.add_dependency_with_data(
            t_type,
            type_mid,
            EdgeData {
                kind: EdgeKind::TypeOnly,
                symbols: SymbolSet::All,
            },
        );
        graph.add_dependency_with_data(
            top,
            type_leaf,
            EdgeData {
                kind: EdgeKind::TypeOnly,
                symbols: SymbolSet::All,
            },
        );

        // Add 70 extra source nodes feeding into diamond/tests so drivers span multiple 64-bit chunks
        let mut all_changed: Vec<PathBuf> = vec![
            PathBuf::from("src/base.ts"),
            PathBuf::from("src/diamond_left.ts"),
            PathBuf::from("src/diamond_right.ts"),
            PathBuf::from("src/diamond_top.ts"),
            PathBuf::from("src/c1.ts"),
            PathBuf::from("src/c2.ts"),
            PathBuf::from("src/c3.ts"),
            PathBuf::from("src/s_cyc.ts"),
            PathBuf::from("src/t_cyc.spec.ts"),
            PathBuf::from("src/type_leaf.ts"),
            PathBuf::from("src/type_mid.ts"),
            PathBuf::from("src/nonexistent.ts"),
        ];

        for i in 0..70 {
            let p = PathBuf::from(format!("src/extra_{i:02}.ts"));
            let id = graph.add_file(p.clone(), false);
            match i % 4 {
                0 => graph.add_dependency(base, id),
                1 => graph.add_dependency(c1, id),
                2 => graph.add_dependency_with_data(
                    t_type,
                    id,
                    EdgeData {
                        kind: EdgeKind::TypeOnly,
                        symbols: SymbolSet::All,
                    },
                ),
                _ => {
                    // orphan source (no dependent tests)
                }
            }
            all_changed.push(p);
        }

        // 1. Verify SCC-bitset compute_graph_stats matches brute-force BFS for every source node
        let stats = compute_graph_stats(&graph, usize::MAX);
        let mut expected_blast = Vec::new();
        let mut expected_orphans = Vec::new();
        for id in graph.get_all_files() {
            let node = graph.get_file_node(id).unwrap();
            if is_test_node(node) || node.kind != NodeKind::Source || is_in_node_modules(&node.path)
            {
                continue;
            }
            let deps = graph.get_transitive_dependents(&[id]);
            let mut reachable_files = 0usize;
            let mut reachable_tests = 0usize;
            for dep_id in deps {
                if dep_id == id {
                    continue;
                }
                reachable_files += 1;
                if graph.get_file_node(dep_id).is_some_and(is_test_node) {
                    reachable_tests += 1;
                }
            }
            if reachable_tests == 0 {
                expected_orphans.push(node.path.clone());
            }
            expected_blast.push(BlastRadiusEntry {
                path: node.path.clone(),
                reachable_tests,
                reachable_files,
            });
        }
        expected_blast.sort_by(|a, b| {
            b.reachable_tests
                .cmp(&a.reachable_tests)
                .then_with(|| b.reachable_files.cmp(&a.reachable_files))
                .then_with(|| a.path.cmp(&b.path))
        });
        expected_orphans.sort();

        assert_eq!(stats.top_blast_radius, expected_blast);
        assert_eq!(stats.orphan_sources, expected_orphans);

        // 2. Verify bit-parallel compute_change_drivers matches brute-force AffectedTestFinder
        let finder = AffectedTestFinder::new(&graph);
        let brute_force_drivers = |ignore_type_only: bool,
                                   syms: &HashMap<PathBuf, ChangedSymbols>|
         -> Vec<(PathBuf, usize)> {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for raw in &all_changed {
                let norm = DependencyGraph::normalize_rel_path(raw);
                if !seen.insert(norm.clone()) {
                    continue;
                }
                let changes = ChangeSet {
                    modified: vec![norm.clone()],
                    ..Default::default()
                };
                let mut single = HashMap::new();
                if let Some(s) = syms.get(&norm) {
                    single.insert(norm.clone(), s.clone());
                }
                let res = finder.find_affected_with_options(
                    &changes,
                    &FindOptions {
                        ignore_type_only,
                        changed_symbols: single,
                        ..Default::default()
                    },
                );
                if !res.tests.is_empty() {
                    out.push((norm, res.tests.len()));
                }
            }
            out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            out
        };

        let empty_syms = HashMap::new();
        assert_eq!(
            compute_change_drivers(&graph, &all_changed, false, &empty_syms),
            brute_force_drivers(false, &empty_syms)
        );
        assert_eq!(
            compute_change_drivers(&graph, &all_changed, true, &empty_syms),
            brute_force_drivers(true, &empty_syms)
        );

        // 3. Verify symbol-aware rayon path also matches brute-force AffectedTestFinder
        let mut sym_map = HashMap::new();
        sym_map.insert(
            PathBuf::from("src/c1.ts"),
            ChangedSymbols::Named(["fnA".to_string()].into_iter().collect()),
        );
        sym_map.insert(
            PathBuf::from("src/c2.ts"),
            ChangedSymbols::Named(["unusedSym".to_string()].into_iter().collect()),
        );
        sym_map.insert(PathBuf::from("src/base.ts"), ChangedSymbols::None);
        sym_map.insert(PathBuf::from("src/t_cyc.spec.ts"), ChangedSymbols::None);

        assert_eq!(
            compute_change_drivers(&graph, &all_changed, false, &sym_map),
            brute_force_drivers(false, &sym_map)
        );
        assert_eq!(
            compute_change_drivers(&graph, &all_changed, true, &sym_map),
            brute_force_drivers(true, &sym_map)
        );
    }
}
