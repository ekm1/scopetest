pub mod affected;
pub mod analytics;
pub mod barrel;
pub mod builder;
pub mod cache;
pub mod config;
pub mod coverage;
pub mod diagnostics;
pub mod frameworks;
pub mod frontend;
pub mod git;
pub mod graph;
pub mod invalidation;
pub mod output;
pub mod parser;
pub mod resolver;
pub mod shard;
pub mod symbol;
pub mod watch;
pub mod workspace;

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

pub use affected::{
    AffectedResult, AffectedTestFinder, DependencyPath, FindOptions, WhyResult,
    compute_changed_symbols,
};
pub use analytics::{
    BarrelImpactEntry, BlastRadiusEntry, GraphStats, compute_change_drivers, compute_graph_stats,
    export_dot, export_graph_json, export_mermaid, export_why_mermaid, format_impact_markdown,
    format_stats_text,
};
pub use barrel::{
    BarrelAnalyzer, BarrelInfo, BarrelRewriter, BarrelViolation, ExportSource, ImportRewrite,
    RewriteResult,
};
pub use builder::{BuildError, GraphBuilder, IncrementalUpdate};
pub use config::Config;
pub use coverage::{CoverageError, load_coverage_edges, merge_coverage_into_graph};
pub use diagnostics::{
    DoctorReport, FileInspection, VerifyReport, inspect_file, parse_baseline_tests,
    parse_baseline_tests_strict, run_doctor, verify_against_baseline,
};
pub use frameworks::{
    apply_framework_edges, apply_framework_edges_for_parsed, apply_framework_edges_incremental,
    extract_sfc_scripts, is_sfc_file, sfc_uses_typescript,
};
pub use frontend::{FrontendRegistry, JsTsFrontend, LanguageFrontend};
pub use graph::{
    DependencyGraph, EdgeData, EdgeKind, FileId, FileNode, GraphError, NodeKind, SymbolSet,
};
pub use invalidation::{InvalidationResult, evaluate_invalidation};
pub use parser::{FileExports, ImportInfo, ImportType, ParsedFile};
pub use resolver::{PathResolver, ResolveOutcome};
pub use shard::{ShardSpec, TestOrder, TimingData, order_tests, shard_tests};
pub use symbol::{ChangedSymbols, diff_exported_symbols};
pub use watch::{WatchCycleResult, WatchOptions, is_watch_relevant_path, process_watch_batch};
pub use workspace::{
    RunnerGroup, WorkspacePackage, discover_workspaces, group_tests_by_runner,
    map_affected_packages, relativize_test_for_runner, try_group_tests_by_runner,
};
