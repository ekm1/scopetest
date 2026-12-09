use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use oxc_resolver::{
    ResolveOptions, Resolver, TsConfig, TsconfigDiscovery, TsconfigOptions, TsconfigReferences,
};
use serde_json::Value as JsonValue;
use thiserror::Error;

const DEFAULT_EXTENSIONS: &[&str] = &[".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];

const DEFAULT_ASSET_EXTENSIONS: &[&str] = &[
    ".json", ".css", ".scss", ".sass", ".less", ".svg", ".png", ".jpg", ".jpeg", ".gif", ".webp",
    ".avif", ".ico", ".woff", ".woff2", ".ttf", ".eot", ".wasm", ".node", ".graphql", ".gql",
    ".yaml", ".yml", ".txt", ".md",
];

const IGNORED_WALK_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    ".hg",
    ".svn",
    "dist",
    "build",
    "out",
    "coverage",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    ".cache",
    ".scopetest",
    "target",
];

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    #[error("Could not resolve import: {0}")]
    NotFound(String),
    #[error("Failed to read tsconfig: {0}")]
    ConfigError(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveOutcome {
    Internal(PathBuf),
    External(String),
    Unresolved(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AliasPattern {
    Exact(String),
    Wildcard { prefix: String, suffix: String },
}

impl AliasPattern {
    fn from_key(key: &str) -> Option<Self> {
        if key.is_empty() {
            return None;
        }
        if let Some((prefix, suffix)) = key.split_once('*') {
            if prefix.is_empty() {
                // Ignore catch-all patterns like "*" or "*.ts" so bare npm packages
                // are not misclassified as unresolved internal aliases.
                return None;
            }
            Some(Self::Wildcard {
                prefix: prefix.to_string(),
                suffix: suffix.to_string(),
            })
        } else {
            Some(Self::Exact(key.to_string()))
        }
    }

    fn matches(&self, specifier: &str) -> bool {
        match self {
            Self::Exact(exact) => specifier == exact,
            Self::Wildcard { prefix, suffix } => {
                specifier.len() >= prefix.len() + suffix.len()
                    && specifier.starts_with(prefix.as_str())
                    && specifier.ends_with(suffix.as_str())
            }
        }
    }
}

#[derive(Debug)]
pub struct PathResolver {
    raw_root: PathBuf,
    canonical_root: PathBuf,
    all_extensions: Vec<String>,
    resolver: Resolver,
    workspace_resolver: Resolver,
    workspace_packages_rel: HashMap<String, PathBuf>,
    workspace_packages_abs: HashMap<String, PathBuf>,
    discovered_tsconfigs: Vec<PathBuf>,
    extra_config_files: Vec<PathBuf>,
    tsconfig_alias_patterns: Vec<AliasPattern>,
    manual_tsconfig: Option<PathBuf>,
}

impl PathResolver {
    pub fn new(root: PathBuf) -> Self {
        Self::with_extensions(
            root,
            DEFAULT_EXTENSIONS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            DEFAULT_ASSET_EXTENSIONS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        )
    }

    pub fn with_extensions(
        root: PathBuf,
        extensions: Vec<String>,
        asset_extensions: Vec<String>,
    ) -> Self {
        let abs_raw = if root.is_relative() {
            std::env::current_dir()
                .map(|cwd| normalize_path(&cwd.join(&root)))
                .unwrap_or_else(|_| normalize_path(&root))
        } else {
            normalize_path(&root)
        };
        let canonical_root = canonicalize_with_existing_ancestor(&abs_raw);

        let all_extensions = merge_extensions(extensions, asset_extensions);
        let resolver = build_oxc_resolver(
            &canonical_root,
            &all_extensions,
            TsconfigDiscovery::Auto,
            false,
        );
        let workspace_resolver = build_oxc_resolver(
            &canonical_root,
            &all_extensions,
            TsconfigDiscovery::Auto,
            true,
        );

        let (workspace_packages_rel, workspace_packages_abs) =
            discover_workspace_packages(&canonical_root);
        let discovered = discover_config_files(&canonical_root);
        let discovered_tsconfigs = discovered.tsconfigs;

        let mut tsconfig_alias_patterns = Vec::new();
        let mut seen_tsconfigs = HashSet::new();
        let mut extra_configs_set: BTreeSet<PathBuf> =
            discovered.package_jsons.into_iter().collect();
        let pnpm_workspace = canonical_root.join("pnpm-workspace.yaml");
        if pnpm_workspace.is_file() {
            extra_configs_set.insert(pnpm_workspace);
        }

        for tsconfig_path in &discovered_tsconfigs {
            if let Ok(ts) = resolver.resolve_tsconfig(tsconfig_path) {
                collect_alias_patterns_from_tsconfig(
                    &ts,
                    &mut seen_tsconfigs,
                    &mut tsconfig_alias_patterns,
                );
                collect_oxc_extended_configs(&ts, &mut extra_configs_set);
            }
            collect_jsonc_extends_chain(tsconfig_path, &mut extra_configs_set);
        }
        let extra_config_files: Vec<PathBuf> = extra_configs_set.into_iter().collect();

        Self {
            raw_root: abs_raw,
            canonical_root,
            all_extensions,
            resolver,
            workspace_resolver,
            workspace_packages_rel,
            workspace_packages_abs,
            discovered_tsconfigs,
            extra_config_files,
            tsconfig_alias_patterns,
            manual_tsconfig: None,
        }
    }

    pub fn load_tsconfig(&mut self, tsconfig_path: &Path) -> Result<(), ResolveError> {
        let joined = if tsconfig_path.is_relative() {
            self.canonical_root.join(tsconfig_path)
        } else if let Ok(rel) = tsconfig_path.strip_prefix(&self.raw_root) {
            self.canonical_root.join(rel)
        } else {
            tsconfig_path.to_path_buf()
        };
        let abs_path = canonicalize_with_existing_ancestor(&joined);

        let discovery = TsconfigDiscovery::Manual(TsconfigOptions {
            config_file: abs_path.clone(),
            references: TsconfigReferences::Auto,
        });
        let new_resolver =
            build_oxc_resolver(&self.canonical_root, &self.all_extensions, discovery, false);
        let loaded = new_resolver
            .resolve_tsconfig(&abs_path)
            .map_err(|e| ResolveError::ConfigError(e.to_string()))?;

        let loaded_path = canonicalize_with_existing_ancestor(loaded.path());
        if !self.discovered_tsconfigs.iter().any(|p| p == &loaded_path) {
            self.discovered_tsconfigs.push(loaded_path.clone());
            self.discovered_tsconfigs.sort();
        }
        self.manual_tsconfig = Some(loaded_path.clone());

        let mut extra_set: BTreeSet<PathBuf> = self.extra_config_files.iter().cloned().collect();
        collect_oxc_extended_configs(&loaded, &mut extra_set);
        collect_jsonc_extends_chain(&loaded_path, &mut extra_set);
        self.extra_config_files = extra_set.into_iter().collect();

        let mut patterns = Vec::new();
        let mut seen = HashSet::new();
        collect_alias_patterns_from_tsconfig(&loaded, &mut seen, &mut patterns);
        for path in &self.discovered_tsconfigs {
            if let Ok(ts) = new_resolver.resolve_tsconfig(path) {
                collect_alias_patterns_from_tsconfig(&ts, &mut seen, &mut patterns);
            }
        }
        self.tsconfig_alias_patterns = patterns;
        self.resolver = new_resolver;

        Ok(())
    }

    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    pub fn to_relative(&self, path: &Path) -> PathBuf {
        let joined = if path.is_relative() {
            self.canonical_root.join(path)
        } else if let Ok(rel) = path.strip_prefix(&self.raw_root) {
            self.canonical_root.join(rel)
        } else {
            path.to_path_buf()
        };
        let canonical = canonicalize_with_existing_ancestor(&joined);
        if let Ok(rel) = canonical.strip_prefix(&self.canonical_root) {
            normalize_path(rel)
        } else {
            canonical
        }
    }

    pub fn workspace_packages(&self) -> &HashMap<String, PathBuf> {
        &self.workspace_packages_rel
    }

    pub fn discovered_tsconfigs(&self) -> Vec<PathBuf> {
        self.discovered_tsconfigs.clone()
    }

    pub fn extra_config_files(&self) -> &[PathBuf] {
        &self.extra_config_files
    }

    pub fn clear_cache(&self) {
        self.resolver.clear_cache();
        self.workspace_resolver.clear_cache();
    }

    pub fn tsconfig_fingerprint(&self) -> [u8; 32] {
        let mut files: BTreeSet<PathBuf> = BTreeSet::new();

        // Include all root tsconfig*.json, jsconfig*.json, package.json, pnpm-workspace.yaml
        if let Ok(entries) = std::fs::read_dir(&self.canonical_root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file()
                    && let Some(name) = path.file_name().and_then(|n| n.to_str())
                    && (is_tsconfig_filename(name)
                        || name == "package.json"
                        || name == "pnpm-workspace.yaml")
                {
                    files.insert(path);
                }
            }
        }

        // Also include all discovered tsconfigs, manual override, extra config files
        // (nested package.json files and extended ancestor configs), and workspace package.json files
        for path in &self.discovered_tsconfigs {
            if path.is_file() {
                files.insert(path.clone());
            }
        }
        if let Some(manual) = &self.manual_tsconfig
            && manual.is_file()
        {
            files.insert(manual.clone());
        }
        for path in &self.extra_config_files {
            if path.is_file() {
                files.insert(path.clone());
            }
        }
        for pkg_dir in self.workspace_packages_abs.values() {
            let pkg_json = pkg_dir.join("package.json");
            if pkg_json.is_file() {
                files.insert(pkg_json);
            }
        }

        let mut hasher = blake3::Hasher::new();
        for file_path in files {
            if let Ok(bytes) = std::fs::read(&file_path) {
                let rel_key = file_path
                    .strip_prefix(&self.canonical_root)
                    .unwrap_or(&file_path);
                let key_str = to_slash_string(rel_key);
                hasher.update(key_str.as_bytes());
                hasher.update(&[0u8]);
                let len_u64 = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                hasher.update(&len_u64.to_le_bytes());
                hasher.update(&bytes);
            }
        }

        *hasher.finalize().as_bytes()
    }

    pub fn resolve_outcome(&self, from: &Path, import_path: &str) -> ResolveOutcome {
        if import_path.is_empty() {
            return ResolveOutcome::Unresolved(String::new());
        }

        let specifier = strip_query_and_hash(import_path);
        if specifier.is_empty() {
            return ResolveOutcome::Unresolved(import_path.to_string());
        }

        let from_abs = self.absolutize_from(from);
        let is_internal_prefix = looks_internal_prefix(specifier);

        // Workspace source-entry resolution BEFORE node_modules dist trap
        let workspace_pkg_match = if !is_internal_prefix {
            let (pkg_name, _) = parse_package_specifier(specifier);
            if self.workspace_packages_abs.contains_key(pkg_name) {
                if let Some(rel_path) = self.resolve_workspace_specifier(specifier) {
                    return ResolveOutcome::Internal(rel_path);
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        // Main oxc_resolver resolution (handles relative, root-relative via roots, tsconfig paths/baseUrl,
        // #imports, extension_alias, and node_modules)
        if let Ok(resolution) = self.resolver.resolve_file(&from_abs, specifier)
            && let Some(rel_path) = self.classify_resolved_internal(resolution.path())
        {
            return ResolveOutcome::Internal(rel_path);
        }

        // Classification on failure or external (node_modules)
        if is_internal_prefix
            || workspace_pkg_match
            || self.matches_tsconfig_alias(&from_abs, specifier)
        {
            ResolveOutcome::Unresolved(specifier.to_string())
        } else {
            ResolveOutcome::External(extract_external_package_name(specifier))
        }
    }

    pub fn resolve(&self, from: &Path, import_path: &str) -> Result<PathBuf, ResolveError> {
        match self.resolve_outcome(from, import_path) {
            ResolveOutcome::Internal(rel_path) => Ok(self.canonical_root.join(rel_path)),
            ResolveOutcome::External(pkg_name) => Err(ResolveError::NotFound(format!(
                "External module: {pkg_name}"
            ))),
            ResolveOutcome::Unresolved(specifier) => Err(ResolveError::NotFound(specifier)),
        }
    }

    fn absolutize_from(&self, from: &Path) -> PathBuf {
        let joined = if from.is_relative() {
            self.canonical_root.join(from)
        } else if let Ok(rel) = from.strip_prefix(&self.raw_root) {
            self.canonical_root.join(rel)
        } else {
            from.to_path_buf()
        };
        let normalized = normalize_path(&joined);
        if normalized == self.canonical_root || normalized.is_dir() {
            return normalized.join("__entry__.ts");
        }
        if let (Some(parent), Some(file_name)) = (normalized.parent(), normalized.file_name()) {
            canonicalize_with_existing_ancestor(parent).join(file_name)
        } else {
            normalized
        }
    }

    fn classify_resolved_internal(&self, resolved: &Path) -> Option<PathBuf> {
        let canonical = canonicalize_with_existing_ancestor(resolved);
        let rel = canonical.strip_prefix(&self.canonical_root).ok()?;
        if is_in_node_modules(rel) {
            return None;
        }

        if let Some(remapped) = self.try_remap_workspace_dist(&canonical) {
            let remapped_canon = canonicalize_with_existing_ancestor(&remapped);
            if let Ok(remapped_rel) = remapped_canon.strip_prefix(&self.canonical_root)
                && !is_in_node_modules(remapped_rel)
            {
                return Some(normalize_path(remapped_rel));
            }
        }

        Some(normalize_path(rel))
    }

    fn matches_tsconfig_alias(&self, from_abs: &Path, specifier: &str) -> bool {
        if let Ok(Some(ts)) = self.resolver.find_tsconfig(from_abs) {
            let mut seen = HashSet::new();
            let mut patterns = Vec::new();
            collect_alias_patterns_from_tsconfig(&ts, &mut seen, &mut patterns);
            return patterns.iter().any(|pat| pat.matches(specifier));
        }

        self.tsconfig_alias_patterns
            .iter()
            .any(|pat| pat.matches(specifier))
    }

    fn resolve_workspace_specifier(&self, specifier: &str) -> Option<PathBuf> {
        let (pkg_name, subpath) = parse_package_specifier(specifier);
        let pkg_dir = self.workspace_packages_abs.get(pkg_name)?;
        let pkg_json = read_json_value(&pkg_dir.join("package.json"));

        let resolved_abs = if subpath.is_empty() {
            self.resolve_workspace_root_entry(pkg_dir, pkg_name, pkg_json.as_ref())
        } else {
            self.resolve_workspace_subpath_entry(pkg_dir, specifier, subpath, pkg_json.as_ref())
        }?;

        self.classify_resolved_internal(&resolved_abs)
    }

    fn resolve_workspace_root_entry(
        &self,
        pkg_dir: &Path,
        pkg_name: &str,
        pkg_json: Option<&JsonValue>,
    ) -> Option<PathBuf> {
        // 1. Prefer "source" field in package.json
        if let Some(source) = pkg_json
            .and_then(|j| j.get("source"))
            .and_then(|v| v.as_str())
            && let Some(resolved) = self.resolve_pkg_entry_target(pkg_dir, source)
        {
            return Some(resolved);
        }

        // 2. Prefer "exports" with "source" or "development" condition
        if let Some(exports) = pkg_json.and_then(|j| j.get("exports"))
            && let Some(target) = extract_exports_source_target(exports, ".")
            && let Some(resolved) = self.resolve_pkg_entry_target(pkg_dir, &target)
        {
            return Some(resolved);
        }

        // 3. Try "src/index" with configured extensions
        if let Some(resolved) = self.resolve_pkg_relative(pkg_dir, "./src/index") {
            return Some(resolved);
        }

        // 4. Fallback to "module" / "main", mapping dist/build/lib -> src when source exists
        for field in ["module", "main"] {
            if let Some(entry) = pkg_json.and_then(|j| j.get(field)).and_then(|v| v.as_str()) {
                if let Some(src_path) = self.map_workspace_dist_entry_str(pkg_dir, entry) {
                    return Some(src_path);
                }
                if let Some(resolved) = self.resolve_pkg_relative(pkg_dir, &to_pkg_relative(entry))
                {
                    return Some(resolved);
                }
            }
        }

        // 5. Fallback to source-configured oxc_resolver inside pkg_dir (exports self-resolve or dir ".")
        let pkg_anchor = pkg_dir.join("package.json");
        if let Ok(res) = self.workspace_resolver.resolve_file(&pkg_anchor, pkg_name) {
            let path = res.path();
            if let Some(remapped) = self.try_remap_workspace_dist(path) {
                return Some(remapped);
            }
            return Some(path.to_path_buf());
        }

        if let Ok(res) = self.workspace_resolver.resolve_file(&pkg_anchor, ".") {
            let path = res.path();
            if let Some(remapped) = self.try_remap_workspace_dist(path) {
                return Some(remapped);
            }
            return Some(path.to_path_buf());
        }

        None
    }

    fn resolve_workspace_subpath_entry(
        &self,
        pkg_dir: &Path,
        specifier: &str,
        subpath: &str,
        pkg_json: Option<&JsonValue>,
    ) -> Option<PathBuf> {
        let subpath_trimmed = subpath.trim_start_matches('/');
        if subpath_trimmed.is_empty() {
            let (pkg_name, _) = parse_package_specifier(specifier);
            return self.resolve_workspace_root_entry(pkg_dir, pkg_name, pkg_json);
        }

        // 1. Prefer "exports" with "source" or "development" condition for "./<subpath>"
        let exports_key = format!("./{subpath_trimmed}");
        if let Some(exports) = pkg_json.and_then(|j| j.get("exports"))
            && let Some(target) = extract_exports_source_target(exports, &exports_key)
            && let Some(resolved) = self.resolve_pkg_entry_target(pkg_dir, &target)
        {
            return Some(resolved);
        }

        // 2. If subpath explicitly enters dist/build/lib, try mapping to src/ first
        let subpath_path = Path::new(subpath_trimmed);
        if is_output_dir_path(subpath_path)
            && let Some(src_path) = self.map_workspace_dist_to_src(pkg_dir, subpath_path)
        {
            return Some(src_path);
        }

        // 3. Try pkg_dir.join(subpath) and pkg_dir/src/<subpath>
        let direct_resolved = self.resolve_pkg_relative(pkg_dir, &format!("./{subpath_trimmed}"));
        if let Some(ref direct_path) = direct_resolved {
            if let Some(remapped) = self.try_remap_workspace_dist(direct_path) {
                return Some(remapped);
            }
            // If direct path hit a root .d.ts / .js shim while src/<subpath> has a TS source file, prefer src/
            if !subpath_trimmed.starts_with("src/")
                && is_declaration_or_js_file(direct_path)
                && let Some(src_path) =
                    self.resolve_pkg_relative(pkg_dir, &format!("./src/{subpath_trimmed}"))
            {
                return Some(src_path);
            }
            return Some(direct_path.clone());
        }

        if !subpath_trimmed.starts_with("src/")
            && let Some(src_path) =
                self.resolve_pkg_relative(pkg_dir, &format!("./src/{subpath_trimmed}"))
        {
            return Some(src_path);
        }

        // 4. Fallback to oxc_resolver self-package resolution (e.g. custom exports remapping)
        let pkg_anchor = pkg_dir.join("package.json");
        if let Ok(res) = self.workspace_resolver.resolve_file(&pkg_anchor, specifier) {
            let path = res.path();
            if let Some(remapped) = self.try_remap_workspace_dist(path) {
                return Some(remapped);
            }
            return Some(path.to_path_buf());
        }

        None
    }

    fn resolve_pkg_entry_target(&self, pkg_dir: &Path, target: &str) -> Option<PathBuf> {
        if let Some(src_path) = self.map_workspace_dist_entry_str(pkg_dir, target) {
            return Some(src_path);
        }
        self.resolve_pkg_relative(pkg_dir, &to_pkg_relative(target))
    }

    fn resolve_pkg_relative(&self, pkg_dir: &Path, rel_specifier: &str) -> Option<PathBuf> {
        let pkg_anchor = pkg_dir.join("package.json");
        self.workspace_resolver
            .resolve_file(&pkg_anchor, rel_specifier)
            .ok()
            .map(|r| r.into_path_buf())
    }

    fn try_remap_workspace_dist(&self, resolved: &Path) -> Option<PathBuf> {
        // Prefer longest matching workspace package directory in case of nested packages.
        let best_pkg = self
            .workspace_packages_abs
            .values()
            .filter_map(|pkg_dir| {
                resolved
                    .strip_prefix(pkg_dir)
                    .ok()
                    .map(|rel| (pkg_dir, rel))
            })
            .max_by_key(|(pkg_dir, _)| pkg_dir.as_os_str().len());

        let (pkg_dir, pkg_rel) = best_pkg?;
        self.map_workspace_dist_to_src(pkg_dir, pkg_rel)
    }

    fn map_workspace_dist_entry_str(&self, pkg_dir: &Path, entry: &str) -> Option<PathBuf> {
        let trimmed = entry
            .trim()
            .trim_start_matches("./")
            .trim_start_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        self.map_workspace_dist_to_src(pkg_dir, Path::new(trimmed))
    }

    fn map_workspace_dist_to_src(&self, pkg_dir: &Path, pkg_rel: &Path) -> Option<PathBuf> {
        let parts: Vec<String> = pkg_rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => s.to_str().map(str::to_string),
                _ => None,
            })
            .collect();

        let first = parts.first()?.as_str();
        if !matches!(first, "dist" | "build" | "lib") {
            return None;
        }

        let after_out = &parts[1..];
        if after_out.is_empty() {
            return self.resolve_pkg_relative(pkg_dir, "./src/index");
        }

        let mut candidate_slices: Vec<&[String]> = vec![after_out];
        if after_out.len() >= 2
            && matches!(
                after_out[0].as_str(),
                "esm" | "cjs" | "mjs" | "umd" | "es" | "commonjs" | "module"
            )
        {
            candidate_slices.push(&after_out[1..]);
        }

        for slice in candidate_slices {
            let joined = slice.join("/");
            if let Some(resolved) = self.resolve_pkg_relative(pkg_dir, &format!("./src/{joined}")) {
                return Some(resolved);
            }

            if let Some(stem) = strip_known_output_extension(&joined)
                && let Some(resolved) = self.resolve_pkg_relative(pkg_dir, &format!("./src/{stem}"))
            {
                return Some(resolved);
            }
        }

        None
    }
}

fn build_oxc_resolver(
    canonical_root: &Path,
    all_extensions: &[String],
    tsconfig_discovery: TsconfigDiscovery,
    allow_exports_in_dir: bool,
) -> Resolver {
    let options = ResolveOptions {
        tsconfig: Some(tsconfig_discovery),
        roots: vec![canonical_root.to_path_buf()],
        extensions: all_extensions.to_vec(),
        extension_alias: vec![
            (
                ".js".to_string(),
                vec![
                    ".ts".to_string(),
                    ".tsx".to_string(),
                    ".js".to_string(),
                    ".d.ts".to_string(),
                ],
            ),
            (
                ".jsx".to_string(),
                vec![".tsx".to_string(), ".jsx".to_string()],
            ),
            (
                ".mjs".to_string(),
                vec![".mts".to_string(), ".mjs".to_string()],
            ),
            (
                ".cjs".to_string(),
                vec![".cts".to_string(), ".cjs".to_string()],
            ),
        ],
        condition_names: vec![
            "source".to_string(),
            "development".to_string(),
            "import".to_string(),
            "require".to_string(),
            "types".to_string(),
            "default".to_string(),
        ],
        main_fields: vec![
            "source".to_string(),
            "module".to_string(),
            "main".to_string(),
            "types".to_string(),
        ],
        symlinks: true,
        allow_package_exports_in_directory_resolve: allow_exports_in_dir,
        ..ResolveOptions::default()
    };
    Resolver::new(options)
}

fn merge_extensions(extensions: Vec<String>, asset_extensions: Vec<String>) -> Vec<String> {
    let mut merged = Vec::new();
    let mut seen = HashSet::new();
    for raw in extensions.into_iter().chain(asset_extensions) {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "." {
            continue;
        }
        let normalized = if trimmed.starts_with('.') {
            trimmed.to_string()
        } else {
            format!(".{trimmed}")
        };
        if seen.insert(normalized.clone()) {
            merged.push(normalized);
        }
    }
    merged
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut components: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match components.last() {
                Some(Component::Normal(_)) => {
                    components.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::ParentDir | Component::CurDir) | None => {
                    components.push(Component::ParentDir);
                }
            },
            c => components.push(c),
        }
    }
    components.iter().collect()
}

fn canonicalize_with_existing_ancestor(path: &Path) -> PathBuf {
    let normalized = normalize_path(path);
    if let Ok(canonical) = std::fs::canonicalize(&normalized) {
        return canonical;
    }

    let mut tail = Vec::new();
    let mut current = normalized.as_path();
    while let Some(file_name) = current.file_name() {
        tail.push(file_name.to_os_string());
        let Some(parent) = current.parent() else {
            break;
        };
        if let Ok(canonical_parent) = std::fs::canonicalize(parent) {
            let mut out = canonical_parent;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return normalize_path(&out);
        }
        current = parent;
    }

    normalized
}

fn strip_query_and_hash(raw: &str) -> &str {
    if raw.is_empty() {
        return raw;
    }
    // Preserve leading '#' for Node.js package subpath imports (e.g. "#utils?raw").
    let start = usize::from(raw.starts_with('#'));
    let cut = raw[start..]
        .find(['?', '#'])
        .map_or(raw.len(), |idx| start + idx);
    let stripped = &raw[..cut];
    if stripped.is_empty() { raw } else { stripped }
}

fn looks_internal_prefix(specifier: &str) -> bool {
    specifier.is_empty()
        || specifier == "."
        || specifier == ".."
        || specifier.starts_with("./")
        || specifier.starts_with("../")
        || specifier.starts_with(".\\")
        || specifier.starts_with("..\\")
        || specifier.starts_with('/')
        || specifier.starts_with('\\')
        || specifier.starts_with('#')
        || specifier.starts_with("~/")
        || specifier.starts_with("@/")
}

fn parse_package_specifier(specifier: &str) -> (&str, &str) {
    if specifier.starts_with('@')
        && let Some(first_slash) = specifier.find('/')
    {
        if let Some(second_slash_rel) = specifier[first_slash + 1..].find('/') {
            let split_at = first_slash + 1 + second_slash_rel;
            return (&specifier[..split_at], &specifier[split_at + 1..]);
        }
        return (specifier, "");
    }

    if let Some(slash) = specifier.find('/') {
        (&specifier[..slash], &specifier[slash + 1..])
    } else {
        (specifier, "")
    }
}

fn extract_external_package_name(specifier: &str) -> String {
    let (pkg_name, _) = parse_package_specifier(specifier);
    pkg_name.to_string()
}

fn is_in_node_modules(rel_path: &Path) -> bool {
    rel_path
        .components()
        .any(|c| matches!(c, Component::Normal(part) if part == "node_modules"))
}

fn is_output_dir_path(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(Component::Normal(s)) if s == "dist" || s == "build" || s == "lib"
    )
}

