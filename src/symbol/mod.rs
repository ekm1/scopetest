//! Intra-file exported symbol diffing for fine-grained invalidation.
//!
//! Compares old and new versions of a JS/TS/JSX/TSX/Vue/Svelte source file and
//! computes the minimal conservative set of exported symbol names whose
//! semantics may have changed.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::{
    ArrayExpressionElement, BindingPattern, Class, ClassElement, Declaration,
    ExportDefaultDeclarationKind, Expression, ImportDeclaration, ImportDeclarationSpecifier,
    ImportPhase, ModuleExportName, ObjectPropertyKind, Program, Statement, StringLiteral,
    TSEnumDeclaration, TSImportEqualsDeclaration, TSModuleReference, TSNamespaceDeclaration,
    TSNamespaceDeclarationBody, VariableDeclaration, VariableDeclarationKind, WithClause,
};
use oxc_parser::Parser;
use oxc_semantic::{Semantic, SemanticBuilder, SymbolId};
use oxc_span::{GetSpan, SourceType, Span};

/// The set of exported symbols that changed between two versions of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangedSymbols {
    /// Conservative fallback: all exports (or module-level side effects / `export *` / syntax errors)
    /// may have changed, so every consumer of this file should be treated as affected.
    All,
    /// No exported symbol or top-level side effect changed (e.g. identical source,
    /// comment/whitespace-only edits, or changes restricted to unused private declarations).
    None,
    /// Only the listed exported symbol names (which may include `"default"`) changed.
    Named(HashSet<String>),
}

/// Computes which exported symbols changed between `old_source` and `new_source` for `path`.
///
/// The analysis is sound and conservative:
/// - Identical sources return [`ChangedSymbols::None`] immediately.
/// - Any parse error (fatal or non-fatal diagnostic) returns [`ChangedSymbols::All`].
/// - Changes to top-level side-effect statements (or declarations transitively referenced by them),
///   directives, bare side-effect imports, decorated/static-block classes, or `export * from '...'`
///   statements return [`ChangedSymbols::All`].
/// - Otherwise returns [`ChangedSymbols::Named`] with every exported symbol whose own body or
///   transitive internal/imported dependencies changed (or [`ChangedSymbols::None`] if none changed).
pub fn diff_exported_symbols(old_source: &str, new_source: &str, path: &Path) -> ChangedSymbols {
    if old_source == new_source {
        return ChangedSymbols::None;
    }

    if crate::frameworks::is_sfc_file(path) {
        return diff_sfc_symbols(old_source, new_source, path);
    }

    let source_type = source_type_for_path(path);
    let Some(old_analysis) = analyze_source(old_source, source_type) else {
        return ChangedSymbols::All;
    };
    let Some(new_analysis) = analyze_source(new_source, source_type) else {
        return ChangedSymbols::All;
    };

    compare_analyses(&old_analysis, &new_analysis)
}

fn diff_sfc_symbols(old_source: &str, new_source: &str, path: &Path) -> ChangedSymbols {
    // Any change outside `<script ...>...</script>` bodies (e.g. `<template>`, `<style>`,
    // or `<script>` tag attributes) conservatively affects the component.
    if sfc_non_script_content(old_source) != sfc_non_script_content(new_source) {
        return ChangedSymbols::All;
    }

    let old_script = crate::frameworks::extract_sfc_scripts(old_source);
    let new_script = crate::frameworks::extract_sfc_scripts(new_source);
    if old_script == new_script {
        return ChangedSymbols::None;
    }

    let old_is_ts = crate::frameworks::sfc_uses_typescript(old_source);
    let new_is_ts = crate::frameworks::sfc_uses_typescript(new_source);
    let old_st = if old_is_ts {
        SourceType::tsx()
    } else {
        SourceType::jsx()
    };
    let new_st = if new_is_ts {
        SourceType::tsx()
    } else {
        SourceType::jsx()
    };

    // In Vue `<script setup>` or Svelte instance `<script>` blocks, top-level bindings are
    // implicitly referenced by the component template without explicit `export` keywords.
    // Still check comment/whitespace normalization so formatting-only edits return `None`.
    if sfc_has_implicit_template_script(old_source, path)
        || sfc_has_implicit_template_script(new_source, path)
    {
        let Some(old_norm) = normalize_whole_program(&old_script, old_st) else {
            return ChangedSymbols::All;
        };
        let Some(new_norm) = normalize_whole_program(&new_script, new_st) else {
            return ChangedSymbols::All;
        };
        return if old_norm == new_norm {
            ChangedSymbols::None
        } else {
            ChangedSymbols::All
        };
    }

    let Some(old_analysis) = analyze_source(&old_script, old_st) else {
        return ChangedSymbols::All;
    };
    let Some(new_analysis) = analyze_source(&new_script, new_st) else {
        return ChangedSymbols::All;
    };

    compare_analyses(&old_analysis, &new_analysis)
}

fn source_type_for_path(path: &Path) -> SourceType {
    let mut st = SourceType::from_path(path).unwrap_or_default();
    if matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("js" | "mjs" | "cjs")
    ) {
        st = st.with_jsx(true);
    }
    st
}

fn normalize_whole_program(source: &str, source_type: SourceType) -> Option<String> {
    let allocator = Allocator::default();
    let result = Parser::new(&allocator, source, source_type).parse();
    if result.fatal_error || !result.diagnostics.is_empty() {
        return None;
    }
    let semantic_ret = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&result.program);
    let normalizer = CodeNormalizer::new(source, &result.program, &semantic_ret.semantic);
    Some(normalizer.normalize_span(Span::new(0, source.len() as u32)))
}

fn analyze_source(source: &str, source_type: SourceType) -> Option<FileSymbolAnalysis> {
    let allocator = Allocator::default();
    let result = Parser::new(&allocator, source, source_type).parse();
    if result.fatal_error || !result.diagnostics.is_empty() {
        return None;
    }

    let semantic_ret = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&result.program);

    Some(analyze_file_symbols(
        source,
        &result.program,
        &semantic_ret.semantic,
    ))
}

fn compare_analyses(old: &FileSymbolAnalysis, new: &FileSymbolAnalysis) -> ChangedSymbols {
    if old.side_effect_stmts != new.side_effect_stmts {
        return ChangedSymbols::All;
    }
    if old.export_all_sources != new.export_all_sources {
        return ChangedSymbols::All;
    }

    let mut changed = HashSet::new();
    for name in old.export_hashes.keys().chain(new.export_hashes.keys()) {
        if old.export_hashes.get(name) != new.export_hashes.get(name) {
            changed.insert(name.clone());
        }
    }

    if changed.is_empty() {
        ChangedSymbols::None
    } else {
        ChangedSymbols::Named(changed)
    }
}

struct FileSymbolAnalysis {
    side_effect_stmts: Vec<String>,
    export_all_sources: Vec<String>,
    export_hashes: HashMap<String, [u8; 32]>,
}

struct DeclItem {
    stable_key: String,
    span: Span,
    normalized_hash: [u8; 32],
    dep_decls: Vec<usize>,
    dep_imports: Vec<String>,
}

struct SideEffectItem {
    span: Option<Span>,
    normalized_text: String,
    dep_decls: Vec<usize>,
    dep_imports: Vec<String>,
}

enum ExportEntry {
    LocalBinding { local_name: String, is_type: bool },
    DirectDecl { decl_idx: usize },
    ReExport { canonical_hash: [u8; 32] },
}

#[derive(Default)]
struct TopLevelTarget {
    decls: Vec<usize>,
    import_name: Option<String>,
}

struct SymbolCollector<'a> {
    normalizer: CodeNormalizer<'a>,
    decls: Vec<DeclItem>,
    name_to_decls: HashMap<String, Vec<usize>>,
    key_ordinals: HashMap<String, usize>,
    import_bindings: HashMap<String, [u8; 32]>,
    side_effects: Vec<SideEffectItem>,
    export_all_sources: Vec<String>,
    exports: HashMap<String, Vec<ExportEntry>>,
}

impl<'a> SymbolCollector<'a> {
    fn new(normalizer: CodeNormalizer<'a>) -> Self {
        Self {
            normalizer,
            decls: Vec::new(),
            name_to_decls: HashMap::new(),
            key_ordinals: HashMap::new(),
            import_bindings: HashMap::new(),
            side_effects: Vec::new(),
            export_all_sources: Vec::new(),
            exports: HashMap::new(),
        }
    }

    fn push_decl(&mut self, bound_names: Vec<String>, span: Span, normalized_text: &str) -> usize {
        let base_key = if bound_names.is_empty() {
            "decl:<default>".to_string()
        } else {
            let mut sorted = bound_names.clone();
            sorted.sort();
            sorted.dedup();
            format!("decl:{}", sorted.join(","))
        };
        let ordinal = self.key_ordinals.entry(base_key.clone()).or_insert(0);
        let stable_key = format!("{base_key}#{}", *ordinal);
        *ordinal += 1;

        let idx = self.decls.len();
        self.decls.push(DeclItem {
            stable_key,
            span,
            normalized_hash: hash_str(normalized_text),
            dep_decls: Vec::new(),
            dep_imports: Vec::new(),
        });
        for name in bound_names {
            self.name_to_decls.entry(name).or_default().push(idx);
        }
        idx
    }

