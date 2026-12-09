use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use crate::config::Config;
use crate::parser::{ParseError, ParsedFile};
use crate::resolver::{PathResolver, ResolveOutcome};

/// Language-agnostic frontend abstraction for parsing source files, resolving
/// module imports, and identifying barrel/re-export entry files.
pub trait LanguageFrontend: Send + Sync {
    /// Human-readable identifier for this language frontend (e.g. `"js-ts"`, `"python"`).
    fn name(&self) -> &'static str;

    /// File extensions handled by this frontend (e.g. `[".ts", ".tsx", ".vue"]`).
    fn extensions(&self) -> &[String];

    /// Parse `source` belonging to `rel_path` and extract imports, exports, and warnings.
    fn parse_file(&self, rel_path: &Path, source: &str) -> Result<ParsedFile, ParseError>;

    /// Resolve `specifier` imported from `from_abs`.
    fn resolve_import(&self, from_abs: &Path, specifier: &str) -> ResolveOutcome;

    /// Return `true` if `path` matches a barrel / re-export index filename for this language.
    fn is_barrel_filename(&self, path: &Path) -> bool;
}

/// Default JavaScript / TypeScript / Vue / Svelte language frontend backed by
/// OXC parsing and [`PathResolver`].
#[derive(Debug)]
pub struct JsTsFrontend {
    resolver: Arc<PathResolver>,
    extensions: Vec<String>,
    barrel_filenames: Vec<String>,
}

impl JsTsFrontend {
    /// Construct a JS/TS frontend configured from `config.extensions` and `config.barrel_filenames`.
    pub fn new(resolver: Arc<PathResolver>, config: &Config) -> Self {
        Self::with_extensions(
            resolver,
            config.extensions.clone(),
            config.barrel_filenames.clone(),
        )
    }

    /// Construct a JS/TS frontend with explicit file extensions and barrel filenames.
    pub fn with_extensions(
        resolver: Arc<PathResolver>,
        extensions: Vec<String>,
        barrel_filenames: Vec<String>,
    ) -> Self {
        let mut normalized_extensions = Vec::with_capacity(extensions.len());
        for ext in extensions {
            if let Some(norm) = normalize_extension(&ext)
                && !normalized_extensions.contains(&norm)
            {
                normalized_extensions.push(norm);
            }
        }

        Self {
            resolver,
            extensions: normalized_extensions,
            barrel_filenames,
        }
    }

    /// Access the underlying [`PathResolver`].
    pub fn resolver(&self) -> &Arc<PathResolver> {
        &self.resolver
    }
}

impl LanguageFrontend for JsTsFrontend {
    fn name(&self) -> &'static str {
        "js-ts"
    }

    fn extensions(&self) -> &[String] {
        &self.extensions
    }

    fn parse_file(&self, rel_path: &Path, source: &str) -> Result<ParsedFile, ParseError> {
        crate::parser::parse_source_full(source, rel_path)
    }

    fn resolve_import(&self, from_abs: &Path, specifier: &str) -> ResolveOutcome {
        self.resolver.resolve_outcome(from_abs, specifier)
    }

    fn is_barrel_filename(&self, path: &Path) -> bool {
        let Some(file_name) = extract_filename(path) else {
            return false;
        };
        self.barrel_filenames.iter().any(|b| b == file_name)
    }
}

/// Registry dispatching file parsing, import resolution, and barrel checks to
/// registered [`LanguageFrontend`] implementations by file extension.
#[derive(Clone, Default)]
pub struct FrontendRegistry {
    frontends: Vec<Arc<dyn LanguageFrontend>>,
    ext_map: HashMap<String, usize>,
}

impl fmt::Debug for FrontendRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrontendRegistry")
            .field("frontends", &self.frontend_names())
            .field("extensions", &self.all_extensions())
            .finish()
    }
}