fn is_declaration_or_js_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.ends_with(".d.ts")
        || name.ends_with(".d.mts")
        || name.ends_with(".d.cts")
        || name.ends_with(".js")
        || name.ends_with(".jsx")
        || name.ends_with(".mjs")
        || name.ends_with(".cjs")
}

fn strip_known_output_extension(path_str: &str) -> Option<&str> {
    for suffix in [".d.ts", ".d.mts", ".d.cts"] {
        if let Some(stripped) = path_str.strip_suffix(suffix) {
            return Some(stripped);
        }
    }
    let last_slash = path_str.rfind('/');
    let dot = path_str.rfind('.')?;
    if last_slash.is_none_or(|slash| dot > slash) && dot > 0 {
        Some(&path_str[..dot])
    } else {
        None
    }
}

fn to_pkg_relative(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.starts_with("./") || trimmed.starts_with("../") {
        trimmed.to_string()
    } else if let Some(rest) = trimmed.strip_prefix('/') {
        format!("./{rest}")
    } else {
        format!("./{trimmed}")
    }
}

fn to_slash_string(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn read_json_value(path: &Path) -> Option<JsonValue> {
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

fn extract_exports_source_target(exports: &JsonValue, subpath_key: &str) -> Option<String> {
    let (entry, pattern_match): (&JsonValue, Option<&str>) = match exports {
        JsonValue::Object(map) => {
            let has_subpath_keys = map.keys().any(|k| k.starts_with('.'));
            if has_subpath_keys {
                if let Some(exact) = map.get(subpath_key) {
                    (exact, None)
                } else {
                    let mut best: Option<(&str, &JsonValue, &str)> = None;
                    for (key, val) in map {
                        if let Some((prefix, suffix)) = key.split_once('*')
                            && !suffix.contains('*')
                            && subpath_key.len() >= prefix.len() + suffix.len()
                            && subpath_key.starts_with(prefix)
                            && subpath_key.ends_with(suffix)
                        {
                            let matched =
                                &subpath_key[prefix.len()..subpath_key.len() - suffix.len()];
                            let replace = best.is_none_or(|(best_key, _, _)| {
                                let best_prefix = best_key.find('*').unwrap_or(0);
                                (prefix.len(), key.len()) > (best_prefix, best_key.len())
                            });
                            if replace {
                                best = Some((key.as_str(), val, matched));
                            }
                        }
                    }
                    let (_, val, matched) = best?;
                    (val, Some(matched))
                }
            } else if subpath_key == "." {
                (exports, None)
            } else {
                return None;
            }
        }
        _ => return None,
    };

    let raw_target = find_source_or_dev_target(entry, false)?;
    Some(match pattern_match {
        Some(matched) => raw_target.replace('*', matched),
        None => raw_target,
    })
}

fn find_source_or_dev_target(value: &JsonValue, matched_source_or_dev: bool) -> Option<String> {
    match value {
        JsonValue::String(s) => {
            if matched_source_or_dev {
                Some(s.clone())
            } else {
                None
            }
        }
        JsonValue::Array(arr) => arr
            .iter()
            .find_map(|item| find_source_or_dev_target(item, matched_source_or_dev)),
        JsonValue::Object(map) => {
            for cond in ["source", "development"] {
                if let Some(v) = map.get(cond)
                    && let Some(found) = find_source_or_dev_target(v, true)
                {
                    return Some(found);
                }
            }
            for cond in ["import", "module", "require", "node", "browser", "default"] {
                if let Some(v) = map.get(cond)
                    && let Some(found) = find_source_or_dev_target(v, matched_source_or_dev)
                {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn discover_workspace_packages(
    canonical_root: &Path,
) -> (HashMap<String, PathBuf>, HashMap<String, PathBuf>) {
    let mut raw_patterns = Vec::new();

    if let Some(pkg_json) = read_json_value(&canonical_root.join("package.json"))
        && let Some(workspaces) = pkg_json.get("workspaces")
    {
        match workspaces {
            JsonValue::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        raw_patterns.push(s.to_string());
                    }
                }
            }
            JsonValue::Object(obj) => {
                if let Some(JsonValue::Array(arr)) = obj.get("packages") {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            raw_patterns.push(s.to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let pnpm_workspace = canonical_root.join("pnpm-workspace.yaml");
    if let Ok(content) = std::fs::read_to_string(&pnpm_workspace)
        && let Ok(yaml) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&content)
        && let Some(packages) = yaml.get("packages").and_then(|v| v.as_sequence())
    {
        for item in packages {
            if let Some(s) = item.as_str() {
                raw_patterns.push(s.to_string());
            }
        }
    }

    if raw_patterns.is_empty() {
        return (HashMap::new(), HashMap::new());
    }

    let mut pos_builder = GlobSetBuilder::new();
    let mut neg_builder = GlobSetBuilder::new();
    let mut has_positive = false;
    let mut has_recursive_glob = false;
    let mut max_segments: usize = 0;

    for raw in raw_patterns {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (is_neg, body) = if let Some(rest) = trimmed.strip_prefix('!') {
            (true, rest.trim())
        } else {
            (false, trimmed)
        };

        let normalized = normalize_workspace_glob(body);
        if normalized.is_empty() || normalized == "." {
            continue;
        }

        let Ok(glob) = GlobBuilder::new(&normalized)
            .literal_separator(true)
            .build()
        else {
            continue;
        };

        if is_neg {
            neg_builder.add(glob);
        } else {
            has_positive = true;
            if normalized.contains("**") {
                has_recursive_glob = true;
            } else {
                let segs = normalized.split('/').filter(|s| !s.is_empty()).count();
                max_segments = max_segments.max(segs);
            }
            pos_builder.add(glob);
        }
    }

    if !has_positive {
        return (HashMap::new(), HashMap::new());
    }

    let Ok(pos_set) = pos_builder.build() else {
        return (HashMap::new(), HashMap::new());
    };
    let neg_set = neg_builder.build().unwrap_or_else(|_| GlobSet::empty());
    let max_depth = if has_recursive_glob {
        None
    } else {
        Some(max_segments)
    };

    let mut rel_map = HashMap::new();
    let mut abs_map = HashMap::new();
    let mut ancestors = HashSet::new();
    ancestors.insert(canonical_root.to_path_buf());

    let mut ctx = WorkspaceWalkCtx {
        canonical_root,
        max_depth,
        pos_set: &pos_set,
        neg_set: &neg_set,
        ancestors: &mut ancestors,
        rel_map: &mut rel_map,
        abs_map: &mut abs_map,
    };
    walk_workspace_dirs(&mut ctx, canonical_root, 0, false);

    (rel_map, abs_map)
}

fn is_ignored_walk_dir(name: &str) -> bool {
    IGNORED_WALK_DIRS.contains(&name)
}

fn normalize_workspace_glob(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut pat = replaced.trim();
    while let Some(rest) = pat.strip_prefix("./") {
        pat = rest;
    }
    pat = pat.trim_start_matches('/').trim_end_matches('/');
    pat.to_string()
}

struct WorkspaceWalkCtx<'a> {
    canonical_root: &'a Path,
    max_depth: Option<usize>,
    pos_set: &'a GlobSet,
    neg_set: &'a GlobSet,
    ancestors: &'a mut HashSet<PathBuf>,
    rel_map: &'a mut HashMap<String, PathBuf>,
    abs_map: &'a mut HashMap<String, PathBuf>,
}

fn walk_workspace_dirs(
    ctx: &mut WorkspaceWalkCtx<'_>,
    current_dir: &Path,
    depth: usize,
    inside_symlink: bool,
) {
    if ctx.max_depth.is_some_and(|max| depth >= max) {
        return;
    }

    let Ok(entries) = std::fs::read_dir(current_dir) else {
        return;
    };

    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_ignored_walk_dir(name) {
            continue;
        }

        let (is_dir, is_symlink) = match entry.file_type() {
            Ok(ft) if ft.is_dir() => (true, false),
            Ok(ft) if ft.is_symlink() => (path.is_dir(), true),
            _ => (false, false),
        };
        if is_dir {
            subdirs.push((path, is_symlink));
        }
    }
    subdirs.sort_by(|a, b| a.0.cmp(&b.0));

    for (dir_path, is_symlink) in subdirs {
        let next_inside_symlink = inside_symlink || is_symlink;
        let canonical_dir = if next_inside_symlink {
            std::fs::canonicalize(&dir_path).unwrap_or_else(|_| dir_path.clone())
        } else {
            dir_path.clone()
        };
        if !ctx.ancestors.insert(canonical_dir.clone()) {
            continue;
        }

        let walk_rel = dir_path
            .strip_prefix(ctx.canonical_root)
            .unwrap_or(&dir_path);
        let rel_slash = to_slash_string(walk_rel);
        let rel_slash_trailing = format!("{rel_slash}/");

        let is_negated =
            ctx.neg_set.is_match(&rel_slash) || ctx.neg_set.is_match(&rel_slash_trailing);

        if !is_negated && ctx.pos_set.is_match(&rel_slash) {
            let pkg_json_path = canonical_dir.join("package.json");
            if pkg_json_path.is_file()
                && let Some(pkg_json) = read_json_value(&pkg_json_path)
                && let Some(name) = pkg_json
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            {
                let rel_dir = canonical_dir
                    .strip_prefix(ctx.canonical_root)
                    .map(normalize_path)
                    .unwrap_or_else(|_| normalize_path(walk_rel));
                ctx.rel_map.insert(name.to_string(), rel_dir);
                ctx.abs_map.insert(name.to_string(), canonical_dir.clone());
            }
        }

        walk_workspace_dirs(ctx, &dir_path, depth + 1, next_inside_symlink);
        ctx.ancestors.remove(&canonical_dir);
    }
}

fn is_tsconfig_filename(name: &str) -> bool {
    (name.starts_with("tsconfig") && name.ends_with(".json"))
        || name == "jsconfig.json"
        || (name.starts_with("jsconfig.") && name.ends_with(".json"))
}

struct DiscoveredConfigs {
    tsconfigs: Vec<PathBuf>,
    package_jsons: Vec<PathBuf>,
}

fn discover_config_files(canonical_root: &Path) -> DiscoveredConfigs {
    let mut tsconfigs = Vec::new();
    let mut package_jsons = Vec::new();

    let walker = WalkBuilder::new(canonical_root)
        .hidden(true)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let is_dir = entry
                .file_type()
                .is_some_and(|ft| ft.is_dir() || (ft.is_symlink() && entry.path().is_dir()));
            if is_dir
                && let Some(name) = entry.file_name().to_str()
                && is_ignored_walk_dir(name)
            {
                return false;
            }
            true
        })
        .build();

    for entry in walker.flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let is_file = entry
            .file_type()
            .is_some_and(|ft| ft.is_file() || (ft.is_symlink() && entry.path().is_file()));
        if !is_file {
            continue;
        }
        let kind = match entry.file_name().to_str() {
            Some(name) if is_tsconfig_filename(name) => Some(true),
            Some("package.json") => Some(false),
            _ => None,
        };
        match kind {
            Some(true) => tsconfigs.push(entry.into_path()),
            Some(false) => package_jsons.push(entry.into_path()),
            None => {}
        }
    }

    tsconfigs.sort();
    tsconfigs.dedup();
    package_jsons.sort();
    package_jsons.dedup();

    DiscoveredConfigs {
        tsconfigs,
        package_jsons,
    }
}

fn collect_oxc_extended_configs(tsconfig: &TsConfig, out: &mut BTreeSet<PathBuf>) {
    let mut seen = HashSet::new();
    collect_oxc_extended_configs_inner(tsconfig, &mut seen, out);
}

fn collect_oxc_extended_configs_inner(
    tsconfig: &TsConfig,
    seen: &mut HashSet<PathBuf>,
    out: &mut BTreeSet<PathBuf>,
) {
    if !seen.insert(tsconfig.path().to_path_buf()) {
        return;
    }
    for ext_path in tsconfig.extended_paths() {
        if ext_path.is_file() {
            out.insert(canonicalize_with_existing_ancestor(ext_path));
        }
    }
    for reference in &tsconfig.references_resolved {
        let ref_path = reference.path();
        if ref_path.is_file() {
            out.insert(canonicalize_with_existing_ancestor(ref_path));
        }
        collect_oxc_extended_configs_inner(reference, seen, out);
    }
}

fn collect_jsonc_extends_chain(start_path: &Path, out: &mut BTreeSet<PathBuf>) {
    let mut visited = HashSet::new();
    let start_canon = canonicalize_with_existing_ancestor(start_path);
    visited.insert(start_canon.clone());
    collect_jsonc_extends_recursive(&start_canon, &mut visited, out);
}

fn collect_jsonc_extends_recursive(
    config_path: &Path,
    visited: &mut HashSet<PathBuf>,
    out: &mut BTreeSet<PathBuf>,
) {
    let Ok(content) = std::fs::read_to_string(config_path) else {
        return;
    };
    let Some(json) = parse_jsonc_value(&content) else {
        return;
    };
    let Some(extends_val) = json.get("extends") else {
        return;
    };

    let mut specifiers = Vec::new();
    match extends_val {
        JsonValue::String(s) => specifiers.push(s.as_str()),
        JsonValue::Array(arr) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    specifiers.push(s);
                }
            }
        }
        _ => return,
    }

    let Some(config_dir) = config_path.parent() else {
        return;
    };

    for raw_specifier in specifiers {
        let specifier = raw_specifier.trim();
        if specifier.is_empty() {
            continue;
        }
        if let Some(resolved) = resolve_tsconfig_extends_path(config_dir, specifier) {
            let canon = canonicalize_with_existing_ancestor(&resolved);
            if visited.insert(canon.clone()) {
                out.insert(canon.clone());
                collect_jsonc_extends_recursive(&canon, visited, out);
            }
        }
    }
}