    fn push_side_effect(&mut self, span: Option<Span>, normalized_text: String) {
        self.side_effects.push(SideEffectItem {
            span,
            normalized_text,
            dep_decls: Vec::new(),
            dep_imports: Vec::new(),
        });
    }

    fn record_import_decl(&mut self, decl: &ImportDeclaration<'_>) {
        let source = string_lit_to_string(&decl.source);
        let phase = import_phase_tag(decl.phase);
        let with_clause = format_with_clause(decl.with_clause.as_deref(), &self.normalizer);
        let decl_is_type = decl.import_kind.is_type();

        match &decl.specifiers {
            None => {
                // Bare side-effect import: `import './init';`
                self.push_side_effect(
                    None,
                    format!("import:side-effect:{phase}:{source}:{with_clause}"),
                );
            }
            Some(specifiers) if specifiers.is_empty() => {
                // `import {} from './init';` still evaluates the module for side effects unless type-only.
                if !decl_is_type {
                    self.push_side_effect(
                        None,
                        format!("import:side-effect:{phase}:{source}:{with_clause}"),
                    );
                }
            }
            Some(specifiers) => {
                for spec in specifiers {
                    match spec {
                        ImportDeclarationSpecifier::ImportSpecifier(s) => {
                            let kind = if decl_is_type || s.import_kind.is_type() {
                                "type"
                            } else {
                                "value"
                            };
                            let imported = module_export_name_to_string(&s.imported);
                            let canonical = format!(
                                "import:named:{kind}:{phase}:{source}:{imported}:{with_clause}"
                            );
                            self.import_bindings
                                .insert(s.local.name.to_string(), hash_str(&canonical));
                        }
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                            let kind = if decl_is_type { "type" } else { "value" };
                            let canonical =
                                format!("import:default:{kind}:{phase}:{source}:{with_clause}");
                            self.import_bindings
                                .insert(s.local.name.to_string(), hash_str(&canonical));
                        }
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                            let kind = if decl_is_type { "type" } else { "value" };
                            let canonical =
                                format!("import:namespace:{kind}:{phase}:{source}:{with_clause}");
                            self.import_bindings
                                .insert(s.local.name.to_string(), hash_str(&canonical));
                        }
                    }
                }
            }
        }
    }

    fn record_ts_import_equals(&mut self, decl: &TSImportEqualsDeclaration<'_>, is_exported: bool) {
        let local_name = decl.id.name.to_string();
        let is_type = decl.import_kind.is_type();
        match &decl.module_reference {
            TSModuleReference::ExternalModuleReference(ext) => {
                let kind = if is_type { "type" } else { "value" };
                let source = string_lit_to_string(&ext.expression);
                let canonical = format!("import:equals-ext:{kind}:{source}");
                self.import_bindings
                    .insert(local_name.clone(), hash_str(&canonical));
            }
            TSModuleReference::IdentifierReference(_) | TSModuleReference::QualifiedName(_) => {
                let norm = self.normalizer.normalize_span(decl.span);
                self.push_decl(vec![local_name.clone()], decl.span, &norm);
            }
        }
        if is_exported {
            self.exports
                .entry(local_name.clone())
                .or_default()
                .push(ExportEntry::LocalBinding {
                    local_name,
                    is_type,
                });
        }
    }

    fn record_variable_decl(&mut self, var_decl: &VariableDeclaration<'_>, is_exported: bool) {
        let kind_str = var_decl_kind_str(var_decl.kind);
        let declare_prefix = if var_decl.declare { "declare " } else { "" };
        let is_using = matches!(
            var_decl.kind,
            VariableDeclarationKind::Using | VariableDeclarationKind::AwaitUsing
        );

        for declarator in &var_decl.declarations {
            let mut bound_names = Vec::new();
            collect_binding_names(&declarator.id, &mut bound_names);
            let norm_inner = self.normalizer.normalize_span(declarator.span);
            let norm = format!("{declare_prefix}{kind_str}:{norm_inner}");

            let has_side_effect = !var_decl.declare
                && (is_using
                    || pattern_has_side_effects(&declarator.id)
                    || declarator.init.as_ref().is_some_and(|e| !is_pure_expr(e)));
            if has_side_effect {
                self.push_side_effect(Some(declarator.span), norm.clone());
            }

            self.push_decl(bound_names.clone(), declarator.span, &norm);

            if is_exported {
                for name in bound_names {
                    self.exports
                        .entry(name.clone())
                        .or_default()
                        .push(ExportEntry::LocalBinding {
                            local_name: name,
                            is_type: false,
                        });
                }
            }
        }
    }

    fn record_class_decl(&mut self, class: &Class<'_>, is_exported: bool) -> usize {
        let full_span = class_full_span(class);
        let norm = self.normalizer.normalize_span(full_span);
        let bound_names: Vec<String> = class
            .id
            .as_ref()
            .map(|id| vec![id.name.to_string()])
            .unwrap_or_default();

        if class_has_side_effect_features(class) {
            self.push_side_effect(Some(full_span), format!("class-side-effect:{norm}"));
        }

        let decl_idx = self.push_decl(bound_names.clone(), full_span, &norm);

        if is_exported {
            for name in bound_names {
                self.exports
                    .entry(name.clone())
                    .or_default()
                    .push(ExportEntry::LocalBinding {
                        local_name: name,
                        is_type: false,
                    });
            }
        }
        decl_idx
    }

    fn record_declaration(&mut self, decl: &Declaration<'_>, is_exported: bool) {
        match decl {
            Declaration::VariableDeclaration(var_decl) => {
                self.record_variable_decl(var_decl, is_exported);
            }
            Declaration::FunctionDeclaration(func) => {
                let norm = self.normalizer.normalize_span(func.span);
                let bound_names: Vec<String> = func
                    .id
                    .as_ref()
                    .map(|id| vec![id.name.to_string()])
                    .unwrap_or_default();
                self.push_decl(bound_names.clone(), func.span, &norm);
                if is_exported {
                    for name in bound_names {
                        self.exports.entry(name.clone()).or_default().push(
                            ExportEntry::LocalBinding {
                                local_name: name,
                                is_type: false,
                            },
                        );
                    }
                }
            }
            Declaration::ClassDeclaration(class) => {
                self.record_class_decl(class, is_exported);
            }
            Declaration::TSTypeAliasDeclaration(ty) => {
                let name = ty.id.name.to_string();
                let norm = self.normalizer.normalize_span(ty.span);
                self.push_decl(vec![name.clone()], ty.span, &norm);
                if is_exported {
                    self.exports
                        .entry(name.clone())
                        .or_default()
                        .push(ExportEntry::LocalBinding {
                            local_name: name,
                            is_type: true,
                        });
                }
            }
            Declaration::TSInterfaceDeclaration(iface) => {
                let name = iface.id.name.to_string();
                let norm = self.normalizer.normalize_span(iface.span);
                self.push_decl(vec![name.clone()], iface.span, &norm);
                if is_exported {
                    self.exports
                        .entry(name.clone())
                        .or_default()
                        .push(ExportEntry::LocalBinding {
                            local_name: name,
                            is_type: true,
                        });
                }
            }
            Declaration::TSEnumDeclaration(enum_decl) => {
                self.record_enum_decl(enum_decl, is_exported);
            }
            Declaration::TSNamespaceDeclaration(ns) => {
                self.record_namespace_decl(ns, is_exported);
            }
            Declaration::TSImportEqualsDeclaration(imp) => {
                self.record_ts_import_equals(imp, is_exported);
            }
            Declaration::TSExternalModuleDeclaration(ext) => {
                let norm = self.normalizer.normalize_span(ext.span);
                self.push_side_effect(Some(ext.span), norm);
            }
            Declaration::TSGlobalDeclaration(global) => {
                let norm = self.normalizer.normalize_span(global.span);
                self.push_side_effect(Some(global.span), norm);
            }
        }
    }

    fn record_enum_decl(&mut self, enum_decl: &TSEnumDeclaration<'_>, is_exported: bool) {
        let name = enum_decl.id.name.to_string();
        let norm = self.normalizer.normalize_span(enum_decl.span);
        if enum_has_side_effects(enum_decl) {
            self.push_side_effect(Some(enum_decl.span), format!("enum-side-effect:{norm}"));
        }
        self.push_decl(vec![name.clone()], enum_decl.span, &norm);
        if is_exported {
            self.exports
                .entry(name.clone())
                .or_default()
                .push(ExportEntry::LocalBinding {
                    local_name: name,
                    is_type: false,
                });
        }
    }

    fn record_namespace_decl(&mut self, ns: &TSNamespaceDeclaration<'_>, is_exported: bool) {
        let name = ns.id.name.to_string();
        let norm = self.normalizer.normalize_span(ns.span);
        if ts_namespace_has_side_effects(ns) {
            self.push_side_effect(Some(ns.span), format!("namespace-side-effect:{norm}"));
        }
        self.push_decl(vec![name.clone()], ns.span, &norm);
        if is_exported {
            self.exports
                .entry(name.clone())
                .or_default()
                .push(ExportEntry::LocalBinding {
                    local_name: name,
                    is_type: false,
                });
        }
    }

    fn record_statement(&mut self, stmt: &Statement<'_>) {
        match stmt {
            Statement::EmptyStatement(_) => {}
            Statement::ImportDeclaration(decl) => {
                self.record_import_decl(decl);
            }
            Statement::TSImportEqualsDeclaration(decl) => {
                self.record_ts_import_equals(decl, false);
            }
            Statement::ExportDeclaration(export_decl) => {
                self.record_declaration(&export_decl.declaration, true);
            }
            Statement::ExportNamedDeclaration(export_named) => {
                let decl_is_type = export_named.export_kind.is_type();
                for spec in &export_named.specifiers {
                    let local_name = module_export_name_to_string(&spec.local);
                    let exported_name = module_export_name_to_string(&spec.exported);
                    let is_type = decl_is_type || spec.export_kind.is_type();
                    self.exports.entry(exported_name).or_default().push(
                        ExportEntry::LocalBinding {
                            local_name,
                            is_type,
                        },
                    );
                }
            }
            Statement::ExportFromDeclaration(export_from) => {
                let source = string_lit_to_string(&export_from.source);
                let decl_is_type = export_from.export_kind.is_type();
                let with_clause =
                    format_with_clause(export_from.with_clause.as_deref(), &self.normalizer);
                for spec in &export_from.specifiers {
                    let local_name = module_export_name_to_string(&spec.local);
                    let exported_name = module_export_name_to_string(&spec.exported);
                    let kind = if decl_is_type || spec.export_kind.is_type() {
                        "type"
                    } else {
                        "value"
                    };
                    let canonical =
                        format!("reexport:named:{kind}:{source}:{local_name}:{with_clause}");
                    self.exports
                        .entry(exported_name)
                        .or_default()
                        .push(ExportEntry::ReExport {
                            canonical_hash: hash_str(&canonical),
                        });
                }
            }
            Statement::ExportAllDeclaration(export_all) => {
                let source = string_lit_to_string(&export_all.source);
                let kind = if export_all.export_kind.is_type() {
                    "type"
                } else {
                    "value"
                };
                let with_clause =
                    format_with_clause(export_all.with_clause.as_deref(), &self.normalizer);
                if let Some(exported) = &export_all.exported {
                    let exported_name = module_export_name_to_string(exported);
                    let canonical = format!("reexport:ns:{kind}:{source}:{with_clause}");
                    self.exports
                        .entry(exported_name)
                        .or_default()
                        .push(ExportEntry::ReExport {
                            canonical_hash: hash_str(&canonical),
                        });
                } else {
                    self.export_all_sources
                        .push(format!("export-all:{kind}:{source}:{with_clause}"));
                }
            }
            Statement::ExportDefaultDeclaration(export_default) => {
                match &export_default.declaration {
                    ExportDefaultDeclarationKind::Identifier(id) => {
                        self.exports.entry("default".to_string()).or_default().push(
                            ExportEntry::LocalBinding {
                                local_name: id.name.to_string(),
                                is_type: false,
                            },
                        );
                    }
                    ExportDefaultDeclarationKind::FunctionDeclaration(func) => {
                        let norm = self.normalizer.normalize_span(func.span);
                        let bound_names: Vec<String> = func
                            .id
                            .as_ref()
                            .map(|id| vec![id.name.to_string()])
                            .unwrap_or_default();
                        let decl_idx = self.push_decl(bound_names, func.span, &norm);
                        self.exports
                            .entry("default".to_string())
                            .or_default()
                            .push(ExportEntry::DirectDecl { decl_idx });
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                        let decl_idx = self.record_class_decl(class, false);
                        self.exports
                            .entry("default".to_string())
                            .or_default()
                            .push(ExportEntry::DirectDecl { decl_idx });
                    }
                    ExportDefaultDeclarationKind::TSInterfaceDeclaration(iface) => {
                        let name = iface.id.name.to_string();
                        let norm = self.normalizer.normalize_span(iface.span);
                        let decl_idx = self.push_decl(vec![name], iface.span, &norm);
                        self.exports
                            .entry("default".to_string())
                            .or_default()
                            .push(ExportEntry::DirectDecl { decl_idx });
                    }
                    _ => {
                        let expr_span = export_default.declaration.span();
                        let norm = self.normalizer.normalize_span(expr_span);
                        if export_default
                            .declaration
                            .as_expression()
                            .is_none_or(|e| !is_pure_expr(e))
                        {
                            self.push_side_effect(
                                Some(expr_span),
                                format!("export-default-side-effect:{norm}"),
                            );
                        }
                        let decl_idx = self.push_decl(Vec::new(), expr_span, &norm);
                        self.exports
                            .entry("default".to_string())
                            .or_default()
                            .push(ExportEntry::DirectDecl { decl_idx });
                    }
                }
            }
            Statement::VariableDeclaration(var_decl) => {
                self.record_variable_decl(var_decl, false);
            }
            Statement::FunctionDeclaration(func) => {
                let norm = self.normalizer.normalize_span(func.span);
                let bound_names: Vec<String> = func
                    .id
                    .as_ref()
                    .map(|id| vec![id.name.to_string()])
                    .unwrap_or_default();
                self.push_decl(bound_names, func.span, &norm);
            }
            Statement::ClassDeclaration(class) => {
                self.record_class_decl(class, false);
            }
            Statement::TSTypeAliasDeclaration(ty) => {
                let norm = self.normalizer.normalize_span(ty.span);
                self.push_decl(vec![ty.id.name.to_string()], ty.span, &norm);
            }
            Statement::TSInterfaceDeclaration(iface) => {
                let norm = self.normalizer.normalize_span(iface.span);
                self.push_decl(vec![iface.id.name.to_string()], iface.span, &norm);
            }
            Statement::TSEnumDeclaration(enum_decl) => {
                self.record_enum_decl(enum_decl, false);
            }
            Statement::TSNamespaceDeclaration(ns) => {
                self.record_namespace_decl(ns, false);
            }
            Statement::ExpressionStatement(_)
            | Statement::ForStatement(_)
            | Statement::WhileStatement(_)
            | Statement::DoWhileStatement(_)
            | Statement::ForInStatement(_)
            | Statement::ForOfStatement(_)
            | Statement::IfStatement(_)
            | Statement::SwitchStatement(_)
            | Statement::TryStatement(_)
            | Statement::ThrowStatement(_)
            | Statement::WithStatement(_)
            | Statement::LabeledStatement(_)
            | Statement::TSExportAssignment(_)
            | Statement::TSGlobalDeclaration(_)
            | Statement::TSExternalModuleDeclaration(_)
            | Statement::TSNamespaceExportDeclaration(_)
            | Statement::BlockStatement(_)
            | Statement::BreakStatement(_)
            | Statement::ContinueStatement(_)
            | Statement::DebuggerStatement(_)
            | Statement::ReturnStatement(_) => {
                let span = stmt.span();
                let norm = self.normalizer.normalize_span(span);
                self.push_side_effect(Some(span), norm);
            }
        }
    }
}

