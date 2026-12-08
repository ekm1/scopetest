use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};

use crate::git::{ChangeSet, GitChangeDetector};
use crate::graph::{DependencyGraph, EdgeKind, FileId, NodeKind, SymbolSet};
use crate::symbol::ChangedSymbols;

const MAX_WHY_PATHS: usize = 25;
const MAX_WHY_DEPTH: usize = 32;
const MAX_WHY_QUEUE_POPS: usize = 10_000;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FindOptions {
    pub ignore_type_only: bool,
    pub extra_affected_files: HashSet<PathBuf>,
    pub trigger_reason: Option<String>,
    pub run_all: bool,
    pub changed_symbols: HashMap<PathBuf, ChangedSymbols>,
}

/// Computes per-file exported symbol diffs for modified files in `changes` relative to `base_ref`.
///
/// Files that cannot be loaded from git or disk are omitted so traversal falls back to
/// treating all exports in those files as potentially changed.
pub fn compute_changed_symbols(
    root: &Path,
    git: &GitChangeDetector,
    base_ref: &str,
    changes: &ChangeSet,
) -> HashMap<PathBuf, ChangedSymbols> {
    let mut changed = HashMap::new();
    if changes.modified.is_empty() {
        return changed;
    }

    let effective_ref = git
        .merge_base(base_ref)
        .unwrap_or_else(|_| base_ref.to_string());

    for rel_path in &changes.modified {
        let norm_rel = DependencyGraph::normalize_rel_path(rel_path);
        if changed.contains_key(&norm_rel) {
            continue;
        }
        if let Some(old_src) = git.get_file_at_ref(&effective_ref, &norm_rel)
            && let Ok(new_src) = std::fs::read_to_string(root.join(&norm_rel))
        {
            let diff = crate::symbol::diff_exported_symbols(&old_src, &new_src, &norm_rel);
            changed.insert(norm_rel, diff);
        }
    }

    changed
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AffectedResult {
    pub tests: Vec<PathBuf>,
    pub sources: Vec<PathBuf>,
    pub distances: HashMap<PathBuf, usize>,
    pub trigger_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyPath {
    pub chain: Vec<PathBuf>,
}

impl DependencyPath {
    pub fn format(&self) -> String {
        self.chain
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" → ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhyResult {
    NotInGraph,
    NotAffected,
    Affected(Vec<DependencyPath>),
}

pub struct AffectedTestFinder<'a> {
    graph: &'a DependencyGraph,
}

impl<'a> AffectedTestFinder<'a> {
    pub fn new(graph: &'a DependencyGraph) -> Self {
        Self { graph }
    }

    pub fn find_affected(&self, changes: &ChangeSet) -> AffectedResult {
        self.find_affected_with_options(changes, &FindOptions::default())
    }

    pub fn find_affected_with_options(
        &self,
        changes: &ChangeSet,
        options: &FindOptions,
    ) -> AffectedResult {
        let seed_ids = self.collect_seed_ids(changes, &options.extra_affected_files);

        if options.run_all {
            let seed_set: HashSet<FileId> = seed_ids.into_iter().collect();
            let mut tests = Vec::new();
            let mut sources = Vec::new();
            let mut distances = HashMap::new();
            let mut seen_paths = HashSet::new();

            for id in self.graph.get_all_files() {
                let Some(node) = self.graph.get_file_node(id) else {
                    continue;
                };
                if !seen_paths.insert(node.path.clone()) {
                    continue;
                }

                let dist = usize::from(!seed_set.contains(&id));
                if node.is_test || node.kind == NodeKind::Test {
                    tests.push(node.path.clone());
                    distances.insert(node.path.clone(), dist);
                } else if node.kind == NodeKind::Source && !is_in_node_modules(&node.path) {
                    sources.push(node.path.clone());
                    distances.insert(node.path.clone(), dist);
                }
            }

            tests.sort();
            sources.sort();

            return AffectedResult {
                tests,
                sources,
                distances,
                trigger_reason: options.trigger_reason.clone(),
            };
        }

        if seed_ids.is_empty() {
            return AffectedResult {
                trigger_reason: options.trigger_reason.clone(),
                ..Default::default()
            };
        }

        let affected_map = if options.changed_symbols.is_empty() {
            self.graph
                .get_transitive_dependents_filtered(&seed_ids, options.ignore_type_only)
        } else {
            self.find_transitive_dependents_symbol_aware(&seed_ids, changes, options)
        };

        let mut tests = Vec::new();
        let mut sources = Vec::new();
        let mut distances = HashMap::new();
        let mut seen_paths = HashSet::new();

        for (id, dist) in affected_map {
            let Some(node) = self.graph.get_file_node(id) else {
                continue;
            };
            if !seen_paths.insert(node.path.clone()) {
                continue;
            }

            if node.is_test || node.kind == NodeKind::Test {
                tests.push(node.path.clone());
                distances.insert(node.path.clone(), dist);
            } else if node.kind == NodeKind::Source && !is_in_node_modules(&node.path) {
                sources.push(node.path.clone());
                distances.insert(node.path.clone(), dist);
            }
        }

        tests.sort();
        sources.sort();

        AffectedResult {
            tests,
            sources,
            distances,
            trigger_reason: options.trigger_reason.clone(),
        }
    }

    pub fn explain_why(
        &self,
        test_path: &Path,
        changes: &ChangeSet,
        all: bool,
        ignore_type_only: bool,
    ) -> WhyResult {
        let Some(test_id) = self.lookup_file_id(test_path) else {
            return WhyResult::NotInGraph;
        };

        let changed_ids: HashSet<FileId> = changes
            .all_changed()
            .into_iter()
            .chain(changes.all_deleted_or_renamed_old())
            .filter_map(|p| self.lookup_file_id(&p))
            .collect();

        if changed_ids.is_empty() {
            return WhyResult::NotAffected;
        }

        if !all {
            let mut queue: VecDeque<FileId> = VecDeque::new();
            let mut parents: HashMap<FileId, Option<FileId>> = HashMap::new();
            queue.push_back(test_id);
            parents.insert(test_id, None);

            while let Some(current) = queue.pop_front() {
                if changed_ids.contains(&current) {
                    let mut chain_ids = Vec::new();
                    let mut cursor = Some(current);
                    while let Some(id) = cursor {
                        chain_ids.push(id);
                        cursor = parents.get(&id).copied().flatten();
                    }
                    chain_ids.reverse();
                    let chain: Vec<PathBuf> = chain_ids
                        .into_iter()
                        .filter_map(|id| self.graph.get_file_path(id).map(Path::to_path_buf))
                        .collect();
                    return WhyResult::Affected(vec![DependencyPath { chain }]);
                }

                let mut deps: Vec<(FileId, &Path)> = self
                    .graph
                    .get_dependencies_with_edges(current)
                    .into_iter()
                    .filter(|(_, edge)| {
                        !(ignore_type_only && matches!(edge.kind, EdgeKind::TypeOnly))
                    })
                    .filter_map(|(dep_id, _)| {
                        self.graph.get_file_path(dep_id).map(|path| (dep_id, path))
                    })
                    .collect();
                deps.sort_by(|a, b| a.1.cmp(b.1));

                for (dep_id, _) in deps {
                    if let Entry::Vacant(entry) = parents.entry(dep_id) {
                        entry.insert(Some(current));
                        queue.push_back(dep_id);
                    }
                }
            }

            return WhyResult::NotAffected;
        }

        // Backward reachability pass from changed_ids to prune dead branches before enumerating paths.
        let mut can_reach_changed: HashSet<FileId> = HashSet::new();
        let mut rev_queue: VecDeque<FileId> = VecDeque::new();
        for &cid in &changed_ids {
            if can_reach_changed.insert(cid) {
                rev_queue.push_back(cid);
            }
        }
        while let Some(current) = rev_queue.pop_front() {
            for (dependent, edge) in self.graph.get_dependents_with_edges(current) {
                if ignore_type_only && matches!(edge.kind, EdgeKind::TypeOnly) {
                    continue;
                }
                if can_reach_changed.insert(dependent) {
                    rev_queue.push_back(dependent);
                }
            }
        }

        if !can_reach_changed.contains(&test_id) {
            return WhyResult::NotAffected;
        }

        let mut collected: Vec<DependencyPath> = Vec::new();
        let mut path_queue: VecDeque<Vec<FileId>> = VecDeque::new();
        path_queue.push_back(vec![test_id]);
        let mut pops = 0usize;

        while let Some(path) = path_queue.pop_front() {
            if collected.len() >= MAX_WHY_PATHS || pops >= MAX_WHY_QUEUE_POPS {
                break;
            }
            pops += 1;

            let current = *path.last().expect("path must be non-empty");
            if changed_ids.contains(&current) {
                let chain: Vec<PathBuf> = path
                    .iter()
                    .filter_map(|&id| self.graph.get_file_path(id).map(Path::to_path_buf))
                    .collect();
                collected.push(DependencyPath { chain });
                if collected.len() >= MAX_WHY_PATHS {
                    break;
                }
            }

            if path.len() > MAX_WHY_DEPTH {
                continue;
            }

            let mut deps: Vec<(FileId, &Path)> = self
                .graph
                .get_dependencies_with_edges(current)
                .into_iter()
                .filter(|(dep_id, edge)| {
                    !(ignore_type_only && matches!(edge.kind, EdgeKind::TypeOnly))
                        && can_reach_changed.contains(dep_id)
                        && !path.contains(dep_id)
                })
                .filter_map(|(dep_id, _)| {
                    self.graph.get_file_path(dep_id).map(|path| (dep_id, path))
                })
                .collect();
            deps.sort_by(|a, b| a.1.cmp(b.1));

            for (dep_id, _) in deps {
                let mut next_path = path.clone();
                next_path.push(dep_id);
                path_queue.push_back(next_path);
            }
        }

        collected.sort_by(|a, b| {
            a.chain
                .len()
                .cmp(&b.chain.len())
                .then_with(|| a.chain.cmp(&b.chain))
        });
        collected.dedup();

        if collected.is_empty() {
            WhyResult::NotAffected
        } else {
            WhyResult::Affected(collected)
        }
    }

    pub fn find_why(&self, test_path: &Path, changes: &ChangeSet) -> Option<DependencyPath> {
        match self.explain_why(test_path, changes, false, false) {
            WhyResult::Affected(mut paths) => paths.drain(..).next(),
            WhyResult::NotInGraph | WhyResult::NotAffected => None,
        }
    }

    pub fn find_all_paths_to_test(
        &self,
        test_path: &Path,
        changes: &ChangeSet,
    ) -> Vec<DependencyPath> {
        match self.explain_why(test_path, changes, true, false) {
            WhyResult::Affected(paths) => paths,
            WhyResult::NotInGraph | WhyResult::NotAffected => Vec::new(),
        }
    }

    pub fn get_totals(&self) -> (usize, usize) {
        let mut test_count = 0usize;
        let mut source_count = 0usize;

        for id in self.graph.get_all_files() {
            if let Some(node) = self.graph.get_file_node(id) {
                if node.is_test || node.kind == NodeKind::Test {
                    test_count += 1;
                } else if node.kind == NodeKind::Source && !is_in_node_modules(&node.path) {
                    source_count += 1;
                }
            }
        }

        (test_count, source_count)
    }

    fn lookup_file_id(&self, path: &Path) -> Option<FileId> {
        let norm = DependencyGraph::normalize_rel_path(path);
        self.graph
            .get_file_id(&norm)
            .or_else(|| self.graph.get_file_id(path))
    }

    fn collect_seed_ids(
        &self,
        changes: &ChangeSet,
        extra_affected_files: &HashSet<PathBuf>,
    ) -> Vec<FileId> {
        let mut seed_ids = Vec::new();
        let mut seen = HashSet::new();

        for path in changes
            .all_changed()
            .into_iter()
            .chain(changes.all_deleted_or_renamed_old())
            .chain(extra_affected_files.iter().cloned())
        {
            if let Some(id) = self.lookup_file_id(&path)
                && seen.insert(id)
            {
                seed_ids.push(id);
            }
        }

        seed_ids
    }

    fn find_transitive_dependents_symbol_aware(
        &self,
        seed_ids: &[FileId],
        changes: &ChangeSet,
        options: &FindOptions,
    ) -> HashMap<FileId, usize> {
        let mut unrestricted_seeds: HashSet<FileId> = HashSet::new();
        for path in options
            .extra_affected_files
            .iter()
            .chain(changes.added.iter())
            .chain(changes.deleted.iter())
            .chain(changes.renamed.iter().flat_map(|(old, new)| [old, new]))
        {
            if let Some(id) = self.lookup_file_id(path) {
                unrestricted_seeds.insert(id);
            }
        }

        let mut changed_by_id: HashMap<FileId, ChangedSymbols> = HashMap::new();
        for (path, syms) in &options.changed_symbols {
            let Some(id) = self.lookup_file_id(path) else {
                continue;
            };
            match changed_by_id.entry(id) {
                Entry::Vacant(entry) => {
                    entry.insert(syms.clone());
                }
                Entry::Occupied(mut entry) => {
                    merge_changed_symbols(entry.get_mut(), syms);
                }
            }
        }

        let mut distances: HashMap<FileId, usize> = HashMap::new();
        let mut expanded_full: HashSet<FileId> = HashSet::new();
        let mut queue: VecDeque<(FileId, usize)> = VecDeque::new();
        let mut named_seeds: Vec<(FileId, &HashSet<String>)> = Vec::new();

        // Pass 1: classify all distance-0 seeds first so every active seed gets distance 0
        // and all unrestricted distance-0 seeds precede distance-1 entries in the BFS queue.
        for &seed_id in seed_ids {
            let Some(node) = self.graph.get_file_node(seed_id) else {
                continue;
            };

            let is_unrestricted = unrestricted_seeds.contains(&seed_id)
                || node.is_test
                || node.kind == NodeKind::Test;

            if is_unrestricted {
                distances.insert(seed_id, 0);
                if expanded_full.insert(seed_id) {
                    queue.push_back((seed_id, 0));
                }
                continue;
            }

            match changed_by_id.get(&seed_id) {
                Some(ChangedSymbols::None) => {
                    // Comment/whitespace-only or unused private change on a non-test source file:
                    // do not mark at distance 0 and do not propagate to dependents.
                }
                Some(ChangedSymbols::Named(changed_set)) => {
                    distances.insert(seed_id, 0);
                    named_seeds.push((seed_id, changed_set));
                }
                Some(ChangedSymbols::All) | None => {
                    distances.insert(seed_id, 0);
                    if expanded_full.insert(seed_id) {
                        queue.push_back((seed_id, 0));
                    }
                }
            }
        }

        // Pass 2: traverse direct incoming edges of named-restricted seeds at distance 1
        // only when the edge imports all symbols or at least one changed symbol.
        for (seed_id, changed_set) in named_seeds {
            for (dep_id, edge) in self.graph.get_dependents_with_edges(seed_id) {
                if dep_id == seed_id {
                    continue;
                }
                if options.ignore_type_only && matches!(edge.kind, EdgeKind::TypeOnly) {
                    continue;
                }
                let symbol_matches = match &edge.symbols {
                    SymbolSet::All => true,
                    SymbolSet::Named(names) => names.iter().any(|name| changed_set.contains(name)),
                };
                if !symbol_matches {
                    continue;
                }
                if expanded_full.insert(dep_id) {
                    distances.entry(dep_id).or_insert(1);
                    queue.push_back((dep_id, 1));
                }
            }
        }

        // Pass 3: standard transitive BFS from all queued nodes, preserving shortest distances.
        while let Some((current, dist)) = queue.pop_front() {
            for (dependent, edge) in self.graph.get_dependents_with_edges(current) {
                if options.ignore_type_only && matches!(edge.kind, EdgeKind::TypeOnly) {
                    continue;
                }
                if expanded_full.insert(dependent) {
                    let next_dist = dist + 1;
                    distances.entry(dependent).or_insert(next_dist);
                    queue.push_back((dependent, next_dist));
                }
            }
        }

        distances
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

fn is_in_node_modules(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(part) if part == "node_modules"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeData, FileNode};

    fn create_test_graph() -> DependencyGraph {
        let mut graph = DependencyGraph::new();

        let utils = graph.add_file(PathBuf::from("/src/utils.ts"), false);
        let component = graph.add_file(PathBuf::from("/src/component.ts"), false);
        let test = graph.add_file(PathBuf::from("/src/test.spec.ts"), true);

        graph.add_dependency(component, utils);
        graph.add_dependency(test, component);

        graph
    }

    #[test]
    fn test_find_affected_direct() {
        let graph = create_test_graph();
        let finder = AffectedTestFinder::new(&graph);

        let changes = ChangeSet {
            modified: vec![PathBuf::from("/src/component.ts")],
            ..Default::default()
        };

        let result = finder.find_affected(&changes);

        assert_eq!(result.tests.len(), 1);
        assert!(result.tests[0].to_string_lossy().contains("test.spec.ts"));
    }

    #[test]
    fn test_find_affected_transitive() {
        let graph = create_test_graph();
        let finder = AffectedTestFinder::new(&graph);

        let changes = ChangeSet {
            modified: vec![PathBuf::from("/src/utils.ts")],
            ..Default::default()
        };

        let result = finder.find_affected(&changes);

        assert_eq!(result.tests.len(), 1);
        assert!(result.tests[0].to_string_lossy().contains("test.spec.ts"));
        assert!(!result.sources.is_empty());
    }

    #[test]
    fn test_find_affected_no_changes() {
        let graph = create_test_graph();
        let finder = AffectedTestFinder::new(&graph);

        let changes = ChangeSet {
            modified: vec![PathBuf::from("/src/unknown.ts")],
            ..Default::default()
        };

        let result = finder.find_affected(&changes);

        assert!(result.tests.is_empty());
    }

    #[test]
    fn test_find_options_ignore_type_only() {
        let mut graph = DependencyGraph::new();
        let types = graph.add_file(PathBuf::from("src/types.ts"), false);
        let impl_file = graph.add_file(PathBuf::from("src/impl.ts"), false);
        let type_test = graph.add_file(PathBuf::from("src/type_only.spec.ts"), true);
        let runtime_test = graph.add_file(PathBuf::from("src/runtime.spec.ts"), true);

        graph.add_dependency_with_data(
            type_test,
            types,
            EdgeData {
                kind: EdgeKind::TypeOnly,
                symbols: SymbolSet::Named(vec!["MyType".into()]),
            },
        );
        graph.add_dependency(impl_file, types);
        graph.add_dependency(runtime_test, impl_file);

        let finder = AffectedTestFinder::new(&graph);
        let changes = ChangeSet {
            modified: vec![PathBuf::from("src/types.ts")],
            ..Default::default()
        };

        let with_types = finder.find_affected_with_options(&changes, &FindOptions::default());
        assert_eq!(
            with_types.tests,
            vec![
                PathBuf::from("src/runtime.spec.ts"),
                PathBuf::from("src/type_only.spec.ts"),
            ]
        );

        let without_types = finder.find_affected_with_options(
            &changes,
            &FindOptions {
                ignore_type_only: true,
                ..Default::default()
            },
        );
        assert_eq!(
            without_types.tests,
            vec![PathBuf::from("src/runtime.spec.ts")]
        );
        assert_eq!(
            without_types.sources,
            vec![PathBuf::from("src/impl.ts"), PathBuf::from("src/types.ts")]
        );
    }

    #[test]
    fn test_find_options_run_all_trigger_reason_and_get_totals() {
        let mut graph = DependencyGraph::new();
        let a = graph.add_file(PathBuf::from("src/a.ts"), false);
        let _b = graph.add_file(PathBuf::from("src/b.ts"), false);
        let _t1 = graph.add_file(PathBuf::from("src/a.spec.ts"), true);
        let _t2 = graph.add_file(PathBuf::from("src/b.spec.ts"), true);
        graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("src/styles.css"),
            false,
            NodeKind::Asset,
            1,
            0,
            10,
            [0; 32],
        ));
        graph.add_file_node(FileNode::with_metadata(
            PathBuf::from("node_modules/pkg/index.ts"),
            false,
            NodeKind::Source,
            1,
            0,
            10,
            [0; 32],
        ));

        let finder = AffectedTestFinder::new(&graph);
        assert_eq!(finder.get_totals(), (2, 2));

        let changes = ChangeSet {
            modified: vec![PathBuf::from("src/a.ts")],
            ..Default::default()
        };
        let options = FindOptions {
            run_all: true,
            trigger_reason: Some("Global dependency changed: package-lock.json".to_string()),
            ..Default::default()
        };

        let result = finder.find_affected_with_options(&changes, &options);
        assert_eq!(
            result.tests,
            vec![
                PathBuf::from("src/a.spec.ts"),
                PathBuf::from("src/b.spec.ts"),
            ]
        );
        assert_eq!(
            result.sources,
            vec![PathBuf::from("src/a.ts"), PathBuf::from("src/b.ts")]
        );
        assert_eq!(result.distances.get(Path::new("src/a.ts")), Some(&0));
        assert_eq!(result.distances.get(Path::new("src/b.ts")), Some(&1));
        assert_eq!(result.distances.get(Path::new("src/a.spec.ts")), Some(&1));
        assert_eq!(result.distances.get(Path::new("src/b.spec.ts")), Some(&1));
        assert!(!result.distances.contains_key(Path::new("src/styles.css")));
        assert_eq!(
            result.trigger_reason.as_deref(),
            Some("Global dependency changed: package-lock.json")
        );
        let _ = a;
    }

    #[test]
    fn test_find_options_extra_affected_files_and_distances() {
        let mut graph = DependencyGraph::new();
        let a = graph.add_file(PathBuf::from("src/a.ts"), false);
        let b = graph.add_file(PathBuf::from("src/b.ts"), false);
        let c = graph.add_file(PathBuf::from("src/c.ts"), false);
        let t_chain = graph.add_file(PathBuf::from("src/chain.spec.ts"), true);
        let t_direct_extra = graph.add_file(PathBuf::from("src/extra.spec.ts"), true);

        // t_chain -> c -> b -> a, plus shortcut t_chain -> a
        graph.add_dependency(b, a);
        graph.add_dependency(c, b);
        graph.add_dependency(t_chain, c);
        graph.add_dependency(t_chain, a);

        let finder = AffectedTestFinder::new(&graph);
        let mut extra = HashSet::new();
        extra.insert(PathBuf::from("./src/extra.spec.ts"));

        let changes = ChangeSet {
            deleted: vec![PathBuf::from("src/a.ts")],
            ..Default::default()
        };

        let result = finder.find_affected_with_options(
            &changes,
            &FindOptions {
                extra_affected_files: extra,
                ..Default::default()
            },
        );

        assert_eq!(
            result.tests,
            vec![
                PathBuf::from("src/chain.spec.ts"),
                PathBuf::from("src/extra.spec.ts"),
            ]
        );
        assert_eq!(result.distances.get(Path::new("src/a.ts")), Some(&0));
        assert_eq!(result.distances.get(Path::new("src/b.ts")), Some(&1));
        assert_eq!(result.distances.get(Path::new("src/c.ts")), Some(&2));
        assert_eq!(
            result.distances.get(Path::new("src/chain.spec.ts")),
            Some(&1)
        );
        assert_eq!(
            result.distances.get(Path::new("src/extra.spec.ts")),
            Some(&0)
        );
        let _ = t_direct_extra;
    }

    #[test]
    fn test_explain_why_not_in_graph_not_affected_and_affected() {
        let mut graph = DependencyGraph::new();
        let utils = graph.add_file(PathBuf::from("src/utils.ts"), false);
        let types = graph.add_file(PathBuf::from("src/types.ts"), false);
        let comp = graph.add_file(PathBuf::from("src/comp.ts"), false);
        let test = graph.add_file(PathBuf::from("src/comp.spec.ts"), true);

        graph.add_dependency_with_data(
            comp,
            types,
            EdgeData {
                kind: EdgeKind::TypeOnly,
                symbols: SymbolSet::Named(vec!["Props".into()]),
            },
        );
        graph.add_dependency(test, comp);

        let finder = AffectedTestFinder::new(&graph);

        let changes_utils = ChangeSet {
            modified: vec![PathBuf::from("src/utils.ts")],
            ..Default::default()
        };
        assert_eq!(
            finder.explain_why(
                Path::new("src/missing.spec.ts"),
                &changes_utils,
                false,
                false
            ),
            WhyResult::NotInGraph
        );
        assert_eq!(
            finder.explain_why(Path::new("src/comp.spec.ts"), &changes_utils, false, false),
            WhyResult::NotAffected
        );

        let changes_types = ChangeSet {
            modified: vec![PathBuf::from("src/types.ts")],
            ..Default::default()
        };
        assert_eq!(
            finder.explain_why(Path::new("src/comp.spec.ts"), &changes_types, false, true),
            WhyResult::NotAffected
        );
        assert_eq!(
            finder.explain_why(
                Path::new("./src/comp.spec.ts"),
                &changes_types,
                false,
                false
            ),
            WhyResult::Affected(vec![DependencyPath {
                chain: vec![
                    PathBuf::from("src/comp.spec.ts"),
                    PathBuf::from("src/comp.ts"),
                    PathBuf::from("src/types.ts"),
                ],
            }])
        );
        let _ = utils;
    }

    #[test]
    fn test_find_why_and_find_all_paths_consistent_direction_and_cycles() {
        let mut graph = DependencyGraph::new();
        let utils = graph.add_file(PathBuf::from("src/utils.ts"), false);
        let a = graph.add_file(PathBuf::from("src/a.ts"), false);
        let b = graph.add_file(PathBuf::from("src/b.ts"), false);
        let test = graph.add_file(PathBuf::from("src/app.spec.ts"), true);

        // Diamond + cycle a <-> b
        graph.add_dependency(test, a);
        graph.add_dependency(test, b);
        graph.add_dependency(a, b);
        graph.add_dependency(b, a);
        graph.add_dependency(a, utils);
        graph.add_dependency(b, utils);

        let finder = AffectedTestFinder::new(&graph);
        let changes = ChangeSet {
            modified: vec![PathBuf::from("src/utils.ts")],
            ..Default::default()
        };

        let shortest = finder
            .find_why(Path::new("src/app.spec.ts"), &changes)
            .unwrap();
        assert_eq!(
            shortest.chain.first(),
            Some(&PathBuf::from("src/app.spec.ts"))
        );
        assert_eq!(shortest.chain.last(), Some(&PathBuf::from("src/utils.ts")));
        assert_eq!(shortest.chain.len(), 3);

        let all_paths = finder.find_all_paths_to_test(Path::new("src/app.spec.ts"), &changes);
        assert_eq!(all_paths.len(), 4);
        for path in &all_paths {
            assert_eq!(path.chain.first(), Some(&PathBuf::from("src/app.spec.ts")));
            assert_eq!(path.chain.last(), Some(&PathBuf::from("src/utils.ts")));
        }
        assert!(all_paths.contains(&shortest));
    }

    #[test]
    fn test_symbol_level_filters_unrelated_named_importers() {
        let mut graph = DependencyGraph::new();
        let utils = graph.add_file(PathBuf::from("src/utils.ts"), false);
        let mid_b = graph.add_file(PathBuf::from("src/midB.ts"), false);
        let test_a = graph.add_file(PathBuf::from("src/testA.spec.ts"), true);
        let test_b = graph.add_file(PathBuf::from("src/testB.spec.ts"), true);
        let ns_test = graph.add_file(PathBuf::from("src/ns.spec.ts"), true);
        let transitive_b = graph.add_file(PathBuf::from("src/transitiveB.spec.ts"), true);

        graph.add_dependency_with_data(
            test_a,
            utils,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["helperA".into()]),
            },
        );
        graph.add_dependency_with_data(
            test_b,
            utils,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["helperB".into()]),
            },
        );
        graph.add_dependency_with_data(
            ns_test,
            utils,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::All,
            },
        );
        graph.add_dependency_with_data(
            mid_b,
            utils,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["helperB".into()]),
            },
        );
        graph.add_dependency_with_data(
            transitive_b,
            mid_b,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["useMidB".into()]),
            },
        );

        let finder = AffectedTestFinder::new(&graph);
        let changes = ChangeSet {
            modified: vec![PathBuf::from("src/utils.ts")],
            ..Default::default()
        };
        let mut changed_symbols = HashMap::new();
        changed_symbols.insert(
            PathBuf::from("src/utils.ts"),
            ChangedSymbols::Named(HashSet::from(["helperB".to_string()])),
        );

        let result = finder.find_affected_with_options(
            &changes,
            &FindOptions {
                changed_symbols,
                ..Default::default()
            },
        );

        assert_eq!(
            result.tests,
            vec![
                PathBuf::from("src/ns.spec.ts"),
                PathBuf::from("src/testB.spec.ts"),
                PathBuf::from("src/transitiveB.spec.ts"),
            ]
        );
        assert_eq!(
            result.sources,
            vec![PathBuf::from("src/midB.ts"), PathBuf::from("src/utils.ts")]
        );
        assert_eq!(result.distances.get(Path::new("src/utils.ts")), Some(&0));
        assert_eq!(result.distances.get(Path::new("src/midB.ts")), Some(&1));
        assert_eq!(
            result.distances.get(Path::new("src/testB.spec.ts")),
            Some(&1)
        );
        assert_eq!(result.distances.get(Path::new("src/ns.spec.ts")), Some(&1));
        assert_eq!(
            result.distances.get(Path::new("src/transitiveB.spec.ts")),
            Some(&2)
        );
        assert!(
            !result
                .distances
                .contains_key(Path::new("src/testA.spec.ts"))
        );
    }

    #[test]
    fn test_symbol_level_comment_only_change_affects_zero_tests() {
        let mut graph = DependencyGraph::new();
        let utils = graph.add_file(PathBuf::from("src/utils.ts"), false);
        let test = graph.add_file(PathBuf::from("src/app.spec.ts"), true);
        graph.add_dependency(test, utils);

        let finder = AffectedTestFinder::new(&graph);

        // Comment-only change on a source file propagates to zero tests.
        let source_changes = ChangeSet {
            modified: vec![PathBuf::from("src/utils.ts")],
            ..Default::default()
        };
        let mut source_symbols = HashMap::new();
        source_symbols.insert(PathBuf::from("src/utils.ts"), ChangedSymbols::None);

        let source_result = finder.find_affected_with_options(
            &source_changes,
            &FindOptions {
                changed_symbols: source_symbols,
                ..Default::default()
            },
        );
        assert!(source_result.tests.is_empty());
        assert!(source_result.sources.is_empty());
        assert!(source_result.distances.is_empty());

        // Editing a test file itself still includes that test even with ChangedSymbols::None.
        let test_changes = ChangeSet {
            modified: vec![PathBuf::from("src/app.spec.ts")],
            ..Default::default()
        };
        let mut test_symbols = HashMap::new();
        test_symbols.insert(PathBuf::from("src/app.spec.ts"), ChangedSymbols::None);

        let test_result = finder.find_affected_with_options(
            &test_changes,
            &FindOptions {
                changed_symbols: test_symbols,
                ..Default::default()
            },
        );
        assert_eq!(test_result.tests, vec![PathBuf::from("src/app.spec.ts")]);
        assert_eq!(
            test_result.distances.get(Path::new("src/app.spec.ts")),
            Some(&0)
        );
    }

    #[test]
    fn test_symbol_level_fallback_all_affects_all_dependents() {
        let mut graph = DependencyGraph::new();
        let utils = graph.add_file(PathBuf::from("src/utils.ts"), false);
        let test_a = graph.add_file(PathBuf::from("src/testA.spec.ts"), true);
        let test_b = graph.add_file(PathBuf::from("src/testB.spec.ts"), true);

        graph.add_dependency_with_data(
            test_a,
            utils,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["helperA".into()]),
            },
        );
        graph.add_dependency_with_data(
            test_b,
            utils,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["helperB".into()]),
            },
        );

        let finder = AffectedTestFinder::new(&graph);
        let changes = ChangeSet {
            modified: vec![PathBuf::from("src/utils.ts")],
            ..Default::default()
        };
        let mut changed_symbols = HashMap::new();
        changed_symbols.insert(PathBuf::from("src/utils.ts"), ChangedSymbols::All);

        let result = finder.find_affected_with_options(
            &changes,
            &FindOptions {
                changed_symbols,
                ..Default::default()
            },
        );

        assert_eq!(
            result.tests,
            vec![
                PathBuf::from("src/testA.spec.ts"),
                PathBuf::from("src/testB.spec.ts"),
            ]
        );
        assert_eq!(result.sources, vec![PathBuf::from("src/utils.ts")]);
        assert_eq!(result.distances.get(Path::new("src/utils.ts")), Some(&0));
        assert_eq!(
            result.distances.get(Path::new("src/testA.spec.ts")),
            Some(&1)
        );
        assert_eq!(
            result.distances.get(Path::new("src/testB.spec.ts")),
            Some(&1)
        );
    }

    #[test]
    fn test_symbol_level_multi_seed_chain_shortest_distance_and_overrides() {
        let mut graph = DependencyGraph::new();
        let a = graph.add_file(PathBuf::from("src/a.ts"), false);
        let b = graph.add_file(PathBuf::from("src/b.ts"), false);
        let c = graph.add_file(PathBuf::from("src/c.spec.ts"), true);
        let d = graph.add_file(PathBuf::from("src/d.spec.ts"), true);
        let type_only_test = graph.add_file(PathBuf::from("src/types.spec.ts"), true);
        let extra_src = graph.add_file(PathBuf::from("src/extra.ts"), false);
        let extra_test = graph.add_file(PathBuf::from("src/extra.spec.ts"), true);

        // b imports helperA from a; c imports useB from b; d imports otherB from b.
        graph.add_dependency_with_data(
            b,
            a,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["helperA".into()]),
            },
        );
        graph.add_dependency_with_data(
            c,
            b,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["useB".into()]),
            },
        );
        graph.add_dependency_with_data(
            d,
            b,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["otherB".into()]),
            },
        );
        graph.add_dependency_with_data(
            type_only_test,
            a,
            EdgeData {
                kind: EdgeKind::TypeOnly,
                symbols: SymbolSet::Named(vec!["helperA".into()]),
            },
        );
        graph.add_dependency_with_data(
            extra_test,
            extra_src,
            EdgeData {
                kind: EdgeKind::Direct,
                symbols: SymbolSet::Named(vec!["unused".into()]),
            },
        );

        let finder = AffectedTestFinder::new(&graph);
        let changes = ChangeSet {
            modified: vec![
                PathBuf::from("src/a.ts"),
                PathBuf::from("src/b.ts"),
                PathBuf::from("src/extra.ts"),
            ],
            ..Default::default()
        };

        let mut changed_symbols = HashMap::new();
        changed_symbols.insert(
            PathBuf::from("src/a.ts"),
            ChangedSymbols::Named(HashSet::from(["helperA".to_string()])),
        );
        changed_symbols.insert(
            PathBuf::from("src/b.ts"),
            ChangedSymbols::Named(HashSet::from(["otherB".to_string()])),
        );
        changed_symbols.insert(PathBuf::from("src/extra.ts"), ChangedSymbols::None);

        let mut extra_affected_files = HashSet::new();
        extra_affected_files.insert(PathBuf::from("src/extra.ts"));

        let result = finder.find_affected_with_options(
            &changes,
            &FindOptions {
                ignore_type_only: true,
                extra_affected_files,
                changed_symbols,
                ..Default::default()
            },
        );

        // c is reached transitively via a(0) -> b(1) -> c(2) even though b's own edit only touched otherB.
        // d is reached directly from b(0) -> d(1) with shortest distance 1.
        // type_only_test is skipped due to ignore_type_only.
        // extra_test is reached because extra_src is in extra_affected_files (overrides ChangedSymbols::None).
        assert_eq!(
            result.tests,
            vec![
                PathBuf::from("src/c.spec.ts"),
                PathBuf::from("src/d.spec.ts"),
                PathBuf::from("src/extra.spec.ts"),
            ]
        );
        assert_eq!(result.distances.get(Path::new("src/a.ts")), Some(&0));
        assert_eq!(result.distances.get(Path::new("src/b.ts")), Some(&0));
        assert_eq!(result.distances.get(Path::new("src/d.spec.ts")), Some(&1));
        assert_eq!(result.distances.get(Path::new("src/c.spec.ts")), Some(&2));
        assert_eq!(
            result.distances.get(Path::new("src/extra.spec.ts")),
            Some(&1)
        );
        assert!(
            !result
                .distances
                .contains_key(Path::new("src/types.spec.ts"))
        );
    }

    #[test]
    fn test_compute_changed_symbols_with_git_repo() {
        use std::fs;
        use std::process::Command;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let run_git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .expect("failed to run git");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };

        run_git(&["init"]);
        run_git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test User"]);
        run_git(&["config", "commit.gpgsign", "false"]);

        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("utils.ts"),
            "export function helperA() { return 1; }\nexport function helperB() { return 2; }\n",
        )
        .unwrap();
        fs::write(src.join("comments.ts"), "export const x = 1;\n").unwrap();

        run_git(&["add", "."]);
        run_git(&["commit", "-m", "initial"]);

        // Modify only helperB in utils.ts, and only add a comment to comments.ts.
        fs::write(
            src.join("utils.ts"),
            "export function helperA() { return 1; }\nexport function helperB() { return 20; }\n",
        )
        .unwrap();
        fs::write(
            src.join("comments.ts"),
            "// comment only\nexport const x = 1;\n",
        )
        .unwrap();

        let git = GitChangeDetector::new(dir.path().to_path_buf()).unwrap();
        let changes = ChangeSet {
            modified: vec![
                PathBuf::from("./src/utils.ts"),
                PathBuf::from("src/comments.ts"),
                PathBuf::from("src/nonexistent.ts"),
            ],
            ..Default::default()
        };

        let result = compute_changed_symbols(dir.path(), &git, "main", &changes);

        assert_eq!(
            result.get(Path::new("src/utils.ts")),
            Some(&ChangedSymbols::Named(HashSet::from([
                "helperB".to_string()
            ])))
        );
        assert_eq!(
            result.get(Path::new("src/comments.ts")),
            Some(&ChangedSymbols::None)
        );
        assert!(!result.contains_key(Path::new("src/nonexistent.ts")));
    }
}