fn resolve_tsconfig_extends_path(config_dir: &Path, specifier: &str) -> Option<PathBuf> {
    if Path::new(specifier).is_absolute() {
        return resolve_tsconfig_file_candidate(Path::new(specifier));
    }

    if specifier == "."
        || specifier == ".."
        || specifier.starts_with("./")
        || specifier.starts_with("../")
        || specifier.starts_with(".\\")
        || specifier.starts_with("..\\")
    {
        let candidate = normalize_path(&config_dir.join(specifier));
        return resolve_tsconfig_file_candidate(&candidate);
    }

    if specifier.starts_with('#') {
        return None;
    }

    // Bare or scoped package specifier resolved through ancestor node_modules directories.
    let (pkg_name, subpath) = parse_package_specifier(specifier);
    if pkg_name.is_empty() {
        return None;
    }

    for ancestor in config_dir.ancestors() {
        let pkg_dir = ancestor.join("node_modules").join(pkg_name);
        if !pkg_dir.is_dir() {
            continue;
        }

        if !subpath.is_empty() {
            let candidate = normalize_path(&pkg_dir.join(subpath));
            if let Some(found) = resolve_tsconfig_file_candidate(&candidate) {
                return Some(found);
            }
        } else {
            if let Some(pkg_json) = read_json_value(&pkg_dir.join("package.json")) {
                for field in ["tsconfig", "main"] {
                    if let Some(target) = pkg_json.get(field).and_then(|v| v.as_str()) {
                        let candidate = normalize_path(&pkg_dir.join(target));
                        if let Some(found) = resolve_tsconfig_file_candidate(&candidate) {
                            return Some(found);
                        }
                    }
                }
            }
            let default_ts = pkg_dir.join("tsconfig.json");
            if default_ts.is_file() {
                return Some(default_ts);
            }
        }
    }

    None
}