fn analyze_file_symbols(
    source: &str,
    program: &Program<'_>,
    semantic: &Semantic<'_>,
) -> FileSymbolAnalysis {
    let normalizer = CodeNormalizer::new(source, program, semantic);
    let mut collector = SymbolCollector::new(normalizer);

    // Record hashbang and directives (`"use strict"`, `"use client"`, etc.) as module-level effects.
    if let Some(hashbang) = &program.hashbang {
        collector.push_side_effect(None, format!("hashbang:{}", hashbang.value.as_str()));
    }
    for directive in &program.directives {
        collector.push_side_effect(
            None,
            format!("directive:{}", string_lit_to_string(&directive.expression)),
        );
    }

    for stmt in &program.body {
        collector.record_statement(stmt);
    }

    // Build sorted non-overlapping span lookup tables for O(log N) reference attribution.
    let mut decl_span_index: Vec<(Span, usize)> = collector
        .decls
        .iter()
        .enumerate()
        .map(|(idx, d)| (d.span, idx))
        .collect();
    decl_span_index.sort_unstable_by_key(|(s, _)| (s.start, s.end));

    let mut side_effect_span_index: Vec<(Span, usize)> = collector
        .side_effects
        .iter()
        .enumerate()
        .filter_map(|(idx, se)| se.span.map(|s| (s, idx)))
        .collect();
    side_effect_span_index.sort_unstable_by_key(|(s, _)| (s.start, s.end));

    // Map each top-level binding's semantic SymbolId -> declarations and/or import binding.
    let scoping = semantic.scoping();
    let nodes = semantic.nodes();
    let mut symbol_targets: HashMap<SymbolId, TopLevelTarget> = HashMap::new();

    for (name, decl_indices) in &collector.name_to_decls {
        if let Some(sym_id) = scoping.get_root_binding(name.as_str().into()) {
            symbol_targets
                .entry(sym_id)
                .or_default()
                .decls
                .extend(decl_indices.iter().copied());
        }
    }
    for name in collector.import_bindings.keys() {
        if let Some(sym_id) = scoping.get_root_binding(name.as_str().into()) {
            symbol_targets.entry(sym_id).or_default().import_name = Some(name.clone());
        }
    }

    // Populate intra-file dependency edges from semantic references.
    for (&target_sym, target) in &symbol_targets {
        for reference in scoping.get_resolved_references(target_sym) {
            let ref_span = nodes.get_node(reference.node_id()).span();

            if let Some(owner_decl_idx) = find_containing_span(&decl_span_index, ref_span) {
                for &target_decl_idx in &target.decls {
                    if target_decl_idx != owner_decl_idx {
                        collector.decls[owner_decl_idx]
                            .dep_decls
                            .push(target_decl_idx);
                    }
                }
                if let Some(ref imp_name) = target.import_name {
                    collector.decls[owner_decl_idx]
                        .dep_imports
                        .push(imp_name.clone());
                }
            }

            if let Some(owner_se_idx) = find_containing_span(&side_effect_span_index, ref_span) {
                for &target_decl_idx in &target.decls {
                    collector.side_effects[owner_se_idx]
                        .dep_decls
                        .push(target_decl_idx);
                }
                if let Some(ref imp_name) = target.import_name {
                    collector.side_effects[owner_se_idx]
                        .dep_imports
                        .push(imp_name.clone());
                }
            }
        }
    }

    // Finalize side-effect signatures (including transitive dependencies referenced by them).
    let side_effect_stmts: Vec<String> = collector
        .side_effects
        .iter()
        .map(|se| {
            if se.dep_decls.is_empty() && se.dep_imports.is_empty() {
                se.normalized_text.clone()
            } else {
                let deps_hash = hash_transitive_closure(
                    &se.dep_decls,
                    &se.dep_imports,
                    &[],
                    &collector.decls,
                    &collector.import_bindings,
                );
                format!(
                    "{}:{}",
                    se.normalized_text,
                    blake3::Hash::from_bytes(deps_hash).to_hex()
                )
            }
        })
        .collect();

    // Compute transitive hash for each exported symbol.
    let mut export_hashes = HashMap::with_capacity(collector.exports.len());
    for (exp_name, entries) in &collector.exports {
        let mut seed_decls = Vec::new();
        let mut seed_imports = Vec::new();
        let mut extra_items: Vec<(String, [u8; 32])> = Vec::new();

        for entry in entries {
            match entry {
                ExportEntry::LocalBinding {
                    local_name,
                    is_type,
                } => {
                    extra_items.push((format!("export-kind:{is_type}"), [0u8; 32]));
                    let mut found_any = false;
                    if let Some(indices) = collector.name_to_decls.get(local_name) {
                        seed_decls.extend(indices.iter().copied());
                        found_any = true;
                    }
                    if collector.import_bindings.contains_key(local_name) {
                        seed_imports.push(local_name.clone());
                        found_any = true;
                    }
                    if !found_any {
                        extra_items
                            .push((format!("unresolved:{local_name}"), hash_str(local_name)));
                    }
                }
                ExportEntry::DirectDecl { decl_idx } => {
                    seed_decls.push(*decl_idx);
                }
                ExportEntry::ReExport { canonical_hash } => {
                    extra_items.push(("reexport".to_string(), *canonical_hash));
                }
            }
        }

        let final_hash = hash_transitive_closure(
            &seed_decls,
            &seed_imports,
            &extra_items,
            &collector.decls,
            &collector.import_bindings,
        );
        export_hashes.insert(exp_name.clone(), final_hash);
    }

    FileSymbolAnalysis {
        side_effect_stmts,
        export_all_sources: collector.export_all_sources,
        export_hashes,
    }
}

