use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::{ImportDeclarationSpecifier, ModuleExportName, Statement, StringLiteral};
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde::{Deserialize, Serialize};

use crate::barrel::BarrelAnalyzer;
use crate::config::Config;
use crate::graph::DependencyGraph;
use crate::resolver::{PathResolver, ResolveOutcome};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRewrite {
    pub original_import: String,
    pub rewritten_imports: Vec<String>,
    pub barrel_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewriteResult {
    pub file_path: PathBuf,
    pub original: String,
    pub rewritten: String,
    pub changes: Vec<ImportRewrite>,
}

impl RewriteResult {
    pub fn has_changes(&self) -> bool {
        !self.changes.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarrelViolation {
    pub barrel_path: PathBuf,
    pub reexport_count: usize,
    pub importer_count: usize,
    pub max_fanout: usize,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct BarrelRewriter;

#[derive(Debug, Clone)]
struct NamedSpec {
    imported: String,
    local: String,
    is_type: bool,
}

#[derive(Debug, Clone)]
struct DefaultSpec {
    local: String,
    is_type: bool,
}

#[derive(Debug, Clone)]
struct NamespaceSpec {
    local: String,
    is_type: bool,
}

#[derive(Debug, Default)]
struct TargetImportGroup {
    defaults: Vec<DefaultSpec>,
    named: Vec<NamedSpec>,
    namespaces: Vec<NamespaceSpec>,
}

struct PlannedEdit {
    start: usize,
    end: usize,
    replacement: String,
    rewrite: ImportRewrite,
}

impl BarrelRewriter {
    pub fn rewrite_file(
        file_path: &Path,
        source: &str,
        root: &Path,
        resolver: &PathResolver,
        analyzer: &mut BarrelAnalyzer,
    ) -> RewriteResult {
        let unchanged = || RewriteResult {
            file_path: file_path.to_path_buf(),
            original: source.to_string(),
            rewritten: source.to_string(),
            changes: Vec::new(),
        };

        let allocator = Allocator::default();
        let mut source_type = SourceType::from_path(file_path).unwrap_or_default();
        if matches!(
            file_path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("js" | "mjs" | "cjs")
        ) {
            source_type = source_type.with_jsx(true);
        }

        let parse_result = Parser::new(&allocator, source, source_type).parse();
        if parse_result.fatal_error {
            return unchanged();
        }

        let abs_file_path = if file_path.is_absolute() {
            file_path.to_path_buf()
        } else {
            root.join(file_path)
        };
        let file_rel = DependencyGraph::normalize_rel_path(&resolver.to_relative(&abs_file_path));
        let line_ending = if source.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };

        let mut edits: Vec<PlannedEdit> = Vec::new();

        for stmt in &parse_result.program.body {
            let Statement::ImportDeclaration(decl) = stmt else {
                continue;
            };

            let Some(specifiers) = &decl.specifiers else {
                continue;
            };
            if specifiers.is_empty() || decl.with_clause.is_some() || decl.phase.is_some() {
                continue;
            }
            if specifiers
                .iter()
                .any(|s| matches!(s, ImportDeclarationSpecifier::ImportNamespaceSpecifier(_)))
            {
                continue;
            }

            let raw_specifier = string_lit_to_string(&decl.source);
            let ResolveOutcome::Internal(target_rel) =
                resolver.resolve_outcome(&abs_file_path, &raw_specifier)
            else {
                continue;
            };
            let target_rel_norm = DependencyGraph::normalize_rel_path(&target_rel);

            if !analyzer.check_and_cache_barrel(&target_rel) {
                continue;
            }
            let Some(barrel_info) = analyzer.get_barrel_info(&target_rel) else {
                continue;
            };
            if barrel_info.has_side_effects {
                continue;
            }

            let decl_start = decl.span.start as usize;
            let decl_end = decl.span.end as usize;
            if decl_start > decl_end || decl_end > source.len() {
                continue;
            }

            let original_text = &source[decl_start..decl_end];
            let quote = detect_quote_style(source, decl.source.span.start, decl.source.span.end);
            let semicolon = if original_text.trim_end().ends_with(';') {
                ";"
            } else {
                ""
            };
            let indent = line_indentation(source, decl_start);

            let is_decl_type_only = decl.import_kind.is_type();

            let mut lookup_names: Vec<String> = Vec::new();
            for spec in specifiers {
                match spec {
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        let name = module_export_name_to_string(&s.imported);
                        if !lookup_names.contains(&name) {
                            lookup_names.push(name);
                        }
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {
                        if !lookup_names.iter().any(|n| n == "default") {
                            lookup_names.push("default".to_string());
                        }
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {}
                }
            }

            let resolved_sources =
                analyzer.resolve_barrel_imports_with_sources(&target_rel, &lookup_names);

            let mut moved_groups: BTreeMap<String, TargetImportGroup> = BTreeMap::new();
            let mut remaining = TargetImportGroup::default();
            let mut moved_count = 0usize;

            for spec in specifiers {
                match spec {
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        let imported_name = module_export_name_to_string(&s.imported);
                        let local_name = s.local.name.to_string();
                        let is_type = is_decl_type_only || s.import_kind.is_type();

                        if let Some(export_source) = resolved_sources.get(&imported_name) {
                            let leaf_norm =
                                DependencyGraph::normalize_rel_path(&export_source.source_path);
                            if leaf_norm != target_rel_norm {
                                let rel_import = compute_relative_import(
                                    &file_rel,
                                    &leaf_norm,
                                    &raw_specifier,
                                    &abs_file_path,
                                    resolver,
                                );
                                let group = moved_groups.entry(rel_import).or_default();
                                if export_source.is_namespace {
                                    group.namespaces.push(NamespaceSpec {
                                        local: local_name,
                                        is_type,
                                    });
                                } else {
                                    let target_export_name = export_source
                                        .original_name
                                        .as_deref()
                                        .unwrap_or(&imported_name);
                                    if target_export_name == "default" {
                                        group.defaults.push(DefaultSpec {
                                            local: local_name,
                                            is_type,
                                        });
                                    } else {
                                        group.named.push(NamedSpec {
                                            imported: target_export_name.to_string(),
                                            local: local_name,
                                            is_type,
                                        });
                                    }
                                }
                                moved_count += 1;
                                continue;
                            }
                        }

                        remaining.named.push(NamedSpec {
                            imported: imported_name,
                            local: local_name,
                            is_type,
                        });
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                        let local_name = s.local.name.to_string();
                        let is_type = is_decl_type_only;

                        if let Some(export_source) = resolved_sources.get("default") {
                            let leaf_norm =
                                DependencyGraph::normalize_rel_path(&export_source.source_path);
                            if leaf_norm != target_rel_norm {
                                let rel_import = compute_relative_import(
                                    &file_rel,
                                    &leaf_norm,
                                    &raw_specifier,
                                    &abs_file_path,
                                    resolver,
                                );
                                let group = moved_groups.entry(rel_import).or_default();
                                if export_source.is_namespace {
                                    group.namespaces.push(NamespaceSpec {
                                        local: local_name,
                                        is_type,
                                    });
                                } else {
                                    match export_source.original_name.as_deref() {
                                        None | Some("default") => {
                                            group.defaults.push(DefaultSpec {
                                                local: local_name,
                                                is_type,
                                            });
                                        }
                                        Some(orig) => {
                                            group.named.push(NamedSpec {
                                                imported: orig.to_string(),
                                                local: local_name,
                                                is_type,
                                            });
                                        }
                                    }
                                }
                                moved_count += 1;
                                continue;
                            }
                        }

                        remaining.defaults.push(DefaultSpec {
                            local: local_name,
                            is_type,
                        });
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {}
                }
            }

            if moved_count == 0 {
                continue;
            }

            let mut rewritten_imports: Vec<String> = Vec::new();
            for (module_specifier, group) in &moved_groups {
                rewritten_imports.extend(format_import_group(
                    group,
                    module_specifier,
                    quote,
                    semicolon,
                ));
            }
            if !remaining.defaults.is_empty()
                || !remaining.named.is_empty()
                || !remaining.namespaces.is_empty()
            {
                rewritten_imports.extend(format_import_group(
                    &remaining,
                    &raw_specifier,
                    quote,
                    semicolon,
                ));
            }

            let joiner = format!("{line_ending}{indent}");
            let replacement = rewritten_imports.join(&joiner);

            edits.push(PlannedEdit {
                start: decl_start,
                end: decl_end,
                replacement,
                rewrite: ImportRewrite {
                    original_import: original_text.to_string(),
                    rewritten_imports,
                    barrel_path: target_rel_norm,
                },
            });
        }

        if edits.is_empty() {
            return unchanged();
        }

        edits.sort_by_key(|edit| edit.start);
        let changes: Vec<ImportRewrite> = edits.iter().map(|edit| edit.rewrite.clone()).collect();

        // Apply span replacements from back-to-front so byte offsets never shift.
        edits.sort_by_key(|edit| std::cmp::Reverse(edit.start));
        let mut rewritten = source.to_string();
        for edit in edits {
            rewritten.replace_range(edit.start..edit.end, &edit.replacement);
        }

        RewriteResult {
            file_path: file_path.to_path_buf(),
            original: source.to_string(),
            rewritten,
            changes,
        }
    }

    pub fn check_barrels(
        root: &Path,
        config: &Config,
        graph: &DependencyGraph,
        resolver: &PathResolver,
        analyzer: &mut BarrelAnalyzer,
        max_fanout: usize,
    ) -> Vec<BarrelViolation> {
        let mut violations = Vec::new();
        let mut seen = HashSet::new();

        for raw_barrel in analyzer.find_barrels(root) {
            let barrel_rel =
                DependencyGraph::normalize_rel_path(&resolver.to_relative(&raw_barrel));
            if !seen.insert(barrel_rel.clone()) {
                continue;
            }
            if config.should_ignore(&barrel_rel) {
                continue;
            }

            let Some(info) = analyzer.get_barrel_info(&barrel_rel) else {
                continue;
            };

            let reexport_count = info
                .exports
                .values()
                .filter(|s| DependencyGraph::normalize_rel_path(&s.source_path) != barrel_rel)
                .count();

            if reexport_count <= max_fanout {
                continue;
            }

            let mut importers: HashSet<PathBuf> = HashSet::new();
            if let Some(barrel_imps) = graph.get_barrel_importers(&barrel_rel) {
                for imp in barrel_imps {
                    importers.insert(DependencyGraph::normalize_rel_path(imp));
                }
            }
            if let Some(barrel_id) = graph.get_file_id_relative(root, &barrel_rel) {
                for dep_id in graph.get_dependents(barrel_id) {
                    if let Some(dep_path) = graph.get_file_path(dep_id) {
                        importers.insert(DependencyGraph::normalize_rel_path(dep_path));
                    }
                }
            }

            violations.push(BarrelViolation {
                barrel_path: barrel_rel,
                reexport_count,
                importer_count: importers.len(),
                max_fanout,
            });
        }

        violations.sort_by(|a, b| {
            b.reexport_count
                .cmp(&a.reexport_count)
                .then_with(|| a.barrel_path.cmp(&b.barrel_path))
        });

        violations
    }
}

fn format_import_group(
    group: &TargetImportGroup,
    module_specifier: &str,
    quote: char,
    semicolon: &str,
) -> Vec<String> {
    let mut lines = Vec::new();

    let value_defaults: Vec<&str> = group
        .defaults
        .iter()
        .filter(|d| !d.is_type)
        .map(|d| d.local.as_str())
        .collect();
    let type_defaults: Vec<&str> = group
        .defaults
        .iter()
        .filter(|d| d.is_type)
        .map(|d| d.local.as_str())
        .collect();

    let has_value_named = group.named.iter().any(|n| !n.is_type);

    if !value_defaults.is_empty() {
        let first_def = value_defaults[0];
        if !group.named.is_empty() {
            let formatted_named: Vec<String> = group
                .named
                .iter()
                .map(|n| format_named_specifier(&n.imported, &n.local, n.is_type, quote))
                .collect();
            lines.push(format!(
                "import {first_def}, {{ {} }} from {quote}{module_specifier}{quote}{semicolon}",
                formatted_named.join(", ")
            ));
        } else {
            lines.push(format!(
                "import {first_def} from {quote}{module_specifier}{quote}{semicolon}"
            ));
        }

        for extra_def in &value_defaults[1..] {
            lines.push(format!(
                "import {extra_def} from {quote}{module_specifier}{quote}{semicolon}"
            ));
        }

        for type_def in &type_defaults {
            lines.push(format!(
                "import type {type_def} from {quote}{module_specifier}{quote}{semicolon}"
            ));
        }
    } else if has_value_named {
        let formatted_named: Vec<String> = group
            .named
            .iter()
            .map(|n| format_named_specifier(&n.imported, &n.local, n.is_type, quote))
            .collect();
        lines.push(format!(
            "import {{ {} }} from {quote}{module_specifier}{quote}{semicolon}",
            formatted_named.join(", ")
        ));

        for type_def in &type_defaults {
            lines.push(format!(
                "import type {type_def} from {quote}{module_specifier}{quote}{semicolon}"
            ));
        }
    } else {
        for type_def in &type_defaults {
            lines.push(format!(
                "import type {type_def} from {quote}{module_specifier}{quote}{semicolon}"
            ));
        }
        if !group.named.is_empty() {
            let formatted_named: Vec<String> = group
                .named
                .iter()
                .map(|n| format_named_specifier(&n.imported, &n.local, false, quote))
                .collect();
            lines.push(format!(
                "import type {{ {} }} from {quote}{module_specifier}{quote}{semicolon}",
                formatted_named.join(", ")
            ));
        }
    }

    for ns in &group.namespaces {
        if ns.is_type {
            lines.push(format!(
                "import type * as {} from {quote}{module_specifier}{quote}{semicolon}",
                ns.local
            ));
        } else {
            lines.push(format!(
                "import * as {} from {quote}{module_specifier}{quote}{semicolon}",
                ns.local
            ));
        }
    }

    lines
}

fn format_named_specifier(
    imported: &str,
    local: &str,
    is_inline_type: bool,
    quote: char,
) -> String {
    let type_prefix = if is_inline_type { "type " } else { "" };
    if is_valid_js_identifier(imported) {
        if imported == local {
            format!("{type_prefix}{imported}")
        } else {
            format!("{type_prefix}{imported} as {local}")
        }
    } else {
        format!("{type_prefix}{quote}{imported}{quote} as {local}")
    }
}

fn is_valid_js_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let valid_start =
        !first.is_ascii() || first.is_ascii_alphabetic() || first == '_' || first == '$';
    if !valid_start {
        return false;
    }
    chars.all(|c| !c.is_ascii() || c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportExtensionStyle {
    Strip,
    JsRuntime,
    PreserveTs,
}

fn compute_relative_import(
    file_rel: &Path,
    leaf_rel: &Path,
    raw_specifier: &str,
    abs_file_path: &Path,
    resolver: &PathResolver,
) -> String {
    let from_dir = file_rel.parent().unwrap_or_else(|| Path::new(""));
    let from_parts = normal_path_components(from_dir);
    let to_parts = normal_path_components(leaf_rel);

    let common_len = from_parts
        .iter()
        .zip(to_parts.iter())
        .take_while(|(a, b)| a == b)
        .count();

    let up_count = from_parts.len().saturating_sub(common_len);
    let mut tail: Vec<String> = to_parts[common_len..].to_vec();

    match detect_import_extension_style(raw_specifier) {
        ImportExtensionStyle::JsRuntime => {
            if let Some(last) = tail.last_mut() {
                *last = map_to_js_runtime_extension(last);
            }
            build_relative_specifier(up_count, &tail)
        }
        ImportExtensionStyle::PreserveTs => build_relative_specifier(up_count, &tail),
        ImportExtensionStyle::Strip => {
            if let Some(last) = tail.last_mut() {
                *last = strip_js_ts_extension(last).to_string();
            }

            let full_specifier = build_relative_specifier(up_count, &tail);

            if tail.len() > 1 && tail.last().is_some_and(|seg| seg == "index") {
                let shortened_tail = &tail[..tail.len() - 1];
                let shortened_specifier = build_relative_specifier(up_count, shortened_tail);

                // Only strip trailing `/index` when it does not collide with a sibling file of the same stem.
                let collides = matches!(
                    resolver.resolve_outcome(abs_file_path, &shortened_specifier),
                    ResolveOutcome::Internal(resolved)
                        if DependencyGraph::normalize_rel_path(&resolved) != leaf_rel
                );
                if !collides {
                    return shortened_specifier;
                }
            }

            full_specifier
        }
    }
}

fn strip_query_and_hash(specifier: &str) -> &str {
    // Preserve leading '#' for Node.js subpath imports (e.g., `#components/index.js`).
    let search_start = usize::from(specifier.starts_with('#'));
    match specifier[search_start..].find(['?', '#']) {
        Some(offset) => &specifier[..search_start + offset],
        None => specifier,
    }
}

fn detect_import_extension_style(raw_specifier: &str) -> ImportExtensionStyle {
    let cleaned = strip_query_and_hash(raw_specifier);
    let last_segment = cleaned.rsplit('/').next().unwrap_or(cleaned);
    let lower = last_segment.to_ascii_lowercase();

    const JS_EXTS: &[&str] = &[".js", ".jsx", ".mjs", ".cjs"];
    if JS_EXTS
        .iter()
        .any(|ext| lower.ends_with(ext) && last_segment.len() > ext.len())
    {
        return ImportExtensionStyle::JsRuntime;
    }

    const TS_EXTS: &[&str] = &[".d.ts", ".d.mts", ".d.cts", ".ts", ".tsx", ".mts", ".cts"];
    if TS_EXTS
        .iter()
        .any(|ext| lower.ends_with(ext) && last_segment.len() > ext.len())
    {
        return ImportExtensionStyle::PreserveTs;
    }

    ImportExtensionStyle::Strip
}

fn map_to_js_runtime_extension(filename: &str) -> String {
    const MAPPINGS: &[(&str, &str)] = &[
        (".d.mts", ".mjs"),
        (".d.cts", ".cjs"),
        (".d.ts", ".js"),
        (".mts", ".mjs"),
        (".mjs", ".mjs"),
        (".cts", ".cjs"),
        (".cjs", ".cjs"),
        (".tsx", ".js"),
        (".ts", ".js"),
        (".jsx", ".js"),
        (".js", ".js"),
    ];

    let lower = filename.to_ascii_lowercase();
    for (src_ext, dst_ext) in MAPPINGS {
        if lower.ends_with(src_ext) && filename.len() > src_ext.len() {
            let stem = &filename[..filename.len() - src_ext.len()];
            return format!("{stem}{dst_ext}");
        }
    }
    filename.to_string()
}

fn build_relative_specifier(up_count: usize, tail: &[String]) -> String {
    let mut segments: Vec<&str> = Vec::with_capacity(up_count + tail.len());
    segments.extend(std::iter::repeat_n("..", up_count));
    for part in tail {
        segments.push(part.as_str());
    }

    let joined = segments.join("/");
    if up_count == 0 {
        format!("./{joined}")
    } else {
        joined
    }
}

fn normal_path_components(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

fn strip_js_ts_extension(filename: &str) -> &str {
    const EXTENSIONS: &[&str] = &[
        ".d.ts", ".d.mts", ".d.cts", ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs",
    ];

    let lower = filename.to_ascii_lowercase();
    for ext in EXTENSIONS {
        if lower.ends_with(ext) && filename.len() > ext.len() {
            return &filename[..filename.len() - ext.len()];
        }
    }
    filename
}

fn detect_quote_style(source: &str, start: u32, end: u32) -> char {
    source
        .get(start as usize..end as usize)
        .and_then(|raw| raw.bytes().next())
        .filter(|&b| b == b'\'' || b == b'"')
        .map_or('\'', char::from)
}

fn line_indentation(source: &str, offset: usize) -> &str {
    let prefix = &source[..offset];
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let leading = &source[line_start..offset];
    if leading.bytes().all(|b| b == b' ' || b == b'\t') {
        leading
    } else {
        ""
    }
}

fn string_lit_to_string(lit: &StringLiteral<'_>) -> String {
    lit.value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| lit.value.display().to_string())
}

fn module_export_name_to_string(name: &ModuleExportName<'_>) -> String {
    match name {
        ModuleExportName::IdentifierName(id) => id.name.to_string(),
        ModuleExportName::IdentifierReference(id) => id.name.to_string(),
        ModuleExportName::StringLiteral(lit) => string_lit_to_string(lit),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use tempfile::TempDir;

    use crate::builder::GraphBuilder;

    fn write_file(root: &Path, rel: &str, content: &str) {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
    }

    fn setup_resolver_and_analyzer(root: &Path) -> (Arc<PathResolver>, BarrelAnalyzer) {
        let resolver = Arc::new(PathResolver::new(root.to_path_buf()));
        let config = Config::default();
        let analyzer =
            BarrelAnalyzer::with_resolver(Arc::clone(&resolver), config.barrel_filenames);
        (resolver, analyzer)
    }

    #[test]
    fn test_rewrite_single_barrel_into_multiple_direct_imports_and_styles() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "src/components/Button.tsx",
            "export const Button = () => null;\n",
        );
        write_file(
            root,
            "src/components/Input.tsx",
            "export const Input = () => null;\n",
        );
        write_file(
            root,
            "src/components/index.ts",
            "export { Button } from './Button';\nexport { Input } from './Input';\n",
        );

        let (resolver, mut analyzer) = setup_resolver_and_analyzer(root);

        // Single quotes with semicolons + indentation
        let single_src =
            "  import { Input, Button } from './components';\nconst x = [Button, Input];\n";
        let result = BarrelRewriter::rewrite_file(
            Path::new("src/App.tsx"),
            single_src,
            root,
            &resolver,
            &mut analyzer,
        );

        assert!(result.has_changes());
        assert_eq!(result.changes.len(), 1);
        assert_eq!(
            result.changes[0].barrel_path,
            PathBuf::from("src/components/index.ts")
        );
        assert_eq!(
            result.changes[0].original_import,
            "import { Input, Button } from './components';"
        );
        assert_eq!(
            result.changes[0].rewritten_imports,
            vec![
                "import { Button } from './components/Button';",
                "import { Input } from './components/Input';",
            ]
        );
        assert_eq!(
            result.rewritten,
            "  import { Button } from './components/Button';\n  import { Input } from './components/Input';\nconst x = [Button, Input];\n"
        );

        // Double quotes without semicolons
        let double_src = "import { Button, Input } from \"./components\"\nconst y = Button\n";
        let result_double = BarrelRewriter::rewrite_file(
            Path::new("src/App.tsx"),
            double_src,
            root,
            &resolver,
            &mut analyzer,
        );
        assert!(result_double.has_changes());
        assert_eq!(
            result_double.rewritten,
            "import { Button } from \"./components/Button\"\nimport { Input } from \"./components/Input\"\nconst y = Button\n"
        );
    }

    #[test]
    fn test_rewrite_preserves_aliases_and_barrel_renames() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "src/components/Button.tsx",
            "export const InternalBtn = () => null;\n",
        );
        write_file(
            root,
            "src/components/Input.tsx",
            "export const Input = () => null;\n",
        );
        write_file(
            root,
            "src/components/index.ts",
            "export { InternalBtn as Button } from './Button';\nexport { Input } from './Input';\n",
        );

        let (resolver, mut analyzer) = setup_resolver_and_analyzer(root);

        let source = "import { Button as Btn, Input as TextInput } from './components';\n";
        let result = BarrelRewriter::rewrite_file(
            Path::new("src/App.tsx"),
            source,
            root,
            &resolver,
            &mut analyzer,
        );

        assert!(result.has_changes());
        assert_eq!(
            result.rewritten,
            "import { InternalBtn as Btn } from './components/Button';\nimport { Input as TextInput } from './components/Input';\n"
        );

        // When consumer aliases back to the target's original name, avoid redundant `X as X`.
        let same_name_src = "import { Button as InternalBtn } from './components';\n";
        let same_result = BarrelRewriter::rewrite_file(
            Path::new("src/App.tsx"),
            same_name_src,
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(
            same_result.rewritten,
            "import { InternalBtn } from './components/Button';\n"
        );
    }

    #[test]
    fn test_rewrite_preserves_type_imports_and_inline_type() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "src/components/Button.tsx",
            "export interface Props { label: string }\nexport const Button = () => null;\n",
        );
        write_file(
            root,
            "src/components/types.ts",
            "export type Theme = 'light' | 'dark';\n",
        );
        write_file(
            root,
            "src/components/index.ts",
            "export { Button } from './Button';\nexport type { Props } from './Button';\nexport type { Theme } from './types';\n",
        );

        let (resolver, mut analyzer) = setup_resolver_and_analyzer(root);

        // Pure statement-level `import type`
        let type_stmt_src = "import type { Props } from './components';\n";
        let res1 = BarrelRewriter::rewrite_file(
            Path::new("src/App.tsx"),
            type_stmt_src,
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(
            res1.rewritten,
            "import type { Props } from './components/Button';\n"
        );

        // Inline `type` with value from the SAME leaf file
        let inline_same_src = "import { type Props, Button } from './components';\n";
        let res2 = BarrelRewriter::rewrite_file(
            Path::new("src/App.tsx"),
            inline_same_src,
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(
            res2.rewritten,
            "import { type Props, Button } from './components/Button';\n"
        );

        // Inline `type` with value from DIFFERENT leaf files
        let inline_split_src = "import { type Theme, Button } from './components';\n";
        let res3 = BarrelRewriter::rewrite_file(
            Path::new("src/App.tsx"),
            inline_split_src,
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(
            res3.rewritten,
            "import { Button } from './components/Button';\nimport type { Theme } from './components/types';\n"
        );
    }

    #[test]
    fn test_rewrite_preserves_default_reexports() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "src/components/Card.tsx",
            "export default function Card() { return null; }\nexport const CardHeader = () => null;\n",
        );
        write_file(
            root,
            "src/components/Panel.tsx",
            "export const Panel = () => null;\n",
        );
        write_file(
            root,
            "src/components/index.ts",
            "export { default as Card, CardHeader } from './Card';\nexport { default } from './Card';\n",
        );
        write_file(
            root,
            "src/panel/index.ts",
            "export { Panel as default } from '../components/Panel';\n",
        );

        let (resolver, mut analyzer) = setup_resolver_and_analyzer(root);

        // Named import of default re-export -> default import
        let src1 = "import { Card } from './components';\n";
        let res1 = BarrelRewriter::rewrite_file(
            Path::new("src/App.tsx"),
            src1,
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(res1.rewritten, "import Card from './components/Card';\n");

        // Aliased named import of default re-export + sibling named export from same file
        let src2 = "import { Card as MyCard, CardHeader } from './components';\n";
        let res2 = BarrelRewriter::rewrite_file(
            Path::new("src/App.tsx"),
            src2,
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(
            res2.rewritten,
            "import MyCard, { CardHeader } from './components/Card';\n"
        );

        // Default import of `export { default } from './Card'`
        let src3 = "import DefaultCard from './components';\n";
        let res3 = BarrelRewriter::rewrite_file(
            Path::new("src/App.tsx"),
            src3,
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(
            res3.rewritten,
            "import DefaultCard from './components/Card';\n"
        );

        // Default import of `export { Panel as default } from '../components/Panel'` -> named import
        let src4 = "import MyPanel from './panel';\n";
        let res4 = BarrelRewriter::rewrite_file(
            Path::new("src/App.tsx"),
            src4,
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(
            res4.rewritten,
            "import { Panel as MyPanel } from './components/Panel';\n"
        );
    }

    #[test]
    fn test_leaves_namespace_non_barrel_and_side_effectful_barrels_untouched() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "src/components/Button.tsx",
            "export const Button = () => null;\n",
        );
        write_file(
            root,
            "src/components/index.ts",
            "export { Button } from './Button';\n",
        );
        write_file(root, "src/utils.ts", "export const helper = () => 1;\n");
        write_file(
            root,
            "src/side-effect/Widget.tsx",
            "export const Widget = () => null;\n",
        );
        write_file(
            root,
            "src/side-effect/index.ts",
            "console.log('side effect');\nexport { Widget } from './Widget';\n",
        );
        write_file(root, "src/side-effect-import/polyfill.ts", "export {};\n");
        write_file(
            root,
            "src/side-effect-import/index.ts",
            "import './polyfill';\nexport { Widget } from '../side-effect/Widget';\n",
        );

        let (resolver, mut analyzer) = setup_resolver_and_analyzer(root);

        let source = "\
import * as UI from './components';
import './components';
import { helper } from './utils';
import { Widget } from './side-effect';
import { Widget as W2 } from './side-effect-import';
";
        let result = BarrelRewriter::rewrite_file(
            Path::new("src/App.tsx"),
            source,
            root,
            &resolver,
            &mut analyzer,
        );

        assert!(!result.has_changes());
        assert_eq!(result.rewritten, source);
    }

    #[test]
    fn test_partial_resolution_keeps_local_barrel_exports_and_is_idempotent() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "src/components/Button.tsx",
            "export const Button = () => null;\nexport interface ButtonProps { id: string }\n",
        );
        write_file(
            root,
            "src/components/Card/index.ts",
            "export default function Card() { return null; }\n",
        );
        write_file(
            root,
            "src/components/index.ts",
            "\
export { Button } from './Button';
export type { ButtonProps } from './Button';
export { default as Card } from './Card';
export const VERSION = '1.0.0';
",
        );

        let (resolver, mut analyzer) = setup_resolver_and_analyzer(root);

        let source = "\
import { Button, type ButtonProps, Card, VERSION } from '../components';
import { VERSION as V } from '../components';
export const app = [Button, Card, VERSION, V];
";
        let first = BarrelRewriter::rewrite_file(
            Path::new("src/pages/Home.tsx"),
            source,
            root,
            &resolver,
            &mut analyzer,
        );

        assert!(first.has_changes());
        assert_eq!(first.changes.len(), 1);
        assert_eq!(
            first.rewritten,
            "\
import { Button, type ButtonProps } from '../components/Button';
import Card from '../components/Card';
import { VERSION } from '../components';
import { VERSION as V } from '../components';
export const app = [Button, Card, VERSION, V];
"
        );

        // Idempotency: running a second time on `first.rewritten` produces 0 changes!
        let second = BarrelRewriter::rewrite_file(
            Path::new("src/pages/Home.tsx"),
            &first.rewritten,
            root,
            &resolver,
            &mut analyzer,
        );
        assert!(!second.has_changes());
        assert_eq!(second.rewritten, first.rewritten);
    }

    #[test]
    fn test_check_barrels_flags_violations_and_passes_within_limit() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(root, "src/big/a.ts", "export const A = 1;\n");
        write_file(root, "src/big/b.ts", "export const B = 2;\n");
        write_file(root, "src/big/c.ts", "export const C = 3;\n");
        write_file(root, "src/big/d.ts", "export const D = 4;\n");
        write_file(
            root,
            "src/big/index.ts",
            "\
export { A } from './a';
export { B } from './b';
export { C } from './c';
export { D } from './d';
export const Local = 0;
",
        );

        write_file(root, "src/medium/x.ts", "export const X = 1;\n");
        write_file(root, "src/medium/y.ts", "export const Y = 2;\n");
        write_file(root, "src/medium/z.ts", "export const Z = 3;\n");
        write_file(
            root,
            "src/medium/index.ts",
            "export { X } from './x';\nexport { Y } from './y';\nexport { Z } from './z';\n",
        );

        write_file(root, "src/small/s.ts", "export const S = 1;\n");
        write_file(root, "src/small/index.ts", "export { S } from './s';\n");

        // Ignored directory barrel should not be reported.
        write_file(root, "dist/a.js", "export const A = 1;\n");
        write_file(root, "dist/b.js", "export const B = 2;\n");
        write_file(root, "dist/c.js", "export const C = 3;\n");
        write_file(
            root,
            "dist/index.js",
            "export { A } from './a';\nexport { B } from './b';\nexport { C } from './c';\n",
        );

        // Two distinct importers of `src/big/index.ts`: one named (barrel-expanded) and one namespace (direct dependent).
        write_file(
            root,
            "src/consumer1.ts",
            "import { A } from './big';\nexport const v1 = A;\n",
        );
        write_file(
            root,
            "src/consumer2.ts",
            "import * as Big from './big';\nexport const v2 = Big;\n",
        );
        write_file(
            root,
            "src/consumer3.ts",
            "import { X } from './medium';\nexport const v3 = X;\n",
        );

        let config = Config::default();
        let builder = GraphBuilder::new(root.to_path_buf(), config.clone());
        let graph = builder.build().unwrap();
        let resolver = builder.resolver();
        let mut analyzer =
            BarrelAnalyzer::with_resolver(Arc::clone(resolver), config.barrel_filenames.clone());

        let violations =
            BarrelRewriter::check_barrels(root, &config, &graph, resolver, &mut analyzer, 2);

        assert_eq!(violations.len(), 2);
        // Sorted by reexport_count desc, then barrel_path asc
        assert_eq!(violations[0].barrel_path, PathBuf::from("src/big/index.ts"));
        assert_eq!(violations[0].reexport_count, 4);
        assert_eq!(violations[0].importer_count, 2);
        assert_eq!(violations[0].max_fanout, 2);

        assert_eq!(
            violations[1].barrel_path,
            PathBuf::from("src/medium/index.ts")
        );
        assert_eq!(violations[1].reexport_count, 3);
        assert_eq!(violations[1].importer_count, 1);
        assert_eq!(violations[1].max_fanout, 2);

        // Within limit passes cleanly
        let ok_violations =
            BarrelRewriter::check_barrels(root, &config, &graph, resolver, &mut analyzer, 4);
        assert!(ok_violations.is_empty());
    }

    #[test]
    fn test_rewrite_namespace_reexports_to_valid_namespace_imports() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(root, "src/a.ts", "export const helper = () => 1;\n");
        write_file(
            root,
            "src/b1/index.ts",
            "\
export * as utils from '../a';
import * as ns from '../a';
export { ns };
",
        );
        write_file(
            root,
            "src/b2/index.ts",
            "\
import * as ns from '../a';
export default ns;
",
        );

        let (resolver, mut analyzer) = setup_resolver_and_analyzer(root);

        // `export * as utils from '../a'` -> `import * as utils from './a';`
        let res1 = BarrelRewriter::rewrite_file(
            Path::new("src/App.ts"),
            "import { utils } from './b1';\n",
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(res1.rewritten, "import * as utils from './a';\n");

        // Aliased `import { utils as U }` -> `import * as U from './a';`
        let res2 = BarrelRewriter::rewrite_file(
            Path::new("src/App.ts"),
            "import { utils as U } from './b1';\n",
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(res2.rewritten, "import * as U from './a';\n");

        // Type-only `import type { utils }` and inline `import { type utils }` -> `import type * as utils from './a';`
        let res3 = BarrelRewriter::rewrite_file(
            Path::new("src/App.ts"),
            "import type { utils } from './b1';\n",
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(res3.rewritten, "import type * as utils from './a';\n");

        let res3_inline = BarrelRewriter::rewrite_file(
            Path::new("src/App.ts"),
            "import { type utils as TypeU } from './b1';\n",
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(
            res3_inline.rewritten,
            "import type * as TypeU from './a';\n"
        );

        // `import * as ns from '../a'; export { ns };` -> `import * as ns from './a';`
        let res4 = BarrelRewriter::rewrite_file(
            Path::new("src/App.ts"),
            "import { ns } from './b1';\n",
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(res4.rewritten, "import * as ns from './a';\n");

        // Default export of namespace import (`import * as ns from '../a'; export default ns;`)
        let res5 = BarrelRewriter::rewrite_file(
            Path::new("src/App.ts"),
            "import defaultNs from './b2';\n",
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(res5.rewritten, "import * as defaultNs from './a';\n");

        let res5_type = BarrelRewriter::rewrite_file(
            Path::new("src/App.ts"),
            "import type defaultNs from './b2';\n",
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(
            res5_type.rewritten,
            "import type * as defaultNs from './a';\n"
        );
    }

    #[test]
    fn test_rewrite_preserves_explicit_esm_and_ts_extensions() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        write_file(
            root,
            "src/barrel/button.ts",
            "export const Button = () => null;\n",
        );
        write_file(
            root,
            "src/barrel/widget.tsx",
            "export const Widget = () => null;\n",
        );
        write_file(
            root,
            "src/barrel/esm.mts",
            "export const esmFn = () => 1;\n",
        );
        write_file(
            root,
            "src/barrel/cjs.cts",
            "export const cjsFn = () => 2;\n",
        );
        write_file(root, "src/sub/index.ts", "export const SubVal = 3;\n");
        write_file(
            root,
            "src/barrel/index.ts",
            "\
export { Button } from './button.js';
export { Widget } from './widget.js';
export { esmFn } from './esm.mjs';
export { cjsFn } from './cjs.cjs';
export { SubVal } from '../sub/index.js';
",
        );

        let (resolver, mut analyzer) = setup_resolver_and_analyzer(root);

        // NodeNext ESM `.js` specifier maps `.ts`/`.tsx` -> `.js`, `.mts` -> `.mjs`, `.cts` -> `.cjs`,
        // and does NOT strip `/index.js`.
        let js_src = "import { Button, Widget, esmFn, cjsFn, SubVal } from './barrel/index.js';\n";
        let js_res = BarrelRewriter::rewrite_file(
            Path::new("src/app.ts"),
            js_src,
            root,
            &resolver,
            &mut analyzer,
        );
        assert!(js_res.has_changes());
        assert_eq!(
            js_res.rewritten,
            "\
import { Button } from './barrel/button.js';
import { cjsFn } from './barrel/cjs.cjs';
import { esmFn } from './barrel/esm.mjs';
import { Widget } from './barrel/widget.js';
import { SubVal } from './sub/index.js';
"
        );

        // Explicit `.ts` specifier (`allowImportingTsExtensions`) preserves exact TS extensions
        // and does NOT strip `/index.ts`.
        let ts_src = "import { Button, Widget, esmFn, cjsFn, SubVal } from './barrel/index.ts';\n";
        let ts_res = BarrelRewriter::rewrite_file(
            Path::new("src/app.ts"),
            ts_src,
            root,
            &resolver,
            &mut analyzer,
        );
        assert!(ts_res.has_changes());
        assert_eq!(
            ts_res.rewritten,
            "\
import { Button } from './barrel/button.ts';
import { cjsFn } from './barrel/cjs.cts';
import { esmFn } from './barrel/esm.mts';
import { Widget } from './barrel/widget.tsx';
import { SubVal } from './sub/index.ts';
"
        );

        // Query suffix after `.js` still preserves JS runtime extension.
        let query_src = "import { Button } from './barrel/index.js?v=1';\n";
        let query_res = BarrelRewriter::rewrite_file(
            Path::new("src/app.ts"),
            query_src,
            root,
            &resolver,
            &mut analyzer,
        );
        assert_eq!(
            query_res.rewritten,
            "import { Button } from './barrel/button.js';\n"
        );
    }
}