fn resolve_tsconfig_file_candidate(candidate: &Path) -> Option<PathBuf> {
    if candidate.is_file() {
        return Some(candidate.to_path_buf());
    }
    if !candidate
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".json"))
    {
        let mut with_json = OsString::from(candidate.as_os_str());
        with_json.push(".json");
        let json_path = PathBuf::from(with_json);
        if json_path.is_file() {
            return Some(json_path);
        }
    }
    if candidate.is_dir() {
        let nested = candidate.join("tsconfig.json");
        if nested.is_file() {
            return Some(nested);
        }
    }
    None
}

fn parse_jsonc_value(input: &str) -> Option<JsonValue> {
    let stripped = strip_jsonc_comments_and_trailing_commas(input);
    serde_json::from_str(&stripped).ok()
}

fn strip_jsonc_comments_and_trailing_commas(input: &str) -> String {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let bytes = input.as_bytes();
    let mut no_comments = Vec::with_capacity(bytes.len());

    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            no_comments.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            no_comments.push(b);
            i += 1;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = if i + 1 < bytes.len() {
                i + 2
            } else {
                bytes.len()
            };
            no_comments.push(b' ');
        } else {
            no_comments.push(b);
            i += 1;
        }
    }

    let mut out = Vec::with_capacity(no_comments.len());
    let mut j = 0;
    in_string = false;
    escaped = false;

    while j < no_comments.len() {
        let b = no_comments[j];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            j += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push(b);
            j += 1;
        } else if b == b',' {
            let mut k = j + 1;
            while k < no_comments.len() && no_comments[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < no_comments.len() && (no_comments[k] == b'}' || no_comments[k] == b']') {
                j += 1;
            } else {
                out.push(b);
                j += 1;
            }
        } else {
            out.push(b);
            j += 1;
        }
    }

    String::from_utf8(out).unwrap_or_default()
}

