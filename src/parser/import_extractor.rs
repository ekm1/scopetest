use std::collections::{HashMap, HashSet};
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::AstKind;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::{Semantic, SemanticBuilder, SymbolId};
use oxc_span::{SourceType, Span};

use super::ParseError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImportType {
    StaticImport,
    DynamicImport,
    Require,
    ReExport,
    Mock,
    Worker,
    Glob,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportInfo {
    pub source: String,
    pub import_type: ImportType,
    /// Named imports (e.g., `{ Button, Input }` -> ["Button", "Input"])
    pub named_imports: Vec<String>,
    /// Type-only named imports (e.g., `{ type Foo }` or `import type { Foo }`)
    pub type_only_named_imports: Vec<String>,
    /// Whether this is a namespace import (`import * as X`) or whole-module import
    pub is_namespace: bool,
    /// Whether this has a default import
    pub has_default: bool,
    /// Whether this import/re-export is purely type-only
    pub is_type_only: bool,
    /// Source byte span `(start, end)`
    pub span: (u32, u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportEntryKind {
    ReExportNamed {
        source: String,
        local_name: String,
        is_type_only: bool,
    },
    LocalFromImport {
        source: String,
        imported_name: Option<String>,
        is_default_import: bool,
        is_namespace_import: bool,
    },
    LocalDeclaration,
    DefaultFromImport {
        source: String,
        imported_name: Option<String>,
        is_default_import: bool,
        is_namespace_import: bool,
    },
    DefaultLocal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportEntry {
    pub exported_name: String,
    pub kind: ExportEntryKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportAllEntry {
    pub source: String,
    pub exported_alias: Option<String>,
    pub is_type_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileExports {
    pub entries: Vec<ExportEntry>,
    pub export_alls: Vec<ExportAllEntry>,
    pub has_side_effects: bool,
    pub has_local_side_effects: bool,
    pub has_local_declarations: bool,
    pub side_effect_imports: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedFile {
    pub imports: Vec<ImportInfo>,
    pub exports: FileExports,
    pub warnings: Vec<String>,
    pub framework_assets: Vec<String>,
    /// The parser stopped at a syntax error; `imports` were read by scanning
    /// the source text instead (see [`scan_imports`]).
    pub recovered: bool,
}

#[derive(Debug, Clone)]
struct LocalImportBinding {
    source: String,
    imported_name: Option<String>,
    is_default_import: bool,
    is_namespace_import: bool,
}

#[derive(Debug, Clone)]
struct NamespaceImportRecord {
    import_idx: usize,
    local_name: String,
    local_span: Span,
}

struct ImportExportExtractor {
    imports: Vec<ImportInfo>,
    exports: FileExports,
    warnings: Vec<String>,
    framework_assets: Vec<String>,
    local_imports: HashMap<String, LocalImportBinding>,
    namespace_imports: Vec<NamespaceImportRecord>,
    captured_worker_url_spans: Vec<Span>,
    ts_module_depth: usize,
    extract_angular_assets: bool,
}

impl ImportExportExtractor {
    fn new(extract_angular_assets: bool) -> Self {
        Self {
            imports: Vec::new(),
            exports: FileExports::default(),
            warnings: Vec::new(),
            framework_assets: Vec::new(),
            local_imports: HashMap::new(),
            namespace_imports: Vec::new(),
            captured_worker_url_spans: Vec::new(),
            ts_module_depth: 0,
            extract_angular_assets,
        }
    }

    fn push_framework_asset(&mut self, raw: String) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        if !self
            .framework_assets
            .iter()
            .any(|existing| existing == trimmed)
        {
            if trimmed.len() == raw.len() {
                self.framework_assets.push(raw);
            } else {
                self.framework_assets.push(trimmed.to_string());
            }
        }
    }

    fn collect_top_level_local_imports(&mut self, program: &Program<'_>) {
        for stmt in &program.body {
            match stmt {
                Statement::ImportDeclaration(decl) => {
                    let Some(specifiers) = &decl.specifiers else {
                        continue;
                    };
                    let source = string_lit_to_string(&decl.source);
                    for spec in specifiers {
                        match spec {
                            ImportDeclarationSpecifier::ImportSpecifier(s) => {
                                self.local_imports.insert(
                                    s.local.name.to_string(),
                                    LocalImportBinding {
                                        source: source.clone(),
                                        imported_name: Some(module_export_name_to_string(
                                            &s.imported,
                                        )),
                                        is_default_import: false,
                                        is_namespace_import: false,
                                    },
                                );
                            }
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                                self.local_imports.insert(
                                    s.local.name.to_string(),
                                    LocalImportBinding {
                                        source: source.clone(),
                                        imported_name: None,
                                        is_default_import: true,
                                        is_namespace_import: false,
                                    },
                                );
                            }
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                                self.local_imports.insert(
                                    s.local.name.to_string(),
                                    LocalImportBinding {
                                        source: source.clone(),
                                        imported_name: None,
                                        is_default_import: false,
                                        is_namespace_import: true,
                                    },
                                );
                            }
                        }
                    }
                }
                Statement::TSImportEqualsDeclaration(decl) => {
                    if let TSModuleReference::ExternalModuleReference(ext) = &decl.module_reference
                    {
                        self.local_imports.insert(
                            decl.id.name.to_string(),
                            LocalImportBinding {
                                source: string_lit_to_string(&ext.expression),
                                imported_name: None,
                                is_default_import: false,
                                is_namespace_import: true,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn push_whole_module_import(&mut self, source: String, import_type: ImportType, span: Span) {
        self.imports.push(ImportInfo {
            source,
            import_type,
            named_imports: Vec::new(),
            type_only_named_imports: Vec::new(),
            is_namespace: true,
            has_default: false,
            is_type_only: false,
            span: (span.start, span.end),
        });
    }

    fn narrow_namespaces(&mut self, semantic: &Semantic<'_>) {
        for ns in &self.namespace_imports {
            let Some(symbol_id) = resolve_namespace_symbol(semantic, ns) else {
                continue;
            };
            if let Some(names) = narrow_namespace_symbol(semantic, symbol_id) {
                self.imports[ns.import_idx].named_imports = names;
                self.imports[ns.import_idx].is_namespace = false;
            }
        }
    }

    fn extract_call_import(&mut self, call: &CallExpression<'_>) {
        if let Expression::Identifier(ident) = call.callee.get_inner_expression()
            && ident.name == "require"
        {
            if let Some(arg) = call.arguments.first() {
                if let Some(source) = extract_static_string_arg(arg) {
                    self.push_whole_module_import(source, ImportType::Require, call.span);
                } else {
                    self.warnings.push(format!(
                        "Dynamic require with non-static specifier at byte {} cannot be statically resolved; consider --coverage-map",
                        call.span.start
                    ));
                }
            }
            return;
        }

        let Some(MemberExpression::StaticMemberExpression(member)) = call.callee.get_member_expr()
        else {
            return;
        };

        match member.object.get_inner_expression() {
            Expression::Identifier(obj) if obj.name == "require" => {
                let prop = member.property.name.as_str();
                if prop == "resolve"
                    && let Some(source) = call.arguments.first().and_then(extract_static_string_arg)
                {
                    self.push_whole_module_import(source, ImportType::Require, call.span);
                } else if prop == "context"
                    && let Some(source) = call.arguments.first().and_then(extract_static_string_arg)
                {
                    self.push_whole_module_import(source, ImportType::Glob, call.span);
                }
            }
            Expression::Identifier(obj) if obj.name == "jest" => {
                if matches!(
                    member.property.name.as_str(),
                    "mock"
                        | "doMock"
                        | "unmock"
                        | "dontMock"
                        | "setMock"
                        | "requireActual"
                        | "requireMock"
                ) && let Some(source) =
                    call.arguments.first().and_then(extract_static_string_arg)
                {
                    self.push_whole_module_import(source, ImportType::Mock, call.span);
                }
            }
            Expression::Identifier(obj) if obj.name == "vi" => {
                if matches!(
                    member.property.name.as_str(),
                    "mock" | "doMock" | "unmock" | "importActual" | "importMock"
                ) && let Some(source) =
                    call.arguments.first().and_then(extract_static_string_arg)
                {
                    self.push_whole_module_import(source, ImportType::Mock, call.span);
                }
            }
            Expression::ImportMeta(_) if member.property.name == "glob" => {
                let Some(arg0) = call.arguments.first().and_then(|a| a.as_expression()) else {
                    return;
                };
                if let Some(source) = extract_static_string_expr(arg0) {
                    self.push_whole_module_import(source, ImportType::Glob, call.span);
                } else if let Expression::ArrayExpression(arr) = arg0.get_inner_expression() {
                    for elem in &arr.elements {
                        if let Some(source) =
                            elem.as_expression().and_then(extract_static_string_expr)
                        {
                            self.push_whole_module_import(source, ImportType::Glob, call.span);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

impl<'a> Visit<'a> for ImportExportExtractor {
    fn visit_program(&mut self, it: &Program<'a>) {
        self.collect_top_level_local_imports(it);
        if it.body.iter().any(statement_has_side_effects) {
            self.exports.has_local_side_effects = true;
            self.exports.has_side_effects = true;
        }
        walk::walk_program(self, it);
    }

    fn visit_ts_module_block(&mut self, it: &TSModuleBlock<'a>) {
        self.ts_module_depth += 1;
        walk::walk_ts_module_block(self, it);
        self.ts_module_depth -= 1;
    }

    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        let source = string_lit_to_string(&it.source);
        let is_decl_type_only = it.import_kind.is_type();
        let mut named_imports = Vec::new();
        let mut type_only_named_imports = Vec::new();
        let mut is_namespace = false;
        let mut has_default = false;
        let mut namespace_record: Option<(String, Span)> = None;

        if let Some(specifiers) = &it.specifiers {
            for spec in specifiers {
                match spec {
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        let imported_name = module_export_name_to_string(&s.imported);
                        if is_decl_type_only || s.import_kind.is_type() {
                            type_only_named_imports.push(imported_name);
                        } else {
                            named_imports.push(imported_name);
                        }
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {
                        has_default = true;
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                        is_namespace = true;
                        if !is_decl_type_only {
                            namespace_record = Some((ns.local.name.to_string(), ns.local.span));
                        }
                    }
                }
            }
        } else if self.ts_module_depth == 0 {
            self.exports.side_effect_imports.push(source.clone());
            self.exports.has_side_effects = true;
        }

        let is_type_only = is_decl_type_only
            || (it.specifiers.as_ref().is_some_and(|s| !s.is_empty())
                && named_imports.is_empty()
                && !has_default
                && !is_namespace
                && !type_only_named_imports.is_empty());

        let idx = self.imports.len();
        self.imports.push(ImportInfo {
            source,
            import_type: ImportType::StaticImport,
            named_imports,
            type_only_named_imports,
            is_namespace,
            has_default,
            is_type_only,
            span: (it.span.start, it.span.end),
        });

        if let Some((local_name, local_span)) = namespace_record {
            self.namespace_imports.push(NamespaceImportRecord {
                import_idx: idx,
                local_name,
                local_span,
            });
        }

        walk::walk_import_declaration(self, it);
    }

    fn visit_export_declaration(&mut self, it: &ExportDeclaration<'a>) {
        if self.ts_module_depth == 0 {
            if let Declaration::TSImportEqualsDeclaration(import_decl) = &it.declaration {
                if let TSModuleReference::ExternalModuleReference(ext) =
                    &import_decl.module_reference
                {
                    self.exports.entries.push(ExportEntry {
                        exported_name: import_decl.id.name.to_string(),
                        kind: ExportEntryKind::LocalFromImport {
                            source: string_lit_to_string(&ext.expression),
                            imported_name: None,
                            is_default_import: false,
                            is_namespace_import: true,
                        },
                    });
                } else {
                    self.exports.has_local_declarations = true;
                    self.exports.entries.push(ExportEntry {
                        exported_name: import_decl.id.name.to_string(),
                        kind: ExportEntryKind::LocalDeclaration,
                    });
                }
            } else {
                self.exports.has_local_declarations = true;
                for name in collect_declaration_names(&it.declaration) {
                    self.exports.entries.push(ExportEntry {
                        exported_name: name,
                        kind: ExportEntryKind::LocalDeclaration,
                    });
                }
            }
        }
        walk::walk_export_declaration(self, it);
    }

    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        if self.ts_module_depth == 0 {
            for spec in &it.specifiers {
                let local_name = module_export_name_to_string(&spec.local);
                let exported_name = module_export_name_to_string(&spec.exported);

                if let Some(binding) = self.local_imports.get(&local_name) {
                    self.exports.entries.push(ExportEntry {
                        exported_name,
                        kind: ExportEntryKind::LocalFromImport {
                            source: binding.source.clone(),
                            imported_name: binding.imported_name.clone(),
                            is_default_import: binding.is_default_import,
                            is_namespace_import: binding.is_namespace_import,
                        },
                    });
                } else {
                    self.exports.has_local_declarations = true;
                    self.exports.entries.push(ExportEntry {
                        exported_name,
                        kind: ExportEntryKind::LocalDeclaration,
                    });
                }
            }
        }
        walk::walk_export_named_declaration(self, it);
    }

    fn visit_export_from_declaration(&mut self, it: &ExportFromDeclaration<'a>) {
        let source = string_lit_to_string(&it.source);
        let is_decl_type_only = it.export_kind.is_type();
        let mut named_imports = Vec::new();
        let mut type_only_named_imports = Vec::new();

        for spec in &it.specifiers {
            let local_name = module_export_name_to_string(&spec.local);
            let exported_name = module_export_name_to_string(&spec.exported);
            let spec_is_type = is_decl_type_only || spec.export_kind.is_type();

            if spec_is_type {
                type_only_named_imports.push(local_name.clone());
            } else {
                named_imports.push(local_name.clone());
            }

            if self.ts_module_depth == 0 {
                self.exports.entries.push(ExportEntry {
                    exported_name,
                    kind: ExportEntryKind::ReExportNamed {
                        source: source.clone(),
                        local_name,
                        is_type_only: spec_is_type,
                    },
                });
            }
        }

        let is_type_only = is_decl_type_only
            || (!it.specifiers.is_empty()
                && named_imports.is_empty()
                && !type_only_named_imports.is_empty());

        self.imports.push(ImportInfo {
            source,
            import_type: ImportType::ReExport,
            named_imports,
            type_only_named_imports,
            is_namespace: false,
            has_default: false,
            is_type_only,
            span: (it.span.start, it.span.end),
        });

        walk::walk_export_from_declaration(self, it);
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        let source = string_lit_to_string(&it.source);
        let is_type_only = it.export_kind.is_type();

        self.imports.push(ImportInfo {
            source: source.clone(),
            import_type: ImportType::ReExport,
            named_imports: Vec::new(),
            type_only_named_imports: Vec::new(),
            is_namespace: true,
            has_default: false,
            is_type_only,
            span: (it.span.start, it.span.end),
        });

        if self.ts_module_depth == 0 {
            self.exports.export_alls.push(ExportAllEntry {
                source,
                exported_alias: it.exported.as_ref().map(module_export_name_to_string),
                is_type_only,
            });
        }

        walk::walk_export_all_declaration(self, it);
    }

    fn visit_export_default_declaration(&mut self, it: &ExportDefaultDeclaration<'a>) {
        if self.ts_module_depth == 0 {
            match &it.declaration {
                ExportDefaultDeclarationKind::Identifier(id) => {
                    let kind = match self.local_imports.get(id.name.as_str()) {
                        Some(binding) => ExportEntryKind::DefaultFromImport {
                            source: binding.source.clone(),
                            imported_name: binding.imported_name.clone(),
                            is_default_import: binding.is_default_import,
                            is_namespace_import: binding.is_namespace_import,
                        },
                        None => ExportEntryKind::DefaultLocal,
                    };
                    self.exports.entries.push(ExportEntry {
                        exported_name: "default".to_string(),
                        kind,
                    });
                }
                _ => {
                    self.exports.has_local_declarations = true;
                    self.exports.entries.push(ExportEntry {
                        exported_name: "default".to_string(),
                        kind: ExportEntryKind::DefaultLocal,
                    });
                }
            }
        }
        walk::walk_export_default_declaration(self, it);
    }

    fn visit_ts_import_equals_declaration(&mut self, it: &TSImportEqualsDeclaration<'a>) {
        if let TSModuleReference::ExternalModuleReference(ext) = &it.module_reference {
            self.imports.push(ImportInfo {
                source: string_lit_to_string(&ext.expression),
                import_type: ImportType::Require,
                named_imports: Vec::new(),
                type_only_named_imports: Vec::new(),
                is_namespace: true,
                has_default: false,
                is_type_only: it.import_kind.is_type(),
                span: (it.span.start, it.span.end),
            });
        }
        walk::walk_ts_import_equals_declaration(self, it);
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        if let Some(source) = extract_static_string_expr(&it.source) {
            self.push_whole_module_import(source, ImportType::DynamicImport, it.span);
        } else {
            self.warnings.push(format!(
                "Dynamic import with non-static specifier at byte {} cannot be statically resolved; consider --coverage-map",
                it.span.start
            ));
        }
        walk::walk_import_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        self.extract_call_import(it);
        walk::walk_call_expression(self, it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if let Some((source, url_span)) = extract_worker_url_source(it) {
            self.captured_worker_url_spans.push(url_span);
            self.push_whole_module_import(source, ImportType::Worker, it.span);
        } else if let Some(pos) = self
            .captured_worker_url_spans
            .iter()
            .position(|&s| s == it.span)
        {
            self.captured_worker_url_spans.swap_remove(pos);
        } else if let Some(source) = extract_import_meta_url_source(it) {
            self.push_whole_module_import(source, ImportType::DynamicImport, it.span);
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_decorator(&mut self, it: &Decorator<'a>) {
        if self.extract_angular_assets
            && let Expression::CallExpression(call) = it.expression.get_inner_expression()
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
                            self.push_framework_asset(val);
                        }
                    }
                    "styleUrls" => {
                        if let Expression::ArrayExpression(arr) = prop.value.get_inner_expression()
                        {
                            for elem in &arr.elements {
                                if let Some(val) =
                                    elem.as_expression().and_then(extract_static_string_expr)
                                {
                                    self.push_framework_asset(val);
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

fn resolve_namespace_symbol(
    semantic: &Semantic<'_>,
    ns: &NamespaceImportRecord,
) -> Option<SymbolId> {
    let scoping = semantic.scoping();
    if let Some(sid) = scoping
        .get_root_binding(ns.local_name.as_str().into())
        .filter(|&sid| scoping.symbol_span(sid) == ns.local_span)
    {
        return Some(sid);
    }
    scoping.symbol_ids().find(|&sid| {
        scoping.symbol_span(sid) == ns.local_span
            || scoping
                .symbol_redeclarations(sid)
                .iter()
                .any(|r| r.span == ns.local_span)
    })
}

fn narrow_namespace_symbol(semantic: &Semantic<'_>, symbol_id: SymbolId) -> Option<Vec<String>> {
    let scoping = semantic.scoping();
    let nodes = semantic.nodes();
    let mut collected_names = Vec::new();

    for &ref_id in scoping.get_resolved_reference_ids(symbol_id) {
        let reference = scoping.get_reference(ref_id);
        let parent_kind = nodes.parent_kind(reference.node_id());

        match parent_kind {
            AstKind::StaticMemberExpression(member) => {
                let Expression::Identifier(obj) = &member.object else {
                    return None;
                };
                if obj.reference_id.get() != Some(ref_id) {
                    return None;
                }
                collected_names.push(member.property.name.to_string());
            }
            AstKind::ComputedMemberExpression(member) => {
                let Expression::Identifier(obj) = &member.object else {
                    return None;
                };
                if obj.reference_id.get() != Some(ref_id) {
                    return None;
                }
                let Expression::StringLiteral(lit) = &member.expression else {
                    return None;
                };
                collected_names.push(string_lit_to_string(lit));
            }
            AstKind::VariableDeclarator(var_decl) => {
                let Some(Expression::Identifier(init_id)) = &var_decl.init else {
                    return None;
                };
                if init_id.reference_id.get() != Some(ref_id) {
                    return None;
                }
                let BindingPattern::ObjectPattern(obj_pat) = &var_decl.id else {
                    return None;
                };
                if obj_pat.rest.is_some() {
                    return None;
                }
                for prop in &obj_pat.properties {
                    match &prop.key {
                        PropertyKey::StaticIdentifier(id) => {
                            collected_names.push(id.name.to_string());
                        }
                        PropertyKey::StaticStringLiteral(lit) | PropertyKey::StringLiteral(lit) => {
                            collected_names.push(string_lit_to_string(lit));
                        }
                        _ => return None,
                    }
                }
            }
            AstKind::CallExpression(call) => {
                if !is_spyon_callee(&call.callee) || call.arguments.len() < 2 {
                    return None;
                }
                let Some(Expression::Identifier(arg0)) = call.arguments[0].as_expression() else {
                    return None;
                };
                if arg0.reference_id.get() != Some(ref_id) {
                    return None;
                }
                let Some(Expression::StringLiteral(prop_lit)) = call.arguments[1].as_expression()
                else {
                    return None;
                };
                collected_names.push(string_lit_to_string(prop_lit));
            }
            _ => return None,
        }
    }

    if collected_names.is_empty() {
        return None;
    }

    collected_names.sort();
    collected_names.dedup();
    Some(collected_names)
}

fn is_spyon_callee(callee: &Expression<'_>) -> bool {
    if let Expression::Identifier(id) = callee.get_inner_expression() {
        return id.name == "spyOn";
    }
    let Some(MemberExpression::StaticMemberExpression(member)) = callee.get_member_expr() else {
        return false;
    };
    member.property.name == "spyOn"
        && matches!(
            member.object.get_inner_expression(),
            Expression::Identifier(obj) if obj.name == "jest" || obj.name == "vi"
        )
}

fn extract_worker_url_source(expr: &NewExpression<'_>) -> Option<(String, Span)> {
    let Expression::Identifier(callee_id) = expr.callee.get_inner_expression() else {
        return None;
    };
    if callee_id.name != "Worker" {
        return None;
    }
    let arg0 = expr.arguments.first()?.as_expression()?;
    let Expression::NewExpression(url_new) = arg0.get_inner_expression() else {
        return None;
    };
    let source = extract_import_meta_url_source(url_new)?;
    Some((source, url_new.span))
}

fn extract_import_meta_url_source(expr: &NewExpression<'_>) -> Option<String> {
    let Expression::Identifier(url_id) = expr.callee.get_inner_expression() else {
        return None;
    };
    if url_id.name != "URL" || expr.arguments.len() < 2 {
        return None;
    }
    let arg1 = expr.arguments[1].as_expression()?;
    let Some(MemberExpression::StaticMemberExpression(meta_url)) = arg1.get_member_expr() else {
        return None;
    };
    if !matches!(
        meta_url.object.get_inner_expression(),
        Expression::ImportMeta(_)
    ) || meta_url.property.name != "url"
    {
        return None;
    }
    extract_static_string_arg(&expr.arguments[0])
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

fn property_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.to_string()),
        PropertyKey::StaticStringLiteral(lit) | PropertyKey::StringLiteral(lit) => {
            Some(string_lit_to_string(lit))
        }
        _ => None,
    }
}

fn extract_static_string_arg(arg: &Argument<'_>) -> Option<String> {
    arg.as_expression().and_then(extract_static_string_expr)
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

fn module_export_name_to_string(name: &ModuleExportName<'_>) -> String {
    match name {
        ModuleExportName::IdentifierName(id) => id.name.to_string(),
        ModuleExportName::IdentifierReference(id) => id.name.to_string(),
        ModuleExportName::StringLiteral(lit) => string_lit_to_string(lit),
    }
}

fn collect_declaration_names(decl: &Declaration<'_>) -> Vec<String> {
    let mut names = Vec::new();
    match decl {
        Declaration::VariableDeclaration(var_decl) => {
            for declarator in &var_decl.declarations {
                collect_binding_names(&declarator.id, &mut names);
            }
        }
        Declaration::FunctionDeclaration(func_decl) => {
            if let Some(id) = &func_decl.id {
                names.push(id.name.to_string());
            }
        }
        Declaration::ClassDeclaration(class_decl) => {
            if let Some(id) = &class_decl.id {
                names.push(id.name.to_string());
            }
        }
        Declaration::TSTypeAliasDeclaration(type_decl) => {
            names.push(type_decl.id.name.to_string());
        }
        Declaration::TSInterfaceDeclaration(iface_decl) => {
            names.push(iface_decl.id.name.to_string());
        }
        Declaration::TSEnumDeclaration(enum_decl) => {
            names.push(enum_decl.id.name.to_string());
        }
        Declaration::TSNamespaceDeclaration(ns_decl) => {
            names.push(ns_decl.id.name.to_string());
        }
        Declaration::TSImportEqualsDeclaration(import_decl) => {
            names.push(import_decl.id.name.to_string());
        }
        Declaration::TSExternalModuleDeclaration(_) | Declaration::TSGlobalDeclaration(_) => {}
    }
    names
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
            ExportDefaultDeclarationKind::ClassDeclaration(class) => class_has_side_effects(class),
            _ => decl
                .declaration
                .as_expression()
                .is_none_or(|expr| !is_pure_expr(expr)),
        },
        Statement::FunctionDeclaration(_) => false,
        Statement::ClassDeclaration(class) => class_has_side_effects(class),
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
        Declaration::ClassDeclaration(class) => class_has_side_effects(class),
        Declaration::TSEnumDeclaration(enum_decl) => enum_has_side_effects(enum_decl),
        Declaration::TSNamespaceDeclaration(ns_decl) => ts_namespace_has_side_effects(ns_decl),
        Declaration::TSImportEqualsDeclaration(import_decl) => {
            !import_decl.import_kind.is_type() && import_decl.module_reference.is_external()
        }
    }
}

fn variable_declaration_has_side_effects(var_decl: &VariableDeclaration<'_>) -> bool {
    if var_decl.declare {
        return false;
    }
    var_decl.declarations.iter().any(|declarator| {
        pattern_has_side_effects(&declarator.id)
            || declarator
                .init
                .as_ref()
                .is_some_and(|init| !is_pure_expr(init))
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

fn class_has_side_effects(class: &Class<'_>) -> bool {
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
        Expression::ClassExpression(class) => !class_has_side_effects(class),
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

pub fn parse_file(path: &Path) -> Result<Vec<ImportInfo>, ParseError> {
    parse_file_full(path).map(|parsed| parsed.imports)
}

pub fn parse_source(source: &str, path: &Path) -> Result<Vec<ImportInfo>, ParseError> {
    parse_source_full(source, path).map(|parsed| parsed.imports)
}

pub fn parse_file_full(path: &Path) -> Result<ParsedFile, ParseError> {
    let source_text = std::fs::read_to_string(path)?;
    parse_source_full(&source_text, path)
}

pub fn parse_source_full(source: &str, path: &Path) -> Result<ParsedFile, ParseError> {
    let allocator = Allocator::default();
    let is_sfc = crate::frameworks::is_sfc_file(path);
    let sfc_extracted: Option<String>;
    let (effective_source, source_type) = if is_sfc {
        let is_ts = crate::frameworks::sfc_uses_typescript(source);
        sfc_extracted = Some(crate::frameworks::extract_sfc_scripts(source));
        let st = if is_ts {
            SourceType::tsx()
        } else {
            SourceType::jsx()
        };
        (sfc_extracted.as_deref().unwrap_or(""), st)
    } else {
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
        (source, st)
    };

    let parser = Parser::new(&allocator, effective_source, source_type);
    let result = parser.parse();

    if result.fatal_error {
        let message = result
            .diagnostics
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        // Keep the file's dependencies when the syntax error is somewhere else,
        // for example `->` in JSX text, which esbuild accepts.
        let imports = scan_imports(effective_source);
        if imports.is_empty() {
            return Err(ParseError::SyntaxError(message));
        }
        return Ok(ParsedFile {
            imports,
            warnings: vec![message],
            recovered: true,
            ..ParsedFile::default()
        });
    }

    let mut warnings: Vec<String> = result.diagnostics.iter().map(|e| e.to_string()).collect();

    let extract_angular_assets =
        !is_sfc && is_typescript_source_file(path) && effective_source.contains("@Component");

    let mut extractor = ImportExportExtractor::new(extract_angular_assets);
    extractor.visit_program(&result.program);

    if !extractor.namespace_imports.is_empty() {
        let semantic_ret = SemanticBuilder::new()
            .with_build_nodes(true)
            .build(&result.program);
        extractor.narrow_namespaces(&semantic_ret.semantic);
    }

    warnings.extend(extractor.warnings);

    Ok(ParsedFile {
        imports: extractor.imports,
        exports: extractor.exports,
        warnings,
        framework_assets: extractor.framework_assets,
        recovered: false,
    })
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Whether `word` starts at `at` as a whole word, not after `.` (a member).
fn word_at(bytes: &[u8], at: usize, word: &[u8]) -> bool {
    bytes[at..].starts_with(word)
        && (at == 0 || !(is_ident_byte(bytes[at - 1]) || bytes[at - 1] == b'.'))
        && bytes
            .get(at + word.len())
            .is_none_or(|&b| !is_ident_byte(b))
}

fn skip_ws(bytes: &[u8], mut at: usize) -> usize {
    while at < bytes.len() && bytes[at].is_ascii_whitespace() {
        at += 1;
    }
    at
}

/// A one-line quoted string literal at `at`: its contents and the index after it.
fn quoted_at(bytes: &[u8], at: usize) -> Option<(String, usize)> {
    let quote = *bytes.get(at)?;
    if quote != b'\'' && quote != b'"' {
        return None;
    }
    let end = at
        + 1
        + bytes[at + 1..]
            .iter()
            .position(|&b| b == quote || b == b'\n')?;
    if bytes[end] != quote || end == at + 1 {
        return None;
    }
    let text = std::str::from_utf8(&bytes[at + 1..end]).ok()?;
    Some((text.to_string(), end + 1))
}

/// Read import specifiers from source text the parser rejected: `... from 'x'`,
/// `import 'x'`, `import('x')` and `require('x')`. It does not skip comments or
/// strings, so it can find extra specifiers but rarely misses one; an extra edge
/// only makes more tests run.
pub fn scan_imports(source: &str) -> Vec<ImportInfo> {
    let bytes = source.as_bytes();
    let mut imports: Vec<ImportInfo> = Vec::new();
    let mut seen: HashSet<(String, ImportType)> = HashSet::new();
    let mut push = |specifier: String, import_type: ImportType, start: usize, end: usize| {
        let key = (specifier.clone(), import_type);
        if seen.insert(key) {
            imports.push(ImportInfo {
                source: specifier,
                import_type,
                named_imports: Vec::new(),
                type_only_named_imports: Vec::new(),
                is_namespace: true,
                has_default: false,
                is_type_only: false,
                span: (start as u32, end as u32),
            });
        }
    };
    let mut i = 0;
    while i < bytes.len() {
        if word_at(bytes, i, b"from") {
            if let Some((spec, end)) = quoted_at(bytes, skip_ws(bytes, i + 4)) {
                push(spec, ImportType::StaticImport, i, end);
                i = end;
                continue;
            }
        } else if word_at(bytes, i, b"import") {
            let after = skip_ws(bytes, i + 6);
            if let Some((spec, end)) = quoted_at(bytes, after) {
                push(spec, ImportType::StaticImport, i, end);
                i = end;
                continue;
            }
            if bytes.get(after) == Some(&b'(')
                && let Some((spec, end)) = quoted_at(bytes, skip_ws(bytes, after + 1))
            {
                push(spec, ImportType::DynamicImport, i, end);
                i = end;
                continue;
            }
        } else if word_at(bytes, i, b"require") {
            let after = skip_ws(bytes, i + 7);
            if bytes.get(after) == Some(&b'(')
                && let Some((spec, end)) = quoted_at(bytes, skip_ws(bytes, after + 1))
            {
                push(spec, ImportType::Require, i, end);
                i = end;
                continue;
            }
        }
        i += 1;
    }
    imports
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn parse_ts(source: &str) -> Vec<ImportInfo> {
        parse_source(source, &PathBuf::from("test.ts")).unwrap()
    }

    fn parse_ts_full(source: &str) -> ParsedFile {
        parse_source_full(source, &PathBuf::from("test.ts")).unwrap()
    }

    #[test]
    fn test_fatal_syntax_error_keeps_imports_by_scanning() {
        // `->` in JSX text: esbuild accepts it, oxc stops.
        let source = "import { Link } from '@redwoodjs/router'\nimport {\n  a,\n  b,\n} from \"./ab\"\nimport './styles.css'\nexport { c } from './c'\nconst L = lazy(() => import('./Lazy'))\nconst d = require('./d')\nconst x = Array.from('nope')\nconst View = () => <a>-> Log out</a>\n";
        let parsed = parse_source_full(source, &PathBuf::from("View.tsx")).unwrap();
        assert!(parsed.recovered);
        assert!(!parsed.warnings.is_empty());
        let found: Vec<(&str, &ImportType)> = parsed
            .imports
            .iter()
            .map(|i| (i.source.as_str(), &i.import_type))
            .collect();
        assert_eq!(
            found,
            vec![
                ("@redwoodjs/router", &ImportType::StaticImport),
                ("./ab", &ImportType::StaticImport),
                ("./styles.css", &ImportType::StaticImport),
                ("./c", &ImportType::StaticImport),
                ("./Lazy", &ImportType::DynamicImport),
                ("./d", &ImportType::Require),
            ]
        );
        assert!(parsed.imports.iter().all(|i| i.is_namespace));
    }

    #[test]
    fn test_fatal_syntax_error_without_imports_is_still_an_error() {
        assert!(parse_source_full("const = = ;", &PathBuf::from("bad.ts")).is_err());
        assert!(!parse_ts_full("import { a } from './a';").recovered);
    }

    #[test]
    fn test_scan_imports_ignores_members_and_partial_words() {
        let found: Vec<String> = scan_imports(
            "x.require('a'); myimport('b'); fromage 'c'; reimport 'd'; import(  \"./e\"  )",
        )
        .into_iter()
        .map(|i| i.source)
        .collect();
        assert_eq!(found, vec!["./e".to_string()]);
    }

    #[test]
    fn test_static_import() {
        let imports = parse_ts(r#"import { foo } from './foo';"#);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source, "./foo");
        assert_eq!(imports[0].import_type, ImportType::StaticImport);
        assert_eq!(imports[0].named_imports, vec!["foo"]);
        assert!(!imports[0].is_type_only);
    }

    #[test]
    fn test_default_import() {
        let imports = parse_ts(r#"import foo from './foo';"#);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source, "./foo");
        assert!(imports[0].has_default);
        assert!(!imports[0].is_namespace);
    }

    #[test]
    fn test_namespace_import() {
        let imports = parse_ts(r#"import * as foo from './foo';"#);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source, "./foo");
        assert!(imports[0].is_namespace);
    }

    #[test]
    fn test_namespace_import_with_usage() {
        let imports = parse_ts(
            r#"
            import * as utils from './utils';
            const x = utils.Device;
            utils.setDevice('mobile');
            const y = utils.type();
        "#,
        );
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source, "./utils");
        assert!(
            !imports[0].is_namespace,
            "should be converted to named imports"
        );
        assert!(imports[0].named_imports.contains(&"Device".to_string()));
        assert!(imports[0].named_imports.contains(&"setDevice".to_string()));
        assert!(imports[0].named_imports.contains(&"type".to_string()));
    }

    #[test]
    fn test_namespace_import_no_usage_stays_namespace() {
        let imports = parse_ts(
            r#"
            import * as utils from './utils';
            console.log("no usage of utils");
        "#,
        );
        assert_eq!(imports.len(), 1);
        assert!(
            imports[0].is_namespace,
            "should stay namespace when no member access found"
        );
    }

    #[test]
    fn test_namespace_import_jest_spyon() {
        let imports = parse_ts(
            r#"
            import * as utils from './utils';
            const spy = jest.spyOn(utils, "callTest");
        "#,
        );
        assert_eq!(imports.len(), 1);
        assert!(
            !imports[0].is_namespace,
            "should be converted to named imports"
        );
        assert!(imports[0].named_imports.contains(&"callTest".to_string()));
    }

    #[test]
    fn test_namespace_import_vi_and_global_spyon() {
        let imports = parse_ts(
            r#"
            import * as a from './a';
            import * as b from './b';
            vi.spyOn(a, 'alpha');
            spyOn(b, 'beta');
        "#,
        );
        assert_eq!(imports.len(), 2);
        assert!(!imports[0].is_namespace);
        assert_eq!(imports[0].named_imports, vec!["alpha"]);
        assert!(!imports[1].is_namespace);
        assert_eq!(imports[1].named_imports, vec!["beta"]);
    }

    #[test]
    fn test_namespace_import_computed_string_literal_and_destructuring() {
        let imports = parse_ts(
            r#"
            import * as a from './a';
            import * as b from './b';
            const x = a['first'];
            const y = a.second;
            const { alpha, beta: renamed, 'kebab-key': k } = b;
        "#,
        );
        assert_eq!(imports.len(), 2);
        assert!(!imports[0].is_namespace);
        assert_eq!(imports[0].named_imports, vec!["first", "second"]);
        assert!(!imports[1].is_namespace);
        assert_eq!(imports[1].named_imports, vec!["alpha", "beta", "kebab-key"]);
    }

    #[test]
    fn test_namespace_import_escapes_stay_namespace() {
        let cases = [
            // Passing ns as argument
            r#"import * as ns from './ns'; ns.a(); foo(ns);"#,
            // Object spread
            r#"import * as ns from './ns'; ns.a(); const o = { ...ns };"#,
            // Export default ns
            r#"import * as ns from './ns'; ns.a(); export default ns;"#,
            // Export { ns }
            r#"import * as ns from './ns'; ns.a(); export { ns };"#,
            // Dynamic computed property
            r#"import * as ns from './ns'; const k = 'a'; ns[k];"#,
            // Aliasing assignment
            r#"import * as ns from './ns'; ns.a(); const x = ns;"#,
            // Destructuring with rest
            r#"import * as ns from './ns'; const { a, ...rest } = ns;"#,
            // Destructuring with computed dynamic key
            r#"import * as ns from './ns'; const k = 'a'; const { [k]: val } = ns;"#,
            // SpyOn with dynamic property
            r#"import * as ns from './ns'; const k = 'a'; jest.spyOn(ns, k);"#,
        ];
        for src in cases {
            let imports = parse_ts(src);
            assert_eq!(imports.len(), 1, "case: {src}");
            assert!(
                imports[0].is_namespace,
                "expected namespace to stay unnarrowed for: {src}"
            );
            assert!(imports[0].named_imports.is_empty(), "case: {src}");
        }
    }

    #[test]
    fn test_namespace_import_escape_in_jsx() {
        let parsed = parse_source_full(
            r#"
            import * as ns from './ns';
            const C = () => <div>{ns}</div>;
        "#,
            Path::new("comp.tsx"),
        )
        .unwrap();
        assert_eq!(parsed.imports.len(), 1);
        assert!(parsed.imports[0].is_namespace);
        assert!(parsed.imports[0].named_imports.is_empty());
    }

    #[test]
    fn test_namespace_import_shadowing_does_not_escape_or_leak() {
        let imports = parse_ts(
            r#"
            import * as utils from './utils';
            function inner(utils: any) {
                utils.secret();
                passAnywhere(utils);
            }
            {
                const utils = { fake: 1 };
                const spread = { ...utils };
            }
            utils.real();
        "#,
        );
        assert_eq!(imports.len(), 1);
        assert!(!imports[0].is_namespace);
        assert_eq!(imports[0].named_imports, vec!["real"]);
    }

    #[test]
    fn test_namespace_import_shadowed_only_stays_namespace() {
        let imports = parse_ts(
            r#"
            import * as utils from './utils';
            function inner() {
                const utils = { localProp: 1 };
                return utils.localProp;
            }
        "#,
        );
        assert_eq!(imports.len(), 1);
        assert!(imports[0].is_namespace);
        assert!(imports[0].named_imports.is_empty());
    }

    #[test]
    fn test_dynamic_import() {
        let imports = parse_ts(r#"const foo = import('./foo');"#);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source, "./foo");
        assert_eq!(imports[0].import_type, ImportType::DynamicImport);
    }

    #[test]
    fn test_dynamic_import_template_and_nested() {
        let imports = parse_ts(
            r#"
            async function load(flag: boolean) {
                if (flag) {
                    return await import(`./static-tpl`);
                }
                const dyn = 'x';
                return import(`./${dyn}`);
            }
        "#,
        );
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source, "./static-tpl");
        assert_eq!(imports[0].import_type, ImportType::DynamicImport);
    }

    #[test]
    fn test_require() {
        let imports = parse_ts(r#"const foo = require('./foo');"#);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source, "./foo");
        assert_eq!(imports[0].import_type, ImportType::Require);
    }

    #[test]
    fn test_require_resolve_context_and_ts_import_equals() {
        let imports = parse_ts(
            r#"
            import legacy = require('./legacy');
            function setup() {
                const p = require.resolve(`./resolved`);
                const ctx = require.context('./dir', true, /\.ts$/);
                return [legacy, p, ctx];
            }
        "#,
        );
        assert_eq!(imports.len(), 3);
        assert_eq!(imports[0].source, "./legacy");
        assert_eq!(imports[0].import_type, ImportType::Require);
        assert_eq!(imports[1].source, "./resolved");
        assert_eq!(imports[1].import_type, ImportType::Require);
        assert_eq!(imports[2].source, "./dir");
        assert_eq!(imports[2].import_type, ImportType::Glob);
    }

    #[test]
    fn test_mocks_workers_and_vite_glob() {
        let imports = parse_ts(
            r#"
            jest.mock('./a');
            jest.doMock('./b');
            jest.unmock('./c');
            jest.dontMock('./d');
            jest.setMock('./e', {});
            jest.requireActual('./f');
            jest.requireMock('./g');
            vi.mock('./h', () => ({ x: require('./nested-in-factory') }));
            vi.doMock('./i');
            vi.unmock('./j');
            vi.importActual('./k');
            vi.importMock('./l');
            const w = new Worker(new URL('./worker.ts', import.meta.url));
            const g1 = import.meta.glob('./pages/*.tsx');
            const g2 = import.meta.glob(['./mods/*.ts', './extra/*.ts']);
        "#,
        );
        let expected = [
            ("./a", ImportType::Mock),
            ("./b", ImportType::Mock),
            ("./c", ImportType::Mock),
            ("./d", ImportType::Mock),
            ("./e", ImportType::Mock),
            ("./f", ImportType::Mock),
            ("./g", ImportType::Mock),
            ("./h", ImportType::Mock),
            ("./nested-in-factory", ImportType::Require),
            ("./i", ImportType::Mock),
            ("./j", ImportType::Mock),
            ("./k", ImportType::Mock),
            ("./l", ImportType::Mock),
            ("./worker.ts", ImportType::Worker),
            ("./pages/*.tsx", ImportType::Glob),
            ("./mods/*.ts", ImportType::Glob),
            ("./extra/*.ts", ImportType::Glob),
        ];
        assert_eq!(imports.len(), expected.len());
        for (imp, (src, kind)) in imports.iter().zip(expected.iter()) {
            assert_eq!(imp.source, *src);
            assert_eq!(imp.import_type, *kind);
        }
    }

    #[test]
    fn test_re_export_named() {
        let imports = parse_ts(r#"export { foo } from './foo';"#);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source, "./foo");
        assert_eq!(imports[0].import_type, ImportType::ReExport);
        assert_eq!(imports[0].named_imports, vec!["foo"]);
    }

    #[test]
    fn test_re_export_all() {
        let imports = parse_ts(r#"export * from './foo';"#);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source, "./foo");
        assert_eq!(imports[0].import_type, ImportType::ReExport);
        assert!(imports[0].is_namespace);
    }

    #[test]
    fn test_multiple_imports() {
        let imports = parse_ts(
            r#"
            import { a } from './a';
            import b from './b';
            const c = require('./c');
            export * from './d';
        "#,
        );
        assert_eq!(imports.len(), 4);
    }

    #[test]
    fn test_parent_dir_import() {
        let imports = parse_ts(r#"import { AppPopUps } from "..";"#);
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].source, "..");
        assert_eq!(imports[0].import_type, ImportType::StaticImport);
    }

    #[test]
    fn test_type_only_imports_and_reexports() {
        let parsed = parse_ts_full(
            r#"
            import type { Alpha, Beta } from './types';
            import { type Gamma, delta } from './mixed';
            import { type OnlyInline } from './inline';
            export type { Alpha } from './types';
            export { type Foo, bar } from './mixed-reexport';
            export type * as TypeNs from './ns-types';
        "#,
        );
        assert_eq!(parsed.imports.len(), 6);

        assert!(parsed.imports[0].is_type_only);
        assert!(parsed.imports[0].named_imports.is_empty());
        assert_eq!(
            parsed.imports[0].type_only_named_imports,
            vec!["Alpha", "Beta"]
        );

        assert!(!parsed.imports[1].is_type_only);
        assert_eq!(parsed.imports[1].named_imports, vec!["delta"]);
        assert_eq!(parsed.imports[1].type_only_named_imports, vec!["Gamma"]);

        assert!(parsed.imports[2].is_type_only);
        assert!(parsed.imports[2].named_imports.is_empty());
        assert_eq!(
            parsed.imports[2].type_only_named_imports,
            vec!["OnlyInline"]
        );

        assert!(parsed.imports[3].is_type_only);
        assert!(parsed.imports[3].named_imports.is_empty());
        assert_eq!(parsed.imports[3].type_only_named_imports, vec!["Alpha"]);

        assert!(!parsed.imports[4].is_type_only);
        assert_eq!(parsed.imports[4].named_imports, vec!["bar"]);
        assert_eq!(parsed.imports[4].type_only_named_imports, vec!["Foo"]);

        assert!(parsed.imports[5].is_type_only);
        assert!(parsed.imports[5].is_namespace);

        assert_eq!(
            parsed.exports.entries[0],
            ExportEntry {
                exported_name: "Alpha".to_string(),
                kind: ExportEntryKind::ReExportNamed {
                    source: "./types".to_string(),
                    local_name: "Alpha".to_string(),
                    is_type_only: true,
                },
            }
        );
        assert_eq!(
            parsed.exports.entries[1],
            ExportEntry {
                exported_name: "Foo".to_string(),
                kind: ExportEntryKind::ReExportNamed {
                    source: "./mixed-reexport".to_string(),
                    local_name: "Foo".to_string(),
                    is_type_only: true,
                },
            }
        );
        assert_eq!(
            parsed.exports.entries[2],
            ExportEntry {
                exported_name: "bar".to_string(),
                kind: ExportEntryKind::ReExportNamed {
                    source: "./mixed-reexport".to_string(),
                    local_name: "bar".to_string(),
                    is_type_only: false,
                },
            }
        );
        assert_eq!(
            parsed.exports.export_alls,
            vec![ExportAllEntry {
                source: "./ns-types".to_string(),
                exported_alias: Some("TypeNs".to_string()),
                is_type_only: true,
            }]
        );
        assert!(!parsed.exports.has_side_effects);
        assert!(!parsed.exports.has_local_declarations);
    }

    #[test]
    fn test_barrel_exports_local_from_import_and_default() {
        let parsed = parse_ts_full(
            r#"
            import { PersonalDetails as PD } from './PersonalDetails';
            import Button from './Button';
            import * as Icons from './Icons';

            export { PD as PersonalDetails, Button, Icons };
            export default Button;
        "#,
        );
        assert!(!parsed.exports.has_side_effects);
        assert!(!parsed.exports.has_local_declarations);
        assert_eq!(parsed.exports.entries.len(), 4);
        assert_eq!(
            parsed.exports.entries[0],
            ExportEntry {
                exported_name: "PersonalDetails".to_string(),
                kind: ExportEntryKind::LocalFromImport {
                    source: "./PersonalDetails".to_string(),
                    imported_name: Some("PersonalDetails".to_string()),
                    is_default_import: false,
                    is_namespace_import: false,
                },
            }
        );
        assert_eq!(
            parsed.exports.entries[1],
            ExportEntry {
                exported_name: "Button".to_string(),
                kind: ExportEntryKind::LocalFromImport {
                    source: "./Button".to_string(),
                    imported_name: None,
                    is_default_import: true,
                    is_namespace_import: false,
                },
            }
        );
        assert_eq!(
            parsed.exports.entries[2],
            ExportEntry {
                exported_name: "Icons".to_string(),
                kind: ExportEntryKind::LocalFromImport {
                    source: "./Icons".to_string(),
                    imported_name: None,
                    is_default_import: false,
                    is_namespace_import: true,
                },
            }
        );
        assert_eq!(
            parsed.exports.entries[3],
            ExportEntry {
                exported_name: "default".to_string(),
                kind: ExportEntryKind::DefaultFromImport {
                    source: "./Button".to_string(),
                    imported_name: None,
                    is_default_import: true,
                    is_namespace_import: false,
                },
            }
        );
    }

    #[test]
    fn test_local_declaration_exports_and_destructuring() {
        let parsed = parse_ts_full(
            r#"
            export const { a, b: renamed, ...objRest } = sourceObj;
            export const [first, , third = 1, ...arrRest] = sourceArr;
            export function myFunc() {}
            export class MyClass {}
            export type MyAlias = string;
            export interface MyInterface { id: number }
            export enum MyEnum { A, B }
            export namespace MyNamespace {
                export const innerOnly = 1;
            }
            export default function defaultFn() {}
        "#,
        );
        assert!(parsed.exports.has_local_declarations);
        assert!(!parsed.exports.has_side_effects);
        let names: Vec<&str> = parsed
            .exports
            .entries
            .iter()
            .map(|e| e.exported_name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "a",
                "renamed",
                "objRest",
                "first",
                "third",
                "arrRest",
                "myFunc",
                "MyClass",
                "MyAlias",
                "MyInterface",
                "MyEnum",
                "MyNamespace",
                "default",
            ]
        );
    }

    #[test]
    fn test_side_effect_detection_and_bare_imports() {
        let bare = parse_ts_full(
            r#"
            import './polyfills';
            export { x } from './x';
        "#,
        );
        assert!(bare.exports.has_side_effects);
        assert_eq!(bare.exports.side_effect_imports, vec!["./polyfills"]);
        assert_eq!(bare.imports[0].source, "./polyfills");
        assert!(!bare.imports[0].is_namespace);
        assert!(!bare.imports[0].has_default);
        assert!(bare.imports[0].named_imports.is_empty());

        let expr_stmt = parse_ts_full(r#"console.log('init');"#);
        assert!(expr_stmt.exports.has_side_effects);

        let non_pure_const = parse_ts_full(r#"export const store = createStore();"#);
        assert!(non_pure_const.exports.has_side_effects);

        let pure_barrel = parse_ts_full(
            r#"
            import { A } from './a';
            export { A };
            export * from './b';
            export type { C } from './c';
            export interface LocalType { ok: boolean }
            export const PURE = 42;
            export const Comp = () => null;
        "#,
        );
        assert!(!pure_barrel.exports.has_side_effects);
    }

    #[test]
    fn test_jsx_in_js_mjs_cjs() {
        for filename in ["Component.js", "Component.mjs"] {
            let parsed = parse_source_full(
                r#"
                import React from 'react';
                import { Button } from './Button';
                export const App = () => <Button label="hi" />;
            "#,
                Path::new(filename),
            )
            .unwrap();
            assert!(
                parsed.warnings.is_empty(),
                "unexpected warnings for {filename}: {:?}",
                parsed.warnings
            );
            assert_eq!(parsed.imports.len(), 2);
            assert!(parsed.exports.has_local_declarations);
        }

        let parsed_cjs = parse_source_full(
            r#"
            const React = require('react');
            const { Button } = require('./Button');
            module.exports = { App: () => <Button label="hi" /> };
        "#,
            Path::new("Component.cjs"),
        )
        .unwrap();
        assert!(
            parsed_cjs.warnings.is_empty(),
            "unexpected warnings for Component.cjs: {:?}",
            parsed_cjs.warnings
        );
        assert_eq!(parsed_cjs.imports.len(), 2);
    }

    #[test]
    fn test_jsx_nested_imports() {
        let parsed = parse_source_full(
            r#"
            import React from 'react';
            export const App = () => (
                <div data-mod={require('./inline-dep')}>
                    <button onClick={() => import('./lazy')} />
                </div>
            );
        "#,
            Path::new("app.jsx"),
        )
        .unwrap();
        assert_eq!(parsed.imports.len(), 3);
        assert_eq!(parsed.imports[0].source, "react");
        assert_eq!(parsed.imports[1].source, "./inline-dep");
        assert_eq!(parsed.imports[1].import_type, ImportType::Require);
        assert_eq!(parsed.imports[2].source, "./lazy");
        assert_eq!(parsed.imports[2].import_type, ImportType::DynamicImport);
    }

    #[test]
    fn test_recoverable_warnings_and_fatal_error() {
        let recovered = parse_source_full(
            r#"
            import { foo } from './foo';
            return;
        "#,
            Path::new("warn.ts"),
        )
        .unwrap();
        assert!(!recovered.warnings.is_empty());
        assert_eq!(recovered.imports.len(), 1);
        assert_eq!(recovered.imports[0].source, "./foo");

        let fatal = parse_source_full("const x = (((", Path::new("broken.ts"));
        assert!(matches!(fatal, Err(ParseError::SyntaxError(_))));
    }

    #[test]
    fn test_standalone_new_url_import_meta_and_worker_not_duplicated() {
        let parsed = parse_ts_full(
            r#"
            const dataUrl = new URL('./data.json', import.meta.url);
            const tplUrl = new URL(`./schema.json`, import.meta.url);
            const worker = new Worker(new URL('./w.ts', import.meta.url));
            const remote = new URL('https://example.com/api');
            const relativeToOther = new URL('./ignored.json', baseUrl);
        "#,
        );
        assert!(parsed.warnings.is_empty());
        assert_eq!(parsed.imports.len(), 3);

        assert_eq!(parsed.imports[0].source, "./data.json");
        assert_eq!(parsed.imports[0].import_type, ImportType::DynamicImport);
        assert!(parsed.imports[0].is_namespace);

        assert_eq!(parsed.imports[1].source, "./schema.json");
        assert_eq!(parsed.imports[1].import_type, ImportType::DynamicImport);
        assert!(parsed.imports[1].is_namespace);

        assert_eq!(parsed.imports[2].source, "./w.ts");
        assert_eq!(parsed.imports[2].import_type, ImportType::Worker);
        assert!(parsed.imports[2].is_namespace);
    }

    #[test]
    fn test_dynamic_import_and_require_warnings() {
        let parsed = parse_ts_full(
            r#"
            async function load(name: string) {
                const a = await import(`./plugins/${name}`);
                const b = require(name);
                const c = await import('./static-ok');
                const d = require('./static-req');
                return [a, b, c, d];
            }
        "#,
        );
        assert_eq!(parsed.imports.len(), 2);
        assert_eq!(parsed.imports[0].source, "./static-ok");
        assert_eq!(parsed.imports[1].source, "./static-req");

        assert_eq!(parsed.warnings.len(), 2);
        assert!(
            parsed.warnings[0].contains("Dynamic import with non-static specifier at byte ")
                && parsed.warnings[0].contains("consider --coverage-map"),
            "unexpected dynamic import warning: {}",
            parsed.warnings[0]
        );
        assert!(
            parsed.warnings[1].contains("Dynamic require with non-static specifier at byte ")
                && parsed.warnings[1].contains("consider --coverage-map"),
            "unexpected dynamic require warning: {}",
            parsed.warnings[1]
        );
    }

    #[test]
    fn test_angular_component_framework_assets_single_pass() {
        let parsed = parse_source_full(
            r#"
            import { Component } from '@angular/core';

            @Component({
                selector: 'app-root',
                // templateUrl: './commented.html',
                templateUrl: './app.component.html',
                styleUrls: ['./a.scss', "./b.css", `./a.scss`],
                styleUrl: './c.css',
            })
            export class AppComponent {}
        "#,
            Path::new("src/app/app.component.ts"),
        )
        .unwrap();

        assert_eq!(
            parsed.framework_assets,
            vec![
                "./app.component.html".to_string(),
                "./a.scss".to_string(),
                "./b.css".to_string(),
                "./c.css".to_string(),
            ]
        );

        let non_ts = parse_source_full(
            r#"
            @Component({ templateUrl: './ignored.html' })
            export class NonTsComponent {}
        "#,
            Path::new("src/app/app.component.d.ts"),
        )
        .unwrap();
        assert!(non_ts.framework_assets.is_empty());

        let no_decorator = parse_ts_full("export const x = 1;");
        assert!(no_decorator.framework_assets.is_empty());
    }
}