fn hash_transitive_closure(
    seed_decls: &[usize],
    seed_imports: &[String],
    extra_items: &[(String, [u8; 32])],
    decls: &[DeclItem],
    import_bindings: &HashMap<String, [u8; 32]>,
) -> [u8; 32] {
    let mut visited_decls = HashSet::new();
    let mut visited_imports = HashSet::new();
    let mut stack: Vec<usize> = seed_decls.to_vec();
    let mut collected: Vec<(String, [u8; 32])> = extra_items.to_vec();

    for imp in seed_imports {
        if visited_imports.insert(imp.clone())
            && let Some(&imp_hash) = import_bindings.get(imp)
        {
            collected.push((format!("import:{imp}"), imp_hash));
        }
    }

    while let Some(decl_idx) = stack.pop() {
        if !visited_decls.insert(decl_idx) {
            continue;
        }
        let decl = &decls[decl_idx];
        collected.push((decl.stable_key.clone(), decl.normalized_hash));

        for &dep_decl in &decl.dep_decls {
            if !visited_decls.contains(&dep_decl) {
                stack.push(dep_decl);
            }
        }
        for dep_imp in &decl.dep_imports {
            if visited_imports.insert(dep_imp.clone())
                && let Some(&imp_hash) = import_bindings.get(dep_imp)
            {
                collected.push((format!("import:{dep_imp}"), imp_hash));
            }
        }
    }

    collected.sort();
    collected.dedup();

    let mut hasher = blake3::Hasher::new();
    for (key, hash) in &collected {
        hasher.update(&(key.len() as u64).to_le_bytes());
        hasher.update(key.as_bytes());
        hasher.update(hash);
    }
    *hasher.finalize().as_bytes()
}

fn find_containing_span(index: &[(Span, usize)], target: Span) -> Option<usize> {
    let pos = index.partition_point(|(span, _)| span.start <= target.start);
    if pos == 0 {
        return None;
    }
    let (span, idx) = index[pos - 1];
    if span.start <= target.start && target.end <= span.end {
        Some(idx)
    } else {
        None
    }
}

/// Normalizes code spans by stripping parser-identified `//` and `/* ... */` comments
/// and collapsing insignificant whitespace outside string, regex, template quasi, and JSX text literals,
/// while preserving ASI-significant line terminators.
struct CodeNormalizer<'a> {
    source: &'a str,
    comment_spans: Vec<Span>,
    preserved_spans: Vec<Span>,
}

impl<'a> CodeNormalizer<'a> {
    fn new(source: &'a str, program: &Program<'_>, semantic: &Semantic<'_>) -> Self {
        let mut comment_spans: Vec<Span> = program.comments.iter().map(|c| c.span).collect();
        comment_spans.sort_unstable_by_key(|s| (s.start, s.end));

        let mut raw_preserved = Vec::new();
        for node in semantic.nodes().iter() {
            let span = match node.kind() {
                AstKind::StringLiteral(lit) => lit.span,
                AstKind::RegExpLiteral(re) => re.span,
                AstKind::TemplateElement(el) => el.span,
                AstKind::JSXText(text) => text.span,
                _ => continue,
            };
            if span.start < span.end {
                raw_preserved.push(span);
            }
        }
        raw_preserved.sort_unstable_by_key(|s| (s.start, s.end));

        // Ensure preserved spans are strictly non-overlapping.
        let mut preserved_spans: Vec<Span> = Vec::with_capacity(raw_preserved.len());
        for span in raw_preserved {
            if let Some(last) = preserved_spans.last_mut()
                && span.start <= last.end
            {
                if span.end > last.end {
                    last.end = span.end;
                }
                continue;
            }
            preserved_spans.push(span);
        }

        Self {
            source,
            comment_spans,
            preserved_spans,
        }
    }

    fn normalize_span(&self, span: Span) -> String {
        let start = (span.start as usize).min(self.source.len());
        let end = (span.end as usize).min(self.source.len());
        if start >= end
            || !self.source.is_char_boundary(start)
            || !self.source.is_char_boundary(end)
        {
            return String::new();
        }

        let mut ci = self
            .comment_spans
            .partition_point(|c| (c.end as usize) <= start);
        let mut pi = self
            .preserved_spans
            .partition_point(|p| (p.end as usize) <= start);

        let mut out = String::with_capacity(end - start);
        let mut pos = start;
        let mut pending_space = false;
        let mut saw_newline = false;
        let mut last_char: Option<char> = None;
        let mut last_was_preserved = false;
        let mut prev_word = String::new();

        while pos < end {
            while ci < self.comment_spans.len() && (self.comment_spans[ci].end as usize) <= pos {
                ci += 1;
            }
            while pi < self.preserved_spans.len() && (self.preserved_spans[pi].end as usize) <= pos
            {
                pi += 1;
            }

            if ci < self.comment_spans.len() {
                let c = self.comment_spans[ci];
                let c_start = c.start as usize;
                let c_end = (c.end as usize).min(end);
                if c_start <= pos && pos < c_end {
                    pending_space = true;
                    if self.source.is_char_boundary(pos)
                        && self.source.is_char_boundary(c_end)
                        && self.source[pos..c_end].chars().any(is_line_terminator)
                    {
                        saw_newline = true;
                    }
                    pos = c_end;
                    continue;
                }
            }

            if pi < self.preserved_spans.len() {
                let p = self.preserved_spans[pi];
                let p_start = p.start as usize;
                let p_end = (p.end as usize).min(end);
                if p_start <= pos
                    && pos < p_end
                    && self.source.is_char_boundary(pos)
                    && self.source.is_char_boundary(p_end)
                {
                    let slice = &self.source[pos..p_end];
                    if saw_newline && !out.is_empty() && is_asi_restricted_keyword(&prev_word) {
                        out.push('\n');
                    } else if pending_space
                        && !out.is_empty()
                        && needs_space_before_preserved(
                            last_char,
                            last_was_preserved,
                            slice.chars().next(),
                        )
                    {
                        out.push(' ');
                    }
                    out.push_str(slice);
                    last_char = slice.chars().last();
                    last_was_preserved = true;
                    pending_space = false;
                    saw_newline = false;
                    prev_word.clear();
                    pos = p_end;
                    continue;
                }
            }

            let rest = &self.source[pos..end];
            let Some(ch) = rest.chars().next() else {
                break;
            };
            pos += ch.len_utf8();

            if ch.is_whitespace() {
                pending_space = true;
                if is_line_terminator(ch) {
                    saw_newline = true;
                }
            } else {
                let emit_newline = saw_newline
                    && !out.is_empty()
                    && ((is_asi_restricted_keyword(&prev_word)
                        && !matches!(ch, ';' | '}' | ')' | ']' | ','))
                        || (can_precede_postfix_or_arrow(last_char)
                            && (rest.starts_with("++")
                                || rest.starts_with("--")
                                || rest.starts_with("=>"))));

                if emit_newline {
                    out.push('\n');
                } else if pending_space
                    && !out.is_empty()
                    && needs_space(last_char, last_was_preserved, ch)
                {
                    out.push(' ');
                }
                out.push(ch);
                if pending_space {
                    prev_word.clear();
                }
                if is_ident_or_num_char(ch) {
                    prev_word.push(ch);
                } else {
                    prev_word.clear();
                }
                last_char = Some(ch);
                last_was_preserved = false;
                pending_space = false;
                saw_newline = false;
            }
        }

        out
    }
}

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn is_asi_restricted_keyword(word: &str) -> bool {
    matches!(
        word,
        "return" | "throw" | "break" | "continue" | "yield" | "async"
    )
}