impl FrontendRegistry {
    /// Create an empty registry with no registered language frontends.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a registry pre-populated with the default [`JsTsFrontend`].
    pub fn with_default_js_ts(resolver: Arc<PathResolver>, config: &Config) -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(JsTsFrontend::new(resolver, config)));
        registry
    }

    /// Register a language frontend for all of its declared extensions.
    ///
    /// Extensions are normalized to lowercase with a leading `.`. Later
    /// registrations override earlier mappings for overlapping extensions.
    pub fn register(&mut self, frontend: Arc<dyn LanguageFrontend>) {
        let idx = self.frontends.len();
        for ext in frontend.extensions() {
            if let Some(normalized) = normalize_extension(ext) {
                self.ext_map.insert(normalized, idx);
            }
        }
        self.frontends.push(frontend);
    }

    /// Look up the frontend registered for `path`'s extension (case-insensitive).
    pub fn frontend_for_path(&self, path: &Path) -> Option<&Arc<dyn LanguageFrontend>> {
        let ext = extract_normalized_extension(path)?;
        self.ext_map
            .get(&ext)
            .and_then(|&idx| self.frontends.get(idx))
    }

    /// Return `true` if a registered frontend handles `path`'s extension.
    pub fn is_supported(&self, path: &Path) -> bool {
        self.frontend_for_path(path).is_some()
    }

    /// Return all registered extensions (normalized lowercase with leading `.`), sorted and deduplicated.
    pub fn all_extensions(&self) -> Vec<String> {
        let mut extensions: Vec<String> = self.ext_map.keys().cloned().collect();
        extensions.sort();
        extensions
    }

    /// Return the names of all registered frontends in registration order.
    pub fn frontend_names(&self) -> Vec<&'static str> {
        self.frontends.iter().map(|f| f.name()).collect()
    }

    /// Parse `source` using the frontend registered for `rel_path`, if any.
    pub fn parse_file(
        &self,
        rel_path: &Path,
        source: &str,
    ) -> Option<Result<ParsedFile, ParseError>> {
        self.frontend_for_path(rel_path)
            .map(|frontend| frontend.parse_file(rel_path, source))
    }

    /// Resolve `specifier` imported from `from_abs` using the matching frontend,
    /// returning [`ResolveOutcome::Unresolved`] if no frontend handles `from_abs`.
    pub fn resolve_import(&self, from_abs: &Path, specifier: &str) -> ResolveOutcome {
        match self.frontend_for_path(from_abs) {
            Some(frontend) => frontend.resolve_import(from_abs, specifier),
            None => ResolveOutcome::Unresolved(specifier.to_string()),
        }
    }

    /// Check whether `path` is a barrel filename according to its registered frontend.
    pub fn is_barrel_filename(&self, path: &Path) -> bool {
        self.frontend_for_path(path)
            .is_some_and(|frontend| frontend.is_barrel_filename(path))
    }
}

fn normalize_extension(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with('.') {
        Some(lower)
    } else {
        Some(format!(".{lower}"))
    }
}

