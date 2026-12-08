pub mod affected;
pub mod barrel;
pub mod builder;
pub mod cache;
pub mod config;
pub mod diagnostics;
pub mod frameworks;
pub mod git;
pub mod graph;
pub mod invalidation;
pub mod output;
pub mod parser;
pub mod resolver;
pub mod symbol;

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

pub use affected::{AffectedResult, AffectedTestFinder, DependencyPath, FindOptions, WhyResult};
pub use barrel::{
    BarrelAnalyzer, BarrelInfo, BarrelRewriter, BarrelViolation, ExportSource, ImportRewrite,
    RewriteResult,
};
pub use builder::{BuildError, GraphBuilder, IncrementalUpdate};
pub use config::Config;
pub use diagnostics::{
    DoctorReport, FileInspection, VerifyReport, inspect_file, parse_baseline_tests, run_doctor,
    verify_against_baseline,
};
pub use frameworks::{
    apply_framework_edges, extract_sfc_scripts, is_sfc_file, sfc_uses_typescript,
};
pub use graph::{
    DependencyGraph, EdgeData, EdgeKind, FileId, FileNode, GraphError, NodeKind, SymbolSet,
};
pub use invalidation::{InvalidationResult, evaluate_invalidation};
pub use parser::{FileExports, ImportInfo, ImportType, ParsedFile};
pub use resolver::{PathResolver, ResolveOutcome};
pub use symbol::{ChangedSymbols, diff_exported_symbols};
