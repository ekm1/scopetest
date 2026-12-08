use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};

use crate::git::ChangeSet;
use crate::graph::{DependencyGraph, EdgeKind, FileId, NodeKind};

const MAX_WHY_PATHS: usize = 25;
const MAX_WHY_DEPTH: usize = 32;
const MAX_WHY_QUEUE_POPS: usize = 10_000;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FindOptions {
    pub ignore_type_only: bool,
    pub extra_affected_files: HashSet<PathBuf>,
    pub trigger_reason: Option<String>,
    pub run_all: bool,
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

        let affected_map = self
            .graph
            .get_transitive_dependents_filtered(&seed_ids, options.ignore_type_only);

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
}

fn is_in_node_modules(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(part) if part == "node_modules"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeData, FileNode, SymbolSet};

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
}