fn extract_filename(path: &Path) -> Option<&str> {
    let raw = path.to_str()?;
    if raw.is_empty() || raw.ends_with('/') || raw.ends_with('\\') {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    let name = name.rsplit('\\').next().unwrap_or(name);
    if name.is_empty() { None } else { Some(name) }
}

fn extract_normalized_extension(path: &Path) -> Option<String> {
    let file_name = extract_filename(path)?;
    let ext = Path::new(file_name).extension()?.to_str()?;
    normalize_extension(ext)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;
    use crate::parser::{FileExports, ImportInfo, ImportType};

    struct MockPythonFrontend {
        extensions: Vec<String>,
        internal_modules: HashMap<String, PathBuf>,
    }

    impl MockPythonFrontend {
        fn new(internal_modules: HashMap<String, PathBuf>) -> Self {
            Self {
                // Intentionally include un-prefixed and uppercase variants to verify
                // normalization in FrontendRegistry::register.
                extensions: vec!["py".to_string(), ".PYI".to_string()],
                internal_modules,
            }
        }
    }

    impl LanguageFrontend for MockPythonFrontend {
        fn name(&self) -> &'static str {
            "python"
        }

        fn extensions(&self) -> &[String] {
            &self.extensions
        }

        fn parse_file(&self, _rel_path: &Path, source: &str) -> Result<ParsedFile, ParseError> {
            let mut imports = Vec::new();
            for line in source.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("from ")
                    && let Some((module, imported)) = rest.split_once(" import ")
                {
                    let named_imports: Vec<String> = imported
                        .split(',')
                        .map(|part| part.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    imports.push(ImportInfo {
                        source: module.trim().to_string(),
                        import_type: ImportType::StaticImport,
                        named_imports,
                        type_only_named_imports: Vec::new(),
                        is_namespace: false,
                        has_default: false,
                        is_type_only: false,
                        span: (0, 0),
                    });
                } else if let Some(module) = trimmed.strip_prefix("import ") {
                    imports.push(ImportInfo {
                        source: module.trim().to_string(),
                        import_type: ImportType::StaticImport,
                        named_imports: Vec::new(),
                        type_only_named_imports: Vec::new(),
                        is_namespace: true,
                        has_default: false,
                        is_type_only: false,
                        span: (0, 0),
                    });
                }
            }

            Ok(ParsedFile {
                imports,
                exports: FileExports::default(),
                warnings: Vec::new(),
                framework_assets: Vec::new(),
                recovered: false,
            })
        }

        fn resolve_import(&self, _from_abs: &Path, specifier: &str) -> ResolveOutcome {
            if let Some(target) = self.internal_modules.get(specifier) {
                ResolveOutcome::Internal(target.clone())
            } else if specifier.starts_with('.') {
                ResolveOutcome::Unresolved(specifier.to_string())
            } else {
                ResolveOutcome::External(specifier.to_string())
            }
        }

        fn is_barrel_filename(&self, path: &Path) -> bool {
            extract_filename(path) == Some("__init__.py")
        }
    }

    struct OverrideTsFrontend {
        extensions: Vec<String>,
    }

    impl LanguageFrontend for OverrideTsFrontend {
        fn name(&self) -> &'static str {
            "custom-ts"
        }

        fn extensions(&self) -> &[String] {
            &self.extensions
        }

        fn parse_file(&self, _rel_path: &Path, _source: &str) -> Result<ParsedFile, ParseError> {
            Ok(ParsedFile::default())
        }

        fn resolve_import(&self, _from_abs: &Path, specifier: &str) -> ResolveOutcome {
            ResolveOutcome::Unresolved(format!("custom:{specifier}"))
        }

        fn is_barrel_filename(&self, path: &Path) -> bool {
            extract_filename(path) == Some("barrel.ts")
        }
    }

    #[test]
    fn test_js_ts_frontend_parses_ts_tsx_vue_and_resolves_imports() {
        let temp = TempDir::new().unwrap();
        let src_dir = temp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();

        let utils_path = src_dir.join("utils.ts");
        let app_path = src_dir.join("App.tsx");
        let vue_path = src_dir.join("Counter.vue");

        std::fs::write(
            &utils_path,
            "export const add = (a: number, b: number) => a + b;\n",
        )
        .unwrap();
        std::fs::write(
            &app_path,
            "import { add } from './utils';\nexport const App = () => <div>{add(1, 2)}</div>;\n",
        )
        .unwrap();
        std::fs::write(
            &vue_path,
            "<template><div>{{ total }}</div></template>\n<script setup lang=\"ts\">\nimport { add } from './utils';\nconst total: number = add(2, 3);\n</script>\n",
        )
        .unwrap();

        let config = Config::default();
        let resolver = Arc::new(PathResolver::with_extensions(
            temp.path().to_path_buf(),
            config.extensions.clone(),
            config.asset_extensions.clone(),
        ));
        let frontend = JsTsFrontend::new(Arc::clone(&resolver), &config);

        assert_eq!(frontend.name(), "js-ts");
        assert!(Arc::ptr_eq(frontend.resolver(), &resolver));
        assert!(frontend.extensions().contains(&".ts".to_string()));
        assert!(frontend.extensions().contains(&".tsx".to_string()));
        assert!(frontend.extensions().contains(&".vue".to_string()));

        // Parse .ts
        let parsed_ts = frontend
            .parse_file(
                Path::new("src/consumer.ts"),
                "import { add } from './utils';\nexport const two = add(1, 1);\n",
            )
            .unwrap();
        assert_eq!(parsed_ts.imports.len(), 1);
        assert_eq!(parsed_ts.imports[0].source, "./utils");
        assert_eq!(parsed_ts.imports[0].named_imports, vec!["add"]);

        // Parse .tsx
        let tsx_src = std::fs::read_to_string(&app_path).unwrap();
        let parsed_tsx = frontend
            .parse_file(Path::new("src/App.tsx"), &tsx_src)
            .unwrap();
        assert_eq!(parsed_tsx.imports.len(), 1);
        assert_eq!(parsed_tsx.imports[0].source, "./utils");
        assert_eq!(parsed_tsx.imports[0].named_imports, vec!["add"]);

        // Parse .vue SFC
        let vue_src = std::fs::read_to_string(&vue_path).unwrap();
        let parsed_vue = frontend
            .parse_file(Path::new("src/Counter.vue"), &vue_src)
            .unwrap();
        assert_eq!(parsed_vue.imports.len(), 1);
        assert_eq!(parsed_vue.imports[0].source, "./utils");
        assert_eq!(parsed_vue.imports[0].named_imports, vec!["add"]);

        // Resolve internal, external, and unresolved imports via PathResolver
        assert_eq!(
            frontend.resolve_import(&app_path, "./utils"),
            ResolveOutcome::Internal(PathBuf::from("src/utils.ts"))
        );
        assert_eq!(
            frontend.resolve_import(&vue_path, "./utils"),
            ResolveOutcome::Internal(PathBuf::from("src/utils.ts"))
        );
        assert_eq!(
            frontend.resolve_import(&app_path, "react"),
            ResolveOutcome::External("react".to_string())
        );
        assert_eq!(
            frontend.resolve_import(&app_path, "./does-not-exist"),
            ResolveOutcome::Unresolved("./does-not-exist".to_string())
        );

        // Barrel filename checks
        assert!(frontend.is_barrel_filename(Path::new("src/index.ts")));
        assert!(frontend.is_barrel_filename(Path::new("packages/ui/public-api.ts")));
        assert!(frontend.is_barrel_filename(Path::new("packages\\ui\\index.tsx")));
        assert!(!frontend.is_barrel_filename(Path::new("src/utils.ts")));
        assert!(!frontend.is_barrel_filename(Path::new("src/")));
    }

    #[test]
    fn test_frontend_registry_case_insensitive_dispatch_and_empty_behavior() {
        let empty = FrontendRegistry::new();
        assert!(!empty.is_supported(Path::new("src/app.ts")));
        assert!(empty.all_extensions().is_empty());
        assert!(empty.frontend_names().is_empty());
        assert!(empty.parse_file(Path::new("src/app.ts"), "").is_none());
        assert_eq!(
            empty.resolve_import(Path::new("src/app.ts"), "./utils"),
            ResolveOutcome::Unresolved("./utils".to_string())
        );
        assert!(!empty.is_barrel_filename(Path::new("src/index.ts")));

        let temp = TempDir::new().unwrap();
        let config = Config::default();
        let resolver = Arc::new(PathResolver::new(temp.path().to_path_buf()));
        let registry = FrontendRegistry::with_default_js_ts(resolver, &config);

        assert_eq!(registry.frontend_names(), vec!["js-ts"]);
        assert!(registry.is_supported(Path::new("src/app.ts")));
        assert!(registry.is_supported(Path::new("src/APP.TS")));
        assert!(registry.is_supported(Path::new("src/Component.TsX")));
        assert!(registry.is_supported(Path::new("src/Widget.VUE")));
        assert!(registry.is_supported(Path::new("src\\Nested\\Card.SVELTE")));
        assert!(!registry.is_supported(Path::new("src/script.py")));
        assert!(!registry.is_supported(Path::new("dir.ts\\Makefile")));
        assert!(!registry.is_supported(Path::new("src/")));

        let exts = registry.all_extensions();
        let mut sorted_exts = exts.clone();
        sorted_exts.sort();
        sorted_exts.dedup();
        assert_eq!(exts, sorted_exts);
        assert!(exts.contains(&".ts".to_string()));
        assert!(exts.contains(&".vue".to_string()));
        assert!(exts.contains(&".svelte".to_string()));

        assert_eq!(
            registry
                .frontend_for_path(Path::new("src/APP.TS"))
                .map(|f| f.name()),
            Some("js-ts")
        );
        assert!(registry.is_barrel_filename(Path::new("src/index.ts")));
        assert!(!registry.is_barrel_filename(Path::new("src/app.ts")));
    }

    #[test]
    fn test_registry_dispatches_python_alongside_js_ts_and_supports_overrides() {
        let temp = TempDir::new().unwrap();
        let src_dir = temp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let ts_entry = src_dir.join("main.ts");
        let ts_helper = src_dir.join("helper.ts");
        std::fs::write(&ts_helper, "export const x = 1;\n").unwrap();
        std::fs::write(&ts_entry, "import { x } from './helper';\n").unwrap();

        let config = Config::default();
        let resolver = Arc::new(PathResolver::with_extensions(
            temp.path().to_path_buf(),
            config.extensions.clone(),
            config.asset_extensions.clone(),
        ));
        let mut registry = FrontendRegistry::with_default_js_ts(resolver, &config);

        let mut py_modules = HashMap::new();
        py_modules.insert("app.utils".to_string(), PathBuf::from("app/utils.py"));
        registry.register(Arc::new(MockPythonFrontend::new(py_modules)));

        assert_eq!(registry.frontend_names(), vec!["js-ts", "python"]);
        assert!(registry.is_supported(Path::new("app/main.py")));
        assert!(registry.is_supported(Path::new("app/MAIN.PY")));
        assert!(registry.is_supported(Path::new("app/types.pyi")));
        assert!(registry.is_supported(Path::new("src/main.ts")));

        let all_exts = registry.all_extensions();
        assert!(all_exts.contains(&".py".to_string()));
        assert!(all_exts.contains(&".pyi".to_string()));
        assert!(all_exts.contains(&".ts".to_string()));

        // Dispatch .py to MockPythonFrontend
        assert_eq!(
            registry
                .frontend_for_path(Path::new("app/main.PY"))
                .map(|f| f.name()),
            Some("python")
        );
        let parsed_py = registry
            .parse_file(
                Path::new("app/main.py"),
                "from app.utils import compute, format_value\nimport pytest\n",
            )
            .expect("python frontend should handle .py")
            .unwrap();
        assert_eq!(parsed_py.imports.len(), 2);
        assert_eq!(parsed_py.imports[0].source, "app.utils");
        assert_eq!(
            parsed_py.imports[0].named_imports,
            vec!["compute", "format_value"]
        );
        assert_eq!(parsed_py.imports[1].source, "pytest");
        assert!(parsed_py.imports[1].is_namespace);

        assert_eq!(
            registry.resolve_import(Path::new("app/main.py"), "app.utils"),
            ResolveOutcome::Internal(PathBuf::from("app/utils.py"))
        );
        assert_eq!(
            registry.resolve_import(Path::new("app/main.py"), "pytest"),
            ResolveOutcome::External("pytest".to_string())
        );
        assert_eq!(
            registry.resolve_import(Path::new("app/main.py"), ".missing"),
            ResolveOutcome::Unresolved(".missing".to_string())
        );
        assert!(registry.is_barrel_filename(Path::new("app/__init__.py")));
        assert!(!registry.is_barrel_filename(Path::new("app/index.py")));

        // Dispatch .ts to JsTsFrontend
        assert_eq!(
            registry
                .frontend_for_path(Path::new("src/main.ts"))
                .map(|f| f.name()),
            Some("js-ts")
        );
        let parsed_ts = registry
            .parse_file(Path::new("src/main.ts"), "import { x } from './helper';\n")
            .expect("js-ts frontend should handle .ts")
            .unwrap();
        assert_eq!(parsed_ts.imports.len(), 1);
        assert_eq!(parsed_ts.imports[0].source, "./helper");
        assert_eq!(parsed_ts.imports[0].named_imports, vec!["x"]);
        assert_eq!(
            registry.resolve_import(&ts_entry, "./helper"),
            ResolveOutcome::Internal(PathBuf::from("src/helper.ts"))
        );
        assert!(registry.is_barrel_filename(Path::new("src/index.ts")));
        assert!(!registry.is_barrel_filename(Path::new("src/__init__.ts")));

        // Later registration overrides .ts without disturbing .js or .py
        registry.register(Arc::new(OverrideTsFrontend {
            extensions: vec![".TS".to_string()],
        }));
        assert_eq!(
            registry
                .frontend_for_path(Path::new("src/main.ts"))
                .map(|f| f.name()),
            Some("custom-ts")
        );
        assert_eq!(
            registry
                .frontend_for_path(Path::new("src/legacy.js"))
                .map(|f| f.name()),
            Some("js-ts")
        );
        assert_eq!(
            registry
                .frontend_for_path(Path::new("app/main.py"))
                .map(|f| f.name()),
            Some("python")
        );
        assert_eq!(
            registry.resolve_import(&ts_entry, "./helper"),
            ResolveOutcome::Unresolved("custom:./helper".to_string())
        );
        assert!(registry.is_barrel_filename(Path::new("src/barrel.ts")));
        assert!(!registry.is_barrel_filename(Path::new("src/index.ts")));
    }
}