fn can_precede_postfix_or_arrow(prev: Option<char>) -> bool {
    matches!(prev, Some(c) if is_ident_or_num_char(c) || matches!(c, ')' | ']'))
}

fn is_ident_or_num_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$' | '#')
}

fn is_delimiter_char(c: char) -> bool {
    matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':')
}

fn needs_space(prev: Option<char>, prev_was_preserved: bool, next: char) -> bool {
    let Some(p) = prev else {
        return false;
    };
    if is_ident_or_num_char(p) && is_ident_or_num_char(next) {
        return true;
    }
    if prev_was_preserved && is_ident_or_num_char(next) {
        return true;
    }
    if p.is_ascii_digit() && next == '.' {
        return true;
    }
    if !is_ident_or_num_char(p)
        && !is_delimiter_char(p)
        && !is_ident_or_num_char(next)
        && !is_delimiter_char(next)
    {
        return true;
    }
    false
}

fn needs_space_before_preserved(
    prev: Option<char>,
    prev_was_preserved: bool,
    first_char: Option<char>,
) -> bool {
    if prev_was_preserved {
        return true;
    }
    match (prev, first_char) {
        (Some(p), Some('/')) => is_ident_or_num_char(p) || p == '/',
        _ => false,
    }
}

fn hash_str(s: &str) -> [u8; 32] {
    *blake3::hash(s.as_bytes()).as_bytes()
}

fn var_decl_kind_str(kind: VariableDeclarationKind) -> &'static str {
    match kind {
        VariableDeclarationKind::Var => "var",
        VariableDeclarationKind::Let => "let",
        VariableDeclarationKind::Const => "const",
        VariableDeclarationKind::Using => "using",
        VariableDeclarationKind::AwaitUsing => "await using",
    }
}

fn import_phase_tag(phase: Option<ImportPhase>) -> &'static str {
    match phase {
        None => "none",
        Some(ImportPhase::Source) => "source",
        Some(ImportPhase::Defer) => "defer",
    }
}

fn format_with_clause(
    with_clause: Option<&WithClause<'_>>,
    normalizer: &CodeNormalizer<'_>,
) -> String {
    with_clause
        .map(|w| normalizer.normalize_span(w.span))
        .unwrap_or_default()
}

fn class_has_side_effect_features(class: &Class<'_>) -> bool {
    if class.declare {
        return false;
    }
    if !class.decorators.is_empty() {
        return true;
    }
    if class
        .heritage_expression()
        .is_some_and(|expr| !is_pure_expr(expr))
    {
        return true;
    }
    class.body.body.iter().any(|elem| match elem {
        ClassElement::StaticBlock(_) => true,
        ClassElement::PropertyDefinition(prop) => {
            !prop.decorators.is_empty()
                || (prop.key.is_computed()
                    && prop.key.as_expression().is_none_or(|e| !is_pure_expr(e)))
                || (prop.r#static && prop.value.as_ref().is_some_and(|v| !is_pure_expr(v)))
        }
        ClassElement::MethodDefinition(method) => {
            !method.decorators.is_empty()
                || (method.key.is_computed()
                    && method.key.as_expression().is_none_or(|e| !is_pure_expr(e)))
        }
        ClassElement::AccessorProperty(acc) => {
            !acc.decorators.is_empty()
                || (acc.key.is_computed()
                    && acc.key.as_expression().is_none_or(|e| !is_pure_expr(e)))
                || (acc.r#static && acc.value.as_ref().is_some_and(|v| !is_pure_expr(v)))
        }
        ClassElement::TSIndexSignature(_) => false,
    })
}

fn pattern_has_side_effects(pattern: &BindingPattern<'_>) -> bool {
    match pattern {
        BindingPattern::BindingIdentifier(_) => false,
        BindingPattern::ObjectPattern(obj) => {
            obj.properties.iter().any(|prop| {
                (prop.key.is_computed()
                    && prop.key.as_expression().is_none_or(|e| !is_pure_expr(e)))
                    || pattern_has_side_effects(&prop.value)
            }) || obj
                .rest
                .as_ref()
                .is_some_and(|rest| pattern_has_side_effects(&rest.argument))
        }
        BindingPattern::ArrayPattern(arr) => {
            arr.elements.iter().any(|elem| {
                elem.as_binding_pattern()
                    .is_some_and(pattern_has_side_effects)
            }) || arr
                .rest
                .as_ref()
                .is_some_and(|rest| pattern_has_side_effects(&rest.argument))
        }
        BindingPattern::AssignmentPattern(assign) => {
            pattern_has_side_effects(&assign.left) || !is_pure_expr(&assign.right)
        }
    }
}

fn variable_declaration_has_side_effects(var_decl: &VariableDeclaration<'_>) -> bool {
    if var_decl.declare {
        return false;
    }
    if matches!(
        var_decl.kind,
        VariableDeclarationKind::Using | VariableDeclarationKind::AwaitUsing
    ) {
        return true;
    }
    var_decl.declarations.iter().any(|declarator| {
        pattern_has_side_effects(&declarator.id)
            || declarator
                .init
                .as_ref()
                .is_some_and(|init| !is_pure_expr(init))
    })
}

fn enum_has_side_effects(enum_decl: &TSEnumDeclaration<'_>) -> bool {
    if enum_decl.declare {
        return false;
    }
    enum_decl.body.members.iter().any(|m| {
        m.initializer
            .as_ref()
            .is_some_and(|expr| !is_pure_expr(expr))
    })
}

fn ts_namespace_has_side_effects(ns: &TSNamespaceDeclaration<'_>) -> bool {
    if ns.declare {
        return false;
    }
    ts_namespace_body_has_side_effects(&ns.body)
}

fn ts_namespace_body_has_side_effects(body: &TSNamespaceDeclarationBody<'_>) -> bool {
    match body {
        TSNamespaceDeclarationBody::TSNamespaceDeclaration(inner) => {
            ts_namespace_has_side_effects(inner)
        }
        TSNamespaceDeclarationBody::TSModuleBlock(block) => {
            block.body.iter().any(statement_has_side_effects)
        }
    }
}

fn statement_has_side_effects(stmt: &Statement<'_>) -> bool {
    match stmt {
        Statement::ImportDeclaration(_)
        | Statement::ExportNamedDeclaration(_)
        | Statement::ExportFromDeclaration(_)
        | Statement::ExportAllDeclaration(_)
        | Statement::EmptyStatement(_)
        | Statement::TSTypeAliasDeclaration(_)
        | Statement::TSInterfaceDeclaration(_)
        | Statement::TSNamespaceExportDeclaration(_)
        | Statement::TSExternalModuleDeclaration(_)
        | Statement::TSGlobalDeclaration(_) => false,
        Statement::TSImportEqualsDeclaration(decl) => {
            !decl.import_kind.is_type() && decl.module_reference.is_external()
        }
        Statement::ExportDeclaration(decl) => declaration_has_side_effects(&decl.declaration),
        Statement::ExportDefaultDeclaration(decl) => match &decl.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(_)
            | ExportDefaultDeclarationKind::TSInterfaceDeclaration(_)
            | ExportDefaultDeclarationKind::Identifier(_) => false,
            ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                class_has_side_effect_features(class)
            }
            _ => decl
                .declaration
                .as_expression()
                .is_none_or(|expr| !is_pure_expr(expr)),
        },
        Statement::FunctionDeclaration(_) => false,
        Statement::ClassDeclaration(class) => class_has_side_effect_features(class),
        Statement::VariableDeclaration(var_decl) => variable_declaration_has_side_effects(var_decl),
        Statement::TSEnumDeclaration(enum_decl) => enum_has_side_effects(enum_decl),
        Statement::TSNamespaceDeclaration(ns_decl) => ts_namespace_has_side_effects(ns_decl),
        Statement::TSExportAssignment(assign) => !is_pure_expr(&assign.expression),
        _ => true,
    }
}