fn collect_alias_patterns_from_tsconfig(
    tsconfig: &TsConfig,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<AliasPattern>,
) {
    if !seen.insert(tsconfig.path().to_path_buf()) {
        return;
    }

    if let Some(paths) = &tsconfig.compiler_options.paths {
        for key in paths.keys() {
            if let Some(pat) = AliasPattern::from_key(key)
                && !out.contains(&pat)
            {
                out.push(pat);
            }
        }
    }

    for reference in &tsconfig.references_resolved {
        collect_alias_patterns_from_tsconfig(reference, seen, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn test_path_resolver_is_send_sync() {
        assert_send_sync::<PathResolver>();
    }

    #[test]
    fn test_resolve_relative_import() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("foo.ts"), "").unwrap();
        fs::write(src.join("bar.ts"), "").unwrap();

        let resolver = PathResolver::new(temp.path().to_path_buf());
        let result = resolver.resolve(&src.join("bar.ts"), "./foo");

        assert!(result.is_ok());
        assert!(result.unwrap().ends_with("foo.ts"));

        assert_eq!(
            resolver.resolve_outcome(Path::new("src/bar.ts"), "./foo"),
            ResolveOutcome::Internal(PathBuf::from("src/foo.ts"))
        );
    }

    #[test]
    fn test_resolve_dotted_filename() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("auth.service.ts"), "export class AuthService {}").unwrap();
        fs::write(src.join("auth.ts"), "export const wrong = true;").unwrap();
        fs::write(src.join("main.ts"), "").unwrap();

        let resolver = PathResolver::new(temp.path().to_path_buf());
        let outcome = resolver.resolve_outcome(&src.join("main.ts"), "./auth.service");

        assert_eq!(
            outcome,
            ResolveOutcome::Internal(PathBuf::from("src/auth.service.ts"))
        );
    }

    #[test]
    fn test_resolve_index_file() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        let utils = src.join("utils");
        fs::create_dir_all(&utils).unwrap();
        fs::write(utils.join("index.ts"), "").unwrap();
        fs::write(src.join("main.ts"), "").unwrap();

        let resolver = PathResolver::new(temp.path().to_path_buf());
        let result = resolver.resolve(&src.join("main.ts"), "./utils");

        assert!(result.is_ok());
        assert!(result.unwrap().ends_with("index.ts"));
    }

    #[test]
    fn test_resolve_parent_dir_import() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        let component = src.join("Component");
        let tests = component.join("__tests__");
        fs::create_dir_all(&tests).unwrap();

        fs::write(
            component.join("index.tsx"),
            "export const Component = () => {};",
        )
        .unwrap();
        fs::write(
            tests.join("index.spec.tsx"),
            "import { Component } from '..';",
        )
        .unwrap();

        let resolver = PathResolver::new(temp.path().to_path_buf());
        let result = resolver.resolve(&tests.join("index.spec.tsx"), "..");

        assert!(result.is_ok(), "Failed to resolve: {:?}", result);
        let resolved = result.unwrap();
        assert!(
            resolved.ends_with("index.tsx"),
            "Expected index.tsx, got {:?}",
            resolved
        );
    }

    #[test]
    fn test_resolve_tsconfig_jsonc_with_comments_and_trailing_commas() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        let utils = src.join("utils");
        fs::create_dir_all(&utils).unwrap();
        fs::write(utils.join("format.ts"), "export const fmt = () => '';").unwrap();
        fs::write(src.join("app.ts"), "").unwrap();

        fs::write(
            temp.path().join("tsconfig.json"),
            r#"{
                // Line comment in JSONC
                "compilerOptions": {
                    /* Block comment */
                    "baseUrl": ".",
                    "paths": {
                        "@utils/*": ["src/utils/*",],
                    },
                },
            }"#,
        )
        .unwrap();

        let resolver = PathResolver::new(temp.path().to_path_buf());
        assert_eq!(
            resolver.resolve_outcome(&src.join("app.ts"), "@utils/format"),
            ResolveOutcome::Internal(PathBuf::from("src/utils/format.ts"))
        );
    }

    #[test]
    fn test_resolve_tsconfig_extends() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        let shared = src.join("shared");
        fs::create_dir_all(&shared).unwrap();
        fs::write(shared.join("config.ts"), "export const cfg = 1;").unwrap();
        fs::write(src.join("entry.ts"), "").unwrap();

        fs::write(
            temp.path().join("tsconfig.base.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "@shared/*": ["src/shared/*"]
                    }
                }
            }"#,
        )
        .unwrap();

        fs::write(
            temp.path().join("tsconfig.json"),
            r#"{
                "extends": "./tsconfig.base.json",
                "compilerOptions": {
                    "strict": true
                }
            }"#,
        )
        .unwrap();

        let resolver = PathResolver::new(temp.path().to_path_buf());
        assert_eq!(
            resolver.resolve_outcome(&src.join("entry.ts"), "@shared/config"),
            ResolveOutcome::Internal(PathBuf::from("src/shared/config.ts"))
        );
    }

    #[test]
    fn test_resolve_standalone_base_url() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        let services = src.join("services");
        fs::create_dir_all(&services).unwrap();
        fs::write(services.join("api.ts"), "export const api = {};").unwrap();
        fs::write(src.join("page.ts"), "").unwrap();

        fs::write(
            temp.path().join("tsconfig.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": "src"
                }
            }"#,
        )
        .unwrap();

        let resolver = PathResolver::new(temp.path().to_path_buf());
        assert_eq!(
            resolver.resolve_outcome(&src.join("page.ts"), "services/api"),
            ResolveOutcome::Internal(PathBuf::from("src/services/api.ts"))
        );
    }

    #[test]
    fn test_resolve_esm_extension_aliases() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("util.ts"), "export const u = 1;").unwrap();
        fs::write(src.join("button.tsx"), "export const Button = () => null;").unwrap();
        fs::write(src.join("esm.mts"), "export const e = 2;").unwrap();
        fs::write(src.join("cjs.cts"), "export const c = 3;").unwrap();
        fs::write(src.join("types.d.ts"), "export interface T {}").unwrap();
        fs::write(src.join("index.ts"), "").unwrap();

        let resolver = PathResolver::new(temp.path().to_path_buf());
        let from = src.join("index.ts");

        assert_eq!(
            resolver.resolve_outcome(&from, "./util.js"),
            ResolveOutcome::Internal(PathBuf::from("src/util.ts"))
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "./button.jsx"),
            ResolveOutcome::Internal(PathBuf::from("src/button.tsx"))
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "./esm.mjs"),
            ResolveOutcome::Internal(PathBuf::from("src/esm.mts"))
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "./cjs.cjs"),
            ResolveOutcome::Internal(PathBuf::from("src/cjs.cts"))
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "./types.js"),
            ResolveOutcome::Internal(PathBuf::from("src/types.d.ts"))
        );
    }

    #[test]
    fn test_resolve_query_and_hash_suffixes() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("logo.svg"), "<svg/>").unwrap();
        fs::write(src.join("worker.ts"), "self.postMessage(1);").unwrap();
        fs::write(src.join("data.ts"), "export const x = 1;").unwrap();
        fs::write(src.join("app.ts"), "").unwrap();

        let resolver = PathResolver::new(temp.path().to_path_buf());
        let from = src.join("app.ts");

        assert_eq!(
            resolver.resolve_outcome(&from, "./logo.svg?url"),
            ResolveOutcome::Internal(PathBuf::from("src/logo.svg"))
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "./worker?worker"),
            ResolveOutcome::Internal(PathBuf::from("src/worker.ts"))
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "./data#section"),
            ResolveOutcome::Internal(PathBuf::from("src/data.ts"))
        );
    }

    #[test]
    fn test_resolve_workspace_main_dist_to_src() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::write(
            root.join("package.json"),
            r#"{
                "name": "monorepo",
                "workspaces": ["packages/*"]
            }"#,
        )
        .unwrap();

        let ui_dir = root.join("packages").join("ui");
        let ui_src = ui_dir.join("src");
        let ui_dist = ui_dir.join("dist");
        fs::create_dir_all(&ui_src).unwrap();
        fs::create_dir_all(&ui_dist).unwrap();

        fs::write(
            ui_dir.join("package.json"),
            r#"{
                "name": "@acme/ui",
                "main": "dist/index.js",
                "exports": {
                    ".": "./dist/index.js",
                    "./utils": "./dist/utils.js",
                    "./*": "./dist/*.js"
                }
            }"#,
        )
        .unwrap();
        fs::write(ui_src.join("index.ts"), "export const UI = 1;").unwrap();
        fs::write(ui_src.join("utils.ts"), "export const util = 2;").unwrap();
        fs::write(ui_dist.join("index.js"), "exports.UI = 1;").unwrap();
        fs::write(ui_dist.join("utils.js"), "exports.util = 2;").unwrap();

        let app_dir = root.join("packages").join("app");
        let app_src = app_dir.join("src");
        fs::create_dir_all(&app_src).unwrap();
        fs::write(app_dir.join("package.json"), r#"{"name": "@acme/app"}"#).unwrap();
        fs::write(app_src.join("main.ts"), "").unwrap();

        let resolver = PathResolver::new(root.to_path_buf());
        assert_eq!(
            resolver.workspace_packages().get("@acme/ui"),
            Some(&PathBuf::from("packages/ui"))
        );
        assert_eq!(
            resolver.workspace_packages().get("@acme/app"),
            Some(&PathBuf::from("packages/app"))
        );

        let from = app_src.join("main.ts");
        assert_eq!(
            resolver.resolve_outcome(&from, "@acme/ui"),
            ResolveOutcome::Internal(PathBuf::from("packages/ui/src/index.ts"))
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "@acme/ui/utils"),
            ResolveOutcome::Internal(PathBuf::from("packages/ui/src/utils.ts"))
        );
        // Even direct dist/ reference in workspace package maps back to src/ when source exists
        assert_eq!(
            resolver.resolve_outcome(&from, "../../ui/dist/index.js"),
            ResolveOutcome::Internal(PathBuf::from("packages/ui/src/index.ts"))
        );
    }

    #[test]
    fn test_resolve_workspace_custom_main_dist_and_source_fields() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::write(
            root.join("pnpm-workspace.yaml"),
            "packages:\n  - 'libs/*'\n  - '!libs/ignored'\n",
        )
        .unwrap();

        // Package 1: "main": "dist/entry.js" (no src/index.ts), src/entry.ts exists
        let lib_a = root.join("libs").join("alpha");
        fs::create_dir_all(lib_a.join("src")).unwrap();
        fs::create_dir_all(lib_a.join("dist")).unwrap();
        fs::write(
            lib_a.join("package.json"),
            r#"{"name": "alpha", "main": "dist/entry.js"}"#,
        )
        .unwrap();
        fs::write(lib_a.join("src").join("entry.ts"), "export const a = 1;").unwrap();
        fs::write(lib_a.join("dist").join("entry.js"), "exports.a = 1;").unwrap();

        // Package 2: explicit "source" field
        let lib_b = root.join("libs").join("beta");
        fs::create_dir_all(lib_b.join("src")).unwrap();
        fs::write(
            lib_b.join("package.json"),
            r#"{"name": "beta", "source": "./src/custom.ts", "main": "dist/index.js"}"#,
        )
        .unwrap();
        fs::write(lib_b.join("src").join("custom.ts"), "export const b = 2;").unwrap();
        fs::write(
            lib_b.join("src").join("index.ts"),
            "export const b_idx = 0;",
        )
        .unwrap();

        // Package 3: ignored via negation pattern
        let lib_ignored = root.join("libs").join("ignored");
        fs::create_dir_all(&lib_ignored).unwrap();
        fs::write(lib_ignored.join("package.json"), r#"{"name": "ignored"}"#).unwrap();

        // Package 4: exports "source" condition
        let lib_c = root.join("libs").join("gamma");
        fs::create_dir_all(lib_c.join("src")).unwrap();
        fs::write(
            lib_c.join("package.json"),
            r#"{
                "name": "gamma",
                "exports": {
                    ".": {
                        "source": "./src/root.ts",
                        "default": "./dist/root.js"
                    }
                }
            }"#,
        )
        .unwrap();
        fs::write(lib_c.join("src").join("root.ts"), "export const c = 3;").unwrap();

        let resolver = PathResolver::new(root.to_path_buf());
        assert!(!resolver.workspace_packages().contains_key("ignored"));
        assert_eq!(
            resolver.resolve_outcome(Path::new("index.ts"), "alpha"),
            ResolveOutcome::Internal(PathBuf::from("libs/alpha/src/entry.ts"))
        );
        assert_eq!(
            resolver.resolve_outcome(Path::new("index.ts"), "beta"),
            ResolveOutcome::Internal(PathBuf::from("libs/beta/src/custom.ts"))
        );
        assert_eq!(
            resolver.resolve_outcome(Path::new("index.ts"), "gamma"),
            ResolveOutcome::Internal(PathBuf::from("libs/gamma/src/root.ts"))
        );
    }

    #[test]
    fn test_resolve_root_relative_import() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        let nested = src.join("pages").join("home");
        fs::create_dir_all(&nested).unwrap();

        fs::write(src.join("foo.ts"), "export const foo = 42;").unwrap();
        fs::write(nested.join("index.ts"), "").unwrap();

        let resolver = PathResolver::new(root.to_path_buf());
        assert_eq!(
            resolver.resolve_outcome(&nested.join("index.ts"), "/src/foo"),
            ResolveOutcome::Internal(PathBuf::from("src/foo.ts"))
        );

        // Must NOT resolve to OS filesystem files outside canonical_root
        assert_eq!(
            resolver.resolve_outcome(&nested.join("index.ts"), "/etc/hosts"),
            ResolveOutcome::Unresolved("/etc/hosts".to_string())
        );
    }

    #[test]
    fn test_external_vs_unresolved_classification() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("app.ts"), "").unwrap();

        // Install an external package inside node_modules
        let nm_lodash = root.join("node_modules").join("lodash");
        fs::create_dir_all(&nm_lodash).unwrap();
        fs::write(
            nm_lodash.join("package.json"),
            r#"{"name": "lodash", "main": "lodash.js"}"#,
        )
        .unwrap();
        fs::write(nm_lodash.join("lodash.js"), "module.exports = {};").unwrap();
        fs::write(nm_lodash.join("debounce.js"), "module.exports = {};").unwrap();

        fs::write(
            root.join("tsconfig.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "@custom/*": ["src/custom/*"],
                        "*": ["src/types/*"]
                    }
                }
            }"#,
        )
        .unwrap();

        let resolver = PathResolver::new(root.to_path_buf());
        let from = src.join("app.ts");

        // External (installed and uninstalled npm packages)
        assert_eq!(
            resolver.resolve_outcome(&from, "lodash"),
            ResolveOutcome::External("lodash".to_string())
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "lodash/debounce"),
            ResolveOutcome::External("lodash".to_string())
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "react"),
            ResolveOutcome::External("react".to_string())
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "@babel/core/lib/parse"),
            ResolveOutcome::External("@babel/core".to_string())
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "node:fs"),
            ResolveOutcome::External("node:fs".to_string())
        );

        // Unresolved internal-looking specifiers
        assert_eq!(
            resolver.resolve_outcome(&from, "./missing"),
            ResolveOutcome::Unresolved("./missing".to_string())
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "../missing"),
            ResolveOutcome::Unresolved("../missing".to_string())
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "/missing/file"),
            ResolveOutcome::Unresolved("/missing/file".to_string())
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "#internal/missing"),
            ResolveOutcome::Unresolved("#internal/missing".to_string())
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "~/missing"),
            ResolveOutcome::Unresolved("~/missing".to_string())
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "@/missing"),
            ResolveOutcome::Unresolved("@/missing".to_string())
        );
        assert_eq!(
            resolver.resolve_outcome(&from, "@custom/missing"),
            ResolveOutcome::Unresolved("@custom/missing".to_string())
        );

        // resolve() returns Err(NotFound) for External and Unresolved
        assert!(matches!(
            resolver.resolve(&from, "react"),
            Err(ResolveError::NotFound(_))
        ));
        assert!(matches!(
            resolver.resolve(&from, "./missing"),
            Err(ResolveError::NotFound(_))
        ));
    }

    #[test]
    fn test_load_tsconfig_override_and_errors() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("target.ts"), "export const x = 1;").unwrap();
        fs::write(src.join("entry.ts"), "").unwrap();

        fs::write(
            root.join("tsconfig.custom.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "@special/*": ["src/*"]
                    }
                }
            }"#,
        )
        .unwrap();

        let mut resolver = PathResolver::new(root.to_path_buf());
        // Missing tsconfig returns ConfigError
        assert!(matches!(
            resolver.load_tsconfig(&root.join("tsconfig.nonexistent.json")),
            Err(ResolveError::ConfigError(_))
        ));

        resolver
            .load_tsconfig(&root.join("tsconfig.custom.json"))
            .unwrap();
        assert_eq!(
            resolver.resolve_outcome(&src.join("entry.ts"), "@special/target"),
            ResolveOutcome::Internal(PathBuf::from("src/target.ts"))
        );
        assert_eq!(
            resolver.resolve_outcome(&src.join("entry.ts"), "@special/missing"),
            ResolveOutcome::Unresolved("@special/missing".to_string())
        );
    }

    #[test]
    fn test_discovered_tsconfigs_and_fingerprint() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("packages").join("a")).unwrap();
        fs::create_dir_all(root.join("node_modules").join("dep")).unwrap();

        fs::write(root.join("tsconfig.json"), r#"{"compilerOptions": {}}"#).unwrap();
        fs::write(
            root.join("packages").join("a").join("tsconfig.json"),
            r#"{"compilerOptions": {}}"#,
        )
        .unwrap();
        fs::write(
            root.join("node_modules").join("dep").join("tsconfig.json"),
            r#"{"compilerOptions": {}}"#,
        )
        .unwrap();
        fs::write(root.join("package.json"), r#"{"name": "root"}"#).unwrap();

        let resolver1 = PathResolver::new(root.to_path_buf());
        let discovered = resolver1.discovered_tsconfigs();
        assert_eq!(discovered.len(), 2);
        assert!(
            discovered
                .iter()
                .all(|p| !p.to_string_lossy().contains("node_modules"))
        );

        let fp1 = resolver1.tsconfig_fingerprint();
        let resolver2 = PathResolver::new(root.to_path_buf());
        assert_eq!(fp1, resolver2.tsconfig_fingerprint());

        // Modifying tsconfig.json changes fingerprint
        fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions": {"baseUrl": "src"}}"#,
        )
        .unwrap();
        let resolver3 = PathResolver::new(root.to_path_buf());
        assert_ne!(fp1, resolver3.tsconfig_fingerprint());
    }

    #[test]
    fn test_with_extensions_and_to_relative() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("custom.xyz"), "").unwrap();
        fs::write(src.join("main.ts"), "").unwrap();

        // Works even when extensions omit leading dots
        let resolver = PathResolver::with_extensions(
            root.to_path_buf(),
            vec!["ts".to_string()],
            vec!["xyz".to_string()],
        );
        assert_eq!(
            resolver.resolve_outcome(Path::new("src/main.ts"), "./custom"),
            ResolveOutcome::Internal(PathBuf::from("src/custom.xyz"))
        );

        assert_eq!(
            resolver.to_relative(&src.join("..").join("src").join("custom.xyz")),
            PathBuf::from("src/custom.xyz")
        );
        assert_eq!(
            resolver.to_relative(Path::new("src/nonexistent.ts")),
            PathBuf::from("src/nonexistent.ts")
        );
    }

    #[test]
    fn test_package_subpath_imports_and_query() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            root.join("package.json"),
            r##"{
                "name": "app",
                "imports": {
                    "#utils/*": "./src/utils/*.ts"
                }
            }"##,
        )
        .unwrap();
        fs::create_dir_all(src.join("utils")).unwrap();
        fs::write(src.join("utils").join("helper.ts"), "export const h = 1;").unwrap();
        fs::write(src.join("main.ts"), "").unwrap();

        let resolver = PathResolver::new(root.to_path_buf());
        assert_eq!(
            resolver.resolve_outcome(&src.join("main.ts"), "#utils/helper?raw"),
            ResolveOutcome::Internal(PathBuf::from("src/utils/helper.ts"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_symlinked_node_modules_dist_remaps_to_workspace_src() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let root = temp.path();

        fs::write(
            root.join("package.json"),
            r#"{"name": "root", "workspaces": {"packages": ["packages/*"]}}"#,
        )
        .unwrap();

        let pkg_dir = root.join("packages").join("core");
        fs::create_dir_all(pkg_dir.join("src")).unwrap();
        fs::create_dir_all(pkg_dir.join("dist")).unwrap();
        fs::write(
            pkg_dir.join("package.json"),
            r#"{"name": "@acme/core", "main": "dist/index.js"}"#,
        )
        .unwrap();
        fs::write(
            pkg_dir.join("src").join("index.ts"),
            "export const core = 1;",
        )
        .unwrap();
        fs::write(pkg_dir.join("dist").join("index.js"), "exports.core = 1;").unwrap();

        let nm_scope = root.join("node_modules").join("@acme");
        fs::create_dir_all(&nm_scope).unwrap();
        symlink(&pkg_dir, nm_scope.join("core")).unwrap();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src").join("entry.ts"), "").unwrap();

        let resolver = PathResolver::new(root.to_path_buf());
        assert_eq!(
            resolver.resolve_outcome(&root.join("src").join("entry.ts"), "@acme/core"),
            ResolveOutcome::Internal(PathBuf::from("packages/core/src/index.ts"))
        );
    }

    #[test]
    fn test_js_extension_alias_prefers_runtime_js_over_dts() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        let lib = src.join("lib");
        fs::create_dir_all(&lib).unwrap();

        fs::write(lib.join("j.js"), "export const j = 1;").unwrap();
        fs::write(lib.join("j.d.ts"), "export declare const j: number;").unwrap();
        fs::write(src.join("app.ts"), "").unwrap();

        let resolver = PathResolver::new(root.to_path_buf());
        assert_eq!(
            resolver.resolve_outcome(&src.join("app.ts"), "./lib/j.js"),
            ResolveOutcome::Internal(PathBuf::from("src/lib/j.js"))
        );
    }

    #[test]
    fn test_gitignored_and_build_output_tsconfigs_ignored() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        // Create .git so ignore::WalkBuilder activates .gitignore rules
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "dist/\n.next/\ncustom_ignored/\n").unwrap();
        fs::write(root.join("tsconfig.json"), r#"{"compilerOptions": {}}"#).unwrap();

        let resolver_before = PathResolver::new(root.to_path_buf());
        let fp_before = resolver_before.tsconfig_fingerprint();
        assert_eq!(resolver_before.discovered_tsconfigs().len(), 1);

        // Add ignored/build-output tsconfigs and package.json files
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::create_dir_all(root.join(".next")).unwrap();
        fs::create_dir_all(root.join("custom_ignored")).unwrap();
        fs::write(
            root.join("dist").join("tsconfig.json"),
            r#"{"compilerOptions": {"strict": true}}"#,
        )
        .unwrap();
        fs::write(
            root.join(".next").join("tsconfig.json"),
            r#"{"compilerOptions": {"strict": true}}"#,
        )
        .unwrap();
        fs::write(
            root.join("custom_ignored").join("tsconfig.json"),
            r#"{"compilerOptions": {"strict": true}}"#,
        )
        .unwrap();
        fs::write(
            root.join("dist").join("package.json"),
            r#"{"name": "dist-pkg"}"#,
        )
        .unwrap();

        let resolver_after = PathResolver::new(root.to_path_buf());
        let discovered = resolver_after.discovered_tsconfigs();
        assert_eq!(discovered.len(), 1);
        assert!(discovered.iter().all(|p| {
            let s = p.to_string_lossy();
            !s.contains("dist") && !s.contains(".next") && !s.contains("custom_ignored")
        }));
        assert_eq!(resolver_after.tsconfig_fingerprint(), fp_before);
    }

    #[test]
    fn test_nested_non_workspace_package_json_changes_fingerprint() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let sub = root.join("src").join("sub");
        fs::create_dir_all(&sub).unwrap();

        fs::write(root.join("package.json"), r#"{"name": "app"}"#).unwrap();
        fs::write(
            sub.join("package.json"),
            r##"{"imports": {"#helper": "./helper.ts"}}"##,
        )
        .unwrap();

        let resolver1 = PathResolver::new(root.to_path_buf());
        let fp1 = resolver1.tsconfig_fingerprint();
        assert!(
            resolver1
                .extra_config_files()
                .iter()
                .any(|p| p.ends_with(Path::new("src/sub/package.json")))
        );

        fs::write(
            sub.join("package.json"),
            r##"{"imports": {"#helper": "./other.ts"}}"##,
        )
        .unwrap();

        assert_ne!(resolver1.tsconfig_fingerprint(), fp1);
        let resolver2 = PathResolver::new(root.to_path_buf());
        assert_ne!(resolver2.tsconfig_fingerprint(), fp1);
    }

    #[test]
    fn test_tsconfig_extends_changes_fingerprint() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let config_dir = root.join("config");
        let nm_tsconfig = root.join("node_modules").join("@tsconfig").join("node20");
        let cyc_dir = root.join("packages").join("cyc");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&nm_tsconfig).unwrap();
        fs::create_dir_all(&cyc_dir).unwrap();

        fs::write(
            config_dir.join("base-ts.json"),
            r#"{
                // Base config with comments and trailing comma
                "compilerOptions": {
                    "baseUrl": ".",
                    /* paths comment */
                    "paths": { "@app/*": ["src/*",], },
                },
            }"#,
        )
        .unwrap();
        fs::write(
            nm_tsconfig.join("tsconfig.json"),
            r#"{"compilerOptions": {"target": "es2022"}}"#,
        )
        .unwrap();
        fs::write(
            root.join("tsconfig.json"),
            r#"{
                // Root tsconfig extending relative JSONC config
                "extends": "./config/base-ts.json",
                "compilerOptions": { "strict": true, },
            }"#,
        )
        .unwrap();
        // Array extends + node_modules package + circular extends cycle guard
        fs::write(
            cyc_dir.join("tsconfig.json"),
            r#"{
                "extends": ["@tsconfig/node20/tsconfig.json", "./tsconfig.other.json",],
            }"#,
        )
        .unwrap();
        fs::write(
            cyc_dir.join("tsconfig.other.json"),
            r#"{"extends": "./tsconfig.json"}"#,
        )
        .unwrap();

        let resolver1 = PathResolver::new(root.to_path_buf());
        let fp1 = resolver1.tsconfig_fingerprint();
        assert!(
            resolver1
                .extra_config_files()
                .iter()
                .any(|p| p.ends_with(Path::new("config/base-ts.json")))
        );
        assert!(
            resolver1
                .extra_config_files()
                .iter()
                .any(|p| p.ends_with(Path::new("node_modules/@tsconfig/node20/tsconfig.json")))
        );

        // Editing the extended relative base config changes the fingerprint
        fs::write(
            config_dir.join("base-ts.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": "src",
                    "paths": { "@app/*": ["lib/*"] }
                }
            }"#,
        )
        .unwrap();

        assert_ne!(resolver1.tsconfig_fingerprint(), fp1);
        let resolver2 = PathResolver::new(root.to_path_buf());
        let fp2 = resolver2.tsconfig_fingerprint();
        assert_ne!(fp2, fp1);

        // Editing the extended node_modules package tsconfig also changes the fingerprint
        fs::write(
            nm_tsconfig.join("tsconfig.json"),
            r#"{"compilerOptions": {"target": "es2024"}}"#,
        )
        .unwrap();
        assert_ne!(resolver2.tsconfig_fingerprint(), fp2);
    }

    #[test]
    fn test_clear_cache_invalidates_negative_resolution() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("app.ts"), "").unwrap();

        let resolver = PathResolver::new(root.to_path_buf());
        let from = src.join("app.ts");

        // Initially missing -> cached as Unresolved
        assert_eq!(
            resolver.resolve_outcome(&from, "./missing"),
            ResolveOutcome::Unresolved("./missing".to_string())
        );

        // Create the previously missing file on disk and clear caches
        fs::write(src.join("missing.ts"), "export const created = true;").unwrap();
        resolver.clear_cache();

        assert_eq!(
            resolver.resolve_outcome(&from, "./missing"),
            ResolveOutcome::Internal(PathBuf::from("src/missing.ts"))
        );
    }
}