fn declaration_has_side_effects(decl: &Declaration<'_>) -> bool {
    match decl {
        Declaration::VariableDeclaration(var_decl) => {
            variable_declaration_has_side_effects(var_decl)
        }
        Declaration::FunctionDeclaration(_)
        | Declaration::TSTypeAliasDeclaration(_)
        | Declaration::TSInterfaceDeclaration(_)
        | Declaration::TSExternalModuleDeclaration(_)
        | Declaration::TSGlobalDeclaration(_) => false,
        Declaration::ClassDeclaration(class) => class_has_side_effect_features(class),
        Declaration::TSEnumDeclaration(enum_decl) => enum_has_side_effects(enum_decl),
        Declaration::TSNamespaceDeclaration(ns_decl) => ts_namespace_has_side_effects(ns_decl),
        Declaration::TSImportEqualsDeclaration(import_decl) => {
            !import_decl.import_kind.is_type() && import_decl.module_reference.is_external()
        }
    }
}

fn is_pure_expr(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::Identifier(_)
        | Expression::ThisExpression(_)
        | Expression::ImportMeta(_)
        | Expression::ArrowFunctionExpression(_)
        | Expression::FunctionExpression(_) => true,
        Expression::TemplateLiteral(tpl) => tpl.expressions.iter().all(is_pure_expr),
        Expression::ClassExpression(class) => !class_has_side_effect_features(class),
        Expression::ArrayExpression(arr) => arr.elements.iter().all(|elem| match elem {
            ArrayExpressionElement::Elision(_) => true,
            ArrayExpressionElement::SpreadElement(_) => false,
            _ => elem.as_expression().is_some_and(is_pure_expr),
        }),
        Expression::ObjectExpression(obj) => obj.properties.iter().all(|prop| match prop {
            ObjectPropertyKind::ObjectProperty(p) => {
                (!p.key.is_computed() || p.key.as_expression().is_some_and(is_pure_expr))
                    && is_pure_expr(&p.value)
            }
            ObjectPropertyKind::MethodProperty(m) => {
                !m.key.is_computed() || m.key.as_expression().is_some_and(is_pure_expr)
            }
            ObjectPropertyKind::SpreadProperty(_) => false,
        }),
        Expression::ParenthesizedExpression(e) => is_pure_expr(&e.expression),
        Expression::TSAsExpression(e) => is_pure_expr(&e.expression),
        Expression::TSSatisfiesExpression(e) => is_pure_expr(&e.expression),
        Expression::TSTypeAssertion(e) => is_pure_expr(&e.expression),
        Expression::TSNonNullExpression(e) => is_pure_expr(&e.expression),
        Expression::TSInstantiationExpression(e) => is_pure_expr(&e.expression),
        Expression::UnaryExpression(u) => !u.operator.is_delete() && is_pure_expr(&u.argument),
        Expression::BinaryExpression(b) => is_pure_expr(&b.left) && is_pure_expr(&b.right),
        Expression::LogicalExpression(l) => is_pure_expr(&l.left) && is_pure_expr(&l.right),
        Expression::ConditionalExpression(c) => {
            is_pure_expr(&c.test) && is_pure_expr(&c.consequent) && is_pure_expr(&c.alternate)
        }
        Expression::SequenceExpression(s) => s.expressions.iter().all(is_pure_expr),
        _ => false,
    }
}

fn class_full_span(class: &Class<'_>) -> Span {
    let mut start = class.span.start;
    let mut end = class.span.end;
    for dec in &class.decorators {
        start = start.min(dec.span.start);
        end = end.max(dec.span.end);
    }
    Span::new(start, end)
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

fn collect_binding_names(pattern: &BindingPattern<'_>, names: &mut Vec<String>) {
    match pattern {
        BindingPattern::BindingIdentifier(id) => {
            names.push(id.name.to_string());
        }
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_binding_names(&prop.value, names);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_names(&rest.argument, names);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in &arr.elements {
                if let Some(pat) = elem.as_binding_pattern() {
                    collect_binding_names(pat, names);
                }
            }
            if let Some(rest) = &arr.rest {
                collect_binding_names(&rest.argument, names);
            }
        }
        BindingPattern::AssignmentPattern(assign) => {
            collect_binding_names(&assign.left, names);
        }
    }
}

/// Returns the SFC source with `<script ...>...</script>` bodies removed while preserving
/// `<template>`, `<style>`, and `<script ...>` tag markup so non-script edits are detected.
fn sfc_non_script_content(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut pos = 0usize;

    while pos < len {
        if bytes[pos] != b'<' {
            match source[pos..].find('<') {
                Some(offset) => {
                    out.push_str(&source[pos..pos + offset]);
                    pos += offset;
                }
                None => {
                    out.push_str(&source[pos..]);
                    break;
                }
            }
        }

        if source[pos..].starts_with("<!--") {
            match source[pos + 4..].find("-->") {
                Some(end_rel) => {
                    let end = pos + 4 + end_rel + 3;
                    out.push_str(&source[pos..end]);
                    pos = end;
                    continue;
                }
                None => {
                    out.push_str(&source[pos..]);
                    break;
                }
            }
        }

        if len - pos >= 7
            && bytes[pos..pos + 7].eq_ignore_ascii_case(b"<script")
            && (pos + 7 == len
                || bytes[pos + 7].is_ascii_whitespace()
                || bytes[pos + 7] == b'>'
                || bytes[pos + 7] == b'/')
            && let Some((tag_end, self_closing)) = find_html_tag_end(source, pos + 7)
        {
            out.push_str(&source[pos..=tag_end]);
            if self_closing {
                pos = tag_end + 1;
                continue;
            }
            let body_start = tag_end + 1;
            if let Some((_, close_tag_end)) = find_closing_script_tag(source, body_start) {
                out.push_str("</script>");
                pos = close_tag_end + 1;
            } else {
                break;
            }
            continue;
        }

        out.push('<');
        pos += 1;
    }

    out
}

/// Returns `true` if the SFC contains a `<script setup>` (Vue) or non-module `<script>` (Svelte)
/// whose top-level bindings are implicitly consumed by the template.
fn sfc_has_implicit_template_script(source: &str, path: &Path) -> bool {
    let is_svelte = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svelte"));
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
            && let Some((tag_end, self_closing)) = find_html_tag_end(source, pos + 7)
        {
            let attrs = &source[pos + 7..tag_end];
            if has_html_attr(attrs, "setup") {
                return true;
            }
            if is_svelte && !has_html_attr(attrs, "module") && !has_html_attr(attrs, "context") {
                return true;
            }
            if self_closing {
                pos = tag_end + 1;
            } else if let Some((_, close_tag_end)) = find_closing_script_tag(source, tag_end + 1) {
                pos = close_tag_end + 1;
            } else {
                break;
            }
            continue;
        }
        pos += 1;
    }

    false
}

fn has_html_attr(attrs: &str, target: &str) -> bool {
    attrs.split_whitespace().any(|token| {
        let name = token
            .split('=')
            .next()
            .unwrap_or(token)
            .trim_end_matches('/');
        name.eq_ignore_ascii_case(target)
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ts_path() -> PathBuf {
        PathBuf::from("utils.ts")
    }

    fn named(items: &[&str]) -> ChangedSymbols {
        ChangedSymbols::Named(items.iter().map(|s| (*s).to_string()).collect())
    }

    #[test]
    fn test_identical_source_returns_none() {
        let src =
            "export function helperA() { return 1; }\nexport function helperB() { return 2; }";
        assert_eq!(
            diff_exported_symbols(src, src, &ts_path()),
            ChangedSymbols::None
        );
    }

    #[test]
    fn test_change_helper_b_does_not_affect_helper_a() {
        let old = r#"
export function helperA() {
  return 1;
}
export function helperB() {
  return 2;
}
"#;
        let new = r#"
export function helperA() {
  return 1;
}
export function helperB() {
  return 42;
}
"#;
        assert_eq!(
            diff_exported_symbols(old, new, &ts_path()),
            named(&["helperB"])
        );
    }

    #[test]
    fn test_change_shared_internal_common() {
        let old = r#"
function common(x: number) {
  return x + 1;
}
export function helperA() {
  return common(10);
}
export function helperB() {
  return common(20);
}
export function helperC() {
  return 99;
}
"#;
        let new = r#"
function common(x: number) {
  return x + 2;
}
export function helperA() {
  return common(10);
}
export function helperB() {
  return common(20);
}
export function helperC() {
  return 99;
}
"#;
        assert_eq!(
            diff_exported_symbols(old, new, &ts_path()),
            named(&["helperA", "helperB"])
        );
    }

    #[test]
    fn test_transitive_internal_chain() {
        let old = r#"
function leaf() {
  return 1;
}
function mid() {
  return leaf() * 2;
}
export function helperA() {
  return mid() + 3;
}
export function helperB() {
  return 100;
}
"#;
        let new = r#"
function leaf() {
  return 99;
}
function mid() {
  return leaf() * 2;
}
export function helperA() {
  return mid() + 3;
}
export function helperB() {
  return 100;
}
"#;
        assert_eq!(
            diff_exported_symbols(old, new, &ts_path()),
            named(&["helperA"])
        );
    }

    #[test]
    fn test_mutual_recursion_cycle_guard() {
        let old = r#"
function ping(n: number): number {
  return n <= 0 ? 0 : pong(n - 1);
}
function pong(n: number): number {
  return n <= 0 ? 1 : ping(n - 1);
}
export function entry(n: number) {
  return ping(n);
}
export function unrelated() {
  return 0;
}
"#;
        let new = r#"
function ping(n: number): number {
  return n <= 0 ? 0 : pong(n - 1);
}
function pong(n: number): number {
  return n <= 0 ? 2 : ping(n - 1);
}
export function entry(n: number) {
  return ping(n);
}
export function unrelated() {
  return 0;
}
"#;
        assert_eq!(
            diff_exported_symbols(old, new, &ts_path()),
            named(&["entry"])
        );
    }

    #[test]
    fn test_comment_and_whitespace_only_edits_return_none() {
        let old = r#"
export function helperA(a: number, b: number) {
  return a + b;
}
export const greeting = "hello   world";
export const pattern = /foo  bar/g;
export const tmpl = `a  ${1 + 2}  b`;
"#;
        let new = r#"
// Top-level doc comment
export function helperA(
  a: number, /* first arg */
  b: number // second arg
) {
  /* compute sum */
  return a+b;
}

export const greeting = "hello   world"; // trailing comment
export const pattern = /foo  bar/g;
export const tmpl = `a  ${ /* inline */ 1   +   2 }  b`;
"#;
        assert_eq!(
            diff_exported_symbols(old, new, &ts_path()),
            ChangedSymbols::None
        );
    }

    #[test]
    fn test_whitespace_inside_literals_is_detected() {
        let old = r#"
export const greeting = "hello   world";
export const pattern = /foo  bar/g;
export const tmpl = `a  ${1 + 2}  b`;
export const unchanged = 1;
"#;
        let new = r#"
export const greeting = "hello world";
export const pattern = /foo bar/g;
export const tmpl = `a ${1 + 2} b`;
export const unchanged = 1;
"#;
        assert_eq!(
            diff_exported_symbols(old, new, &ts_path()),
            named(&["greeting", "pattern", "tmpl"])
        );
    }

    #[test]
    fn test_add_and_remove_exports() {
        let old = r#"
export function keep() { return 1; }
export function removed() { return 2; }
"#;
        let new = r#"
export function keep() { return 1; }
export function added() { return 3; }
"#;
        assert_eq!(
            diff_exported_symbols(old, new, &ts_path()),
            named(&["removed", "added"])
        );
    }

    #[test]
    fn test_change_export_default_expression_and_identifier() {
        // Direct expression default export referencing a local helper
        let old_expr = r#"
const factor = 2;
export function helperA() { return 1; }
export default (x: number) => x * factor;
"#;
        let new_expr = r#"
const factor = 3;
export function helperA() { return 1; }
export default (x: number) => x * factor;
"#;
        assert_eq!(
            diff_exported_symbols(old_expr, new_expr, &ts_path()),
            named(&["default"])
        );

        // Identifier default export
        let old_ident = r#"
function main() { return "old"; }
export function helperA() { return 1; }
export default main;
"#;
        let new_ident = r#"
function main() { return "new"; }
export function helperA() { return 1; }
export default main;
"#;
        assert_eq!(
            diff_exported_symbols(old_ident, new_ident, &ts_path()),
            named(&["default"])
        );
    }

    #[test]
    fn test_change_import_used_only_by_helper_a() {
        let old = r#"
import { foo } from './foo';
import { bar } from './bar';

export function helperA() {
  return foo();
}
export function helperB() {
  return bar();
}
"#;
        let new = r#"
import { foo } from './foo-v2';
import { bar } from './bar';

export function helperA() {
  return foo();
}
export function helperB() {
  return bar();
}
"#;
        assert_eq!(
            diff_exported_symbols(old, new, &ts_path()),
            named(&["helperA"])
        );

        // Changing only one specifier in a shared import statement
        let old_multi = r#"
import { foo, bar } from './mod';
export function helperA() { return foo(); }
export function helperB() { return bar(); }
"#;
        let new_multi = r#"
import { fooV2 as foo, bar } from './mod';
export function helperA() { return foo(); }
export function helperB() { return bar(); }
"#;
        assert_eq!(
            diff_exported_symbols(old_multi, new_multi, &ts_path()),
            named(&["helperA"])
        );
    }

    #[test]
    fn test_top_level_side_effect_statement_returns_all() {
        let old = r#"
console.log("boot v1");
export function helperA() { return 1; }
"#;
        let new = r#"
console.log("boot v2");
export function helperA() { return 1; }
"#;
        assert_eq!(
            diff_exported_symbols(old, new, &ts_path()),
            ChangedSymbols::All
        );

        // Bare side-effect import added
        let old_imp = "export function helperA() { return 1; }";
        let new_imp = "import './polyfill';\nexport function helperA() { return 1; }";
        assert_eq!(
            diff_exported_symbols(old_imp, new_imp, &ts_path()),
            ChangedSymbols::All
        );

        // Helper transitively called by top-level side-effect statement changes
        let old_indirect = r#"
function setupValue() { return 1; }
registerGlobal(setupValue());
export function helperA() { return 1; }
"#;
        let new_indirect = r#"
function setupValue() { return 2; }
registerGlobal(setupValue());
export function helperA() { return 1; }
"#;
        assert_eq!(
            diff_exported_symbols(old_indirect, new_indirect, &ts_path()),
            ChangedSymbols::All
        );

        // Decorated class / static block change returns All
        let old_cls = r#"
export class Store {
  static { init(1); }
}
export function helperA() { return 1; }
"#;
        let new_cls = r#"
export class Store {
  static { init(2); }
}
export function helperA() { return 1; }
"#;
        assert_eq!(
            diff_exported_symbols(old_cls, new_cls, &ts_path()),
            ChangedSymbols::All
        );
    }

    #[test]
    fn test_export_all_changes_return_all() {
        let old = r#"
export * from './a';
export function helperA() { return 1; }
"#;
        let new = r#"
export * from './a';
export * from './b';
export function helperA() { return 1; }
"#;
        assert_eq!(
            diff_exported_symbols(old, new, &ts_path()),
            ChangedSymbols::All
        );

        // Named namespace re-export (`export * as ns`) is scoped to `ns`
        let old_ns = r#"
export * as ns from './a';
export function helperA() { return 1; }
"#;
        let new_ns = r#"
export * as ns from './b';
export function helperA() { return 1; }
"#;
        assert_eq!(
            diff_exported_symbols(old_ns, new_ns, &ts_path()),
            named(&["ns"])
        );
    }

    #[test]
    fn test_syntax_error_fallback_returns_all() {
        let valid = "export function helperA() { return 1; }";
        let broken = "export function helperA( { return 1; }";

        assert_eq!(
            diff_exported_symbols(valid, broken, &ts_path()),
            ChangedSymbols::All
        );
        assert_eq!(
            diff_exported_symbols(broken, valid, &ts_path()),
            ChangedSymbols::All
        );
    }

    #[test]
    fn test_reexport_named_from_module() {
        let old = r#"
export { a, b } from './mod';
export function local() { return 1; }
"#;
        let new = r#"
export { a, c as b } from './mod';
export function local() { return 1; }
"#;
        assert_eq!(diff_exported_symbols(old, new, &ts_path()), named(&["b"]));
    }

    #[test]
    fn test_shadowed_local_variable_no_false_dependency() {
        let old = r#"
const x = 1;
export function helperA() {
  const x = 100;
  return x;
}
export function helperB() {
  return x;
}
"#;
        let new = r#"
const x = 2;
export function helperA() {
  const x = 100;
  return x;
}
export function helperB() {
  return x;
}
"#;
        assert_eq!(
            diff_exported_symbols(old, new, &ts_path()),
            named(&["helperB"])
        );
    }

    #[test]
    fn test_typescript_type_dependency_and_overloads() {
        let old = r#"
interface InternalOpts {
  retries: number;
}
export function run(opts: InternalOpts): number {
  return opts.retries;
}
export function other(): number {
  return 1;
}
"#;
        let new = r#"
interface InternalOpts {
  retries: number;
  timeout?: number;
}
export function run(opts: InternalOpts): number {
  return opts.retries;
}
export function other(): number {
  return 1;
}
"#;
        assert_eq!(diff_exported_symbols(old, new, &ts_path()), named(&["run"]));

        // Function overload signature change
        let old_ov = r#"
export function parse(x: string): number;
export function parse(x: number): string;
export function parse(x: string | number) { return x; }
export const keep = 1;
"#;
        let new_ov = r#"
export function parse(x: string): boolean;
export function parse(x: number): string;
export function parse(x: string | number) { return x; }
export const keep = 1;
"#;
        assert_eq!(
            diff_exported_symbols(old_ov, new_ov, &ts_path()),
            named(&["parse"])
        );
    }

    #[test]
    fn test_jsx_in_js_file_and_vue_sfc() {
        let js_path = PathBuf::from("Comp.js");
        let old_js = r#"
export function ButtonA() { return <button>A</button>; }
export function ButtonB() { return <button>B</button>; }
"#;
        let new_js = r#"
export function ButtonA() { return <button>A</button>; }
export function ButtonB() { return <button>B2</button>; }
"#;
        assert_eq!(
            diff_exported_symbols(old_js, new_js, &js_path),
            named(&["ButtonB"])
        );

        let vue_path = PathBuf::from("App.vue");
        let old_vue = r#"
<template><div>hi</div></template>
<script lang="ts">
export function helperA() { return 1; }
export function helperB() { return 2; }
export default { name: 'App' };
</script>
"#;
        let new_vue_script = r#"
<template><div>hi</div></template>
<script lang="ts">
export function helperA() { return 1; }
export function helperB() { return 3; }
export default { name: 'App' };
</script>
"#;
        assert_eq!(
            diff_exported_symbols(old_vue, new_vue_script, &vue_path),
            named(&["helperB"])
        );

        let new_vue_tpl = r#"
<template><div>hello</div></template>
<script lang="ts">
export function helperA() { return 1; }
export function helperB() { return 2; }
export default { name: 'App' };
</script>
"#;
        assert_eq!(
            diff_exported_symbols(old_vue, new_vue_tpl, &vue_path),
            ChangedSymbols::All
        );
    }

    #[test]
    fn test_asi_line_breaks_are_detected() {
        let cases: &[(&str, &str, &str, &str)] = &[
            (
                "return number",
                "export function f() { return 1; }\nexport function other() { return 0; }",
                "export function f() { return\n1; }\nexport function other() { return 0; }",
                "f",
            ),
            (
                "return parenthesized",
                "export function f() { return (1); }\nexport function other() { return 0; }",
                "export function f() { return\n(1); }\nexport function other() { return 0; }",
                "f",
            ),
            (
                "return object literal",
                "export function f() { return { a: 1 }; }\nexport function other() { return 0; }",
                "export function f() { return\n{ a: 1 }; }\nexport function other() { return 0; }",
                "f",
            ),
            (
                "break label",
                "export function f(lbl: number) { lbl: while (true) { break lbl; } }\nexport function other() { return 0; }",
                "export function f(lbl: number) { lbl: while (true) { break\nlbl; } }\nexport function other() { return 0; }",
                "f",
            ),
            (
                "continue label",
                "export function f(lbl: number) { lbl: while (true) { continue lbl; } }\nexport function other() { return 0; }",
                "export function f(lbl: number) { lbl: while (true) { continue\nlbl; } }\nexport function other() { return 0; }",
                "f",
            ),
            (
                "yield value",
                "export function* g() { yield 1; }\nexport function other() { return 0; }",
                "export function* g() { yield\n1; }\nexport function other() { return 0; }",
                "g",
            ),
            (
                "postfix vs prefix increment",
                "export function f(a: number, b: number) { a++\nb\nreturn a + b; }\nexport function other() { return 0; }",
                "export function f(a: number, b: number) { a\n++\nb\nreturn a + b; }\nexport function other() { return 0; }",
                "f",
            ),
            (
                "async function vs expression",
                "export function f(async: number) { async function inner() { return 1; } return inner; }\nexport function other() { return 0; }",
                "export function f(async: number) { async\nfunction inner() { return 1; } return inner; }\nexport function other() { return 0; }",
                "f",
            ),
            (
                "return string literal",
                "export function f() { return \"ok\"; }\nexport function other() { return 0; }",
                "export function f() { return\n\"ok\"; }\nexport function other() { return 0; }",
                "f",
            ),
            (
                "return with multiline comment",
                "export function f() { return /* ok */ 1; }\nexport function other() { return 0; }",
                "export function f() { return /*\nok */ 1; }\nexport function other() { return 0; }",
                "f",
            ),
        ];

        for (label, old, new, expected_sym) in cases {
            assert_eq!(
                diff_exported_symbols(old, new, &ts_path()),
                named(&[expected_sym]),
                "ASI case failed: {label}"
            );
        }

        // Formatting-only newlines around prefix ++ or bare return should not cause false positives.
        let fmt_old = "export function f(b: number) { ++b; return }";
        let fmt_new = "export function f(b: number) {\n  ++b;\n  return\n}";
        assert_eq!(
            diff_exported_symbols(fmt_old, fmt_new, &ts_path()),
            ChangedSymbols::None
        );
    }

    #[test]
    fn test_jsx_text_whitespace_is_detected() {
        let tsx_path = PathBuf::from("Comp.tsx");
        let cases: &[(&str, &str, &str)] = &[
            (
                "space before expression",
                "export function Comp({ name }: { name: string }) { return <p>Hello {name}</p>; }\nexport function Other() { return <span />; }",
                "export function Comp({ name }: { name: string }) { return <p>Hello{name}</p>; }\nexport function Other() { return <span />; }",
            ),
            (
                "collapsed spaces in pre",
                "export function Comp() { return <pre>a  b</pre>; }\nexport function Other() { return <span />; }",
                "export function Comp() { return <pre>a b</pre>; }\nexport function Other() { return <span />; }",
            ),
            (
                "delimiter spacing in JSX text",
                "export function Comp() { return <p>a:b</p>; }\nexport function Other() { return <span />; }",
                "export function Comp() { return <p>a: b</p>; }\nexport function Other() { return <span />; }",
            ),
            (
                "leading and trailing text spaces",
                "export function Comp() { return <p> hello </p>; }\nexport function Other() { return <span />; }",
                "export function Comp() { return <p>hello</p>; }\nexport function Other() { return <span />; }",
            ),
        ];

        for (label, old, new) in cases {
            assert_eq!(
                diff_exported_symbols(old, new, &tsx_path),
                named(&["Comp"]),
                "JSX text case failed: {label}"
            );
        }
    }

    #[test]
    fn test_declaration_module_evaluation_side_effects_return_all() {
        let side_effect_cases: &[(&str, &str, &str)] = &[
            (
                "class static field initializer",
                "export class C { static x = register(1); }\nexport function helper() { return 1; }",
                "export class C { static x = register(2); }\nexport function helper() { return 1; }",
            ),
            (
                "class computed method key",
                "export class C { [key(1)]() {} }\nexport function helper() { return 1; }",
                "export class C { [key(2)]() {} }\nexport function helper() { return 1; }",
            ),
            (
                "class impure extends expression",
                "export class C extends getBase(1) {}\nexport function helper() { return 1; }",
                "export class C extends getBase(2) {}\nexport function helper() { return 1; }",
            ),
            (
                "non-exported impure const",
                "const _init = register(1);\nexport function helper() { return 1; }",
                "const _init = register(2);\nexport function helper() { return 1; }",
            ),
            (
                "exported impure const",
                "export const A = register(1);\nexport function helper() { return 1; }",
                "export const A = register(2);\nexport function helper() { return 1; }",
            ),
            (
                "non-exported namespace with side effect",
                "namespace NS { register(1); }\nexport function helper() { return 1; }",
                "namespace NS { register(2); }\nexport function helper() { return 1; }",
            ),
            (
                "exported namespace with side effect",
                "export namespace NS { register(1); }\nexport function helper() { return 1; }",
                "export namespace NS { register(2); }\nexport function helper() { return 1; }",
            ),
            (
                "non-exported enum with impure initializer",
                "enum E { A = register(1) }\nexport function helper() { return 1; }",
                "enum E { A = register(2) }\nexport function helper() { return 1; }",
            ),
            (
                "exported enum with impure initializer",
                "export enum E { A = register(1) }\nexport function helper() { return 1; }",
                "export enum E { A = register(2) }\nexport function helper() { return 1; }",
            ),
        ];

        for (label, old, new) in side_effect_cases {
            assert_eq!(
                diff_exported_symbols(old, new, &ts_path()),
                ChangedSymbols::All,
                "side-effect declaration case failed: {label}"
            );
        }

        // Pure class, enum, and namespace declarations remain selectively scoped.
        let old_pure_class = "export class Pure extends Base { static x = 1; m() { return 1; } }\nexport function helper() { return 1; }";
        let new_pure_class = "export class Pure extends Base { static x = 2; m() { return 1; } }\nexport function helper() { return 1; }";
        assert_eq!(
            diff_exported_symbols(old_pure_class, new_pure_class, &ts_path()),
            named(&["Pure"])
        );

        let old_pure_enum =
            "export enum PureEnum { A = 1 }\nexport function helper() { return 1; }";
        let new_pure_enum =
            "export enum PureEnum { A = 2 }\nexport function helper() { return 1; }";
        assert_eq!(
            diff_exported_symbols(old_pure_enum, new_pure_enum, &ts_path()),
            named(&["PureEnum"])
        );

        let old_pure_ns = "export namespace PureNS { export const x = 1; }\nexport function helper() { return 1; }";
        let new_pure_ns = "export namespace PureNS { export const x = 2; }\nexport function helper() { return 1; }";
        assert_eq!(
            diff_exported_symbols(old_pure_ns, new_pure_ns, &ts_path()),
            named(&["PureNS"])
        );
    }
}
