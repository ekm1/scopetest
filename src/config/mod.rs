use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;

const CONFIG_FILE: &str = ".scopetestrc.json";

#[derive(Error, Debug)]
pub enum ConfigError {
    #[error("Failed to read config: {0}")]
    ReadError(String),
    #[error("Failed to parse config: {0}")]
    ParseError(String),
}

#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct CompiledGlobSet {
    patterns: Vec<String>,
    set: GlobSet,
}

impl CompiledGlobSet {
    fn compile(patterns: &[String]) -> Result<Self, ConfigError> {
        let set = compile_glob_set(patterns)?;
        Ok(Self {
            patterns: patterns.to_vec(),
            set,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(default = "default_test_patterns")]
    pub test_patterns: Vec<String>,

    #[serde(default = "default_ignore_patterns")]
    pub ignore_patterns: Vec<String>,

    #[serde(default = "default_extensions")]
    pub extensions: Vec<String>,

    #[serde(default = "default_cache_enabled")]
    pub cache_enabled: bool,

    #[serde(default = "default_base")]
    pub default_base: String,

    #[serde(default = "default_expand_barrels")]
    pub expand_barrels: bool,

    #[serde(default = "default_barrel_filenames")]
    pub barrel_filenames: Vec<String>,

    #[serde(default)]
    pub ignore_type_imports: bool,

    #[serde(default = "default_global_dependencies")]
    pub global_dependencies: Vec<String>,

    #[serde(default = "default_package_global_dependencies")]
    pub package_global_dependencies: Vec<String>,

    #[serde(default = "default_asset_extensions")]
    pub asset_extensions: Vec<String>,

    #[serde(default, serialize_with = "serialize_sorted_map")]
    pub runners: HashMap<String, String>,

    #[serde(default)]
    pub symbol_level: bool,

    #[doc(hidden)]
    #[serde(skip)]
    pub test_glob: Option<CompiledGlobSet>,

    #[doc(hidden)]
    #[serde(skip)]
    pub ignore_glob: Option<CompiledGlobSet>,

    #[doc(hidden)]
    #[serde(skip)]
    pub global_deps_glob: Option<CompiledGlobSet>,

    #[doc(hidden)]
    #[serde(skip)]
    pub package_global_deps_glob: Option<CompiledGlobSet>,
}

impl<'de> Deserialize<'de> for Config {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RawConfig {
            #[serde(default = "default_test_patterns")]
            test_patterns: Vec<String>,
            #[serde(default = "default_ignore_patterns")]
            ignore_patterns: Vec<String>,
            #[serde(default = "default_extensions")]
            extensions: Vec<String>,
            #[serde(default = "default_cache_enabled")]
            cache_enabled: bool,
            #[serde(default = "default_base")]
            default_base: String,
            #[serde(default = "default_expand_barrels")]
            expand_barrels: bool,
            #[serde(default = "default_barrel_filenames")]
            barrel_filenames: Vec<String>,
            #[serde(default)]
            ignore_type_imports: bool,
            #[serde(default = "default_global_dependencies")]
            global_dependencies: Vec<String>,
            #[serde(default = "default_package_global_dependencies")]
            package_global_dependencies: Vec<String>,
            #[serde(default = "default_asset_extensions")]
            asset_extensions: Vec<String>,
            #[serde(default)]
            runners: HashMap<String, String>,
            #[serde(default)]
            symbol_level: bool,
        }

        let raw = RawConfig::deserialize(deserializer)?;
        let mut config = Config {
            test_patterns: raw.test_patterns,
            ignore_patterns: raw.ignore_patterns,
            extensions: raw.extensions,
            cache_enabled: raw.cache_enabled,
            default_base: raw.default_base,
            expand_barrels: raw.expand_barrels,
            barrel_filenames: raw.barrel_filenames,
            ignore_type_imports: raw.ignore_type_imports,
            global_dependencies: raw.global_dependencies,
            package_global_dependencies: raw.package_global_dependencies,
            asset_extensions: raw.asset_extensions,
            runners: raw.runners,
            symbol_level: raw.symbol_level,
            test_glob: None,
            ignore_glob: None,
            global_deps_glob: None,
            package_global_deps_glob: None,
        };
        config.compile().map_err(serde::de::Error::custom)?;
        Ok(config)
    }
}

fn serialize_sorted_map<S>(map: &HashMap<String, String>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let sorted: BTreeMap<&String, &String> = map.iter().collect();
    sorted.serialize(serializer)
}

fn default_test_patterns() -> Vec<String> {
    vec![
        "**/*.spec.ts".to_string(),
        "**/*.spec.tsx".to_string(),
        "**/*.test.ts".to_string(),
        "**/*.test.tsx".to_string(),
        "**/*.spec.js".to_string(),
        "**/*.spec.jsx".to_string(),
        "**/*.test.js".to_string(),
        "**/*.test.jsx".to_string(),
        "**/*.spec.mts".to_string(),
        "**/*.test.mts".to_string(),
        "**/*.spec.cts".to_string(),
        "**/*.test.cts".to_string(),
        "**/*.spec.mjs".to_string(),
        "**/*.test.mjs".to_string(),
        "**/*.spec.cjs".to_string(),
        "**/*.test.cjs".to_string(),
        "**/*.spec.vue".to_string(),
        "**/*.test.vue".to_string(),
        "**/__tests__/**/*.ts".to_string(),
        "**/__tests__/**/*.tsx".to_string(),
        "**/__tests__/**/*.mts".to_string(),
        "**/__tests__/**/*.cts".to_string(),
        "**/__tests__/**/*.js".to_string(),
        "**/__tests__/**/*.jsx".to_string(),
        "**/__tests__/**/*.mjs".to_string(),
        "**/__tests__/**/*.cjs".to_string(),
    ]
}

fn default_ignore_patterns() -> Vec<String> {
    vec![
        "**/node_modules/**".to_string(),
        "**/dist/**".to_string(),
        "**/build/**".to_string(),
        "**/.git/**".to_string(),
        "**/coverage/**".to_string(),
    ]
}

fn default_extensions() -> Vec<String> {
    vec![
        ".ts".to_string(),
        ".tsx".to_string(),
        ".mts".to_string(),
        ".cts".to_string(),
        ".js".to_string(),
        ".jsx".to_string(),
        ".mjs".to_string(),
        ".cjs".to_string(),
        ".vue".to_string(),
        ".svelte".to_string(),
    ]
}

fn default_cache_enabled() -> bool {
    true
}

fn default_base() -> String {
    "main".to_string()
}

fn default_expand_barrels() -> bool {
    true
}

fn default_barrel_filenames() -> Vec<String> {
    vec![
        "index.ts".to_string(),
        "index.tsx".to_string(),
        "index.js".to_string(),
        "index.jsx".to_string(),
        "index.mts".to_string(),
        "index.cts".to_string(),
        "index.mjs".to_string(),
        "index.cjs".to_string(),
        "public-api.ts".to_string(),
    ]
}

fn default_global_dependencies() -> Vec<String> {
    vec![
        "package-lock.json".to_string(),
        "pnpm-lock.yaml".to_string(),
        "yarn.lock".to_string(),
        "bun.lockb".to_string(),
        "bun.lock".to_string(),
        "tsconfig.json".to_string(),
        "tsconfig.base.json".to_string(),
        "tsconfig.*.json".to_string(),
        "jest.config.*".to_string(),
        "vitest.config.*".to_string(),
        "vite.config.*".to_string(),
        "playwright.config.*".to_string(),
        "babel.config.*".to_string(),
        ".babelrc".to_string(),
        ".babelrc.*".to_string(),
        ".swcrc".to_string(),
        ".scopetestrc.json".to_string(),
    ]
}

fn default_package_global_dependencies() -> Vec<String> {
    vec![
        "**/tsconfig.json".to_string(),
        "**/tsconfig.*.json".to_string(),
        "**/jest.config.*".to_string(),
        "**/vitest.config.*".to_string(),
        "**/vite.config.*".to_string(),
        "**/playwright.config.*".to_string(),
        "**/.babelrc".to_string(),
        "**/.babelrc.*".to_string(),
        "**/.swcrc".to_string(),
    ]
}

fn default_asset_extensions() -> Vec<String> {
    vec![
        ".json".to_string(),
        ".css".to_string(),
        ".scss".to_string(),
        ".sass".to_string(),
        ".less".to_string(),
        ".svg".to_string(),
        ".graphql".to_string(),
        ".gql".to_string(),
        ".yaml".to_string(),
        ".yml".to_string(),
    ]
}

fn compile_glob_set(patterns: &[String]) -> Result<GlobSet, ConfigError> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(pattern).map_err(|e| {
            ConfigError::ParseError(format!("Invalid glob pattern '{pattern}': {e}"))
        })?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|e| ConfigError::ParseError(format!("Failed to build glob set: {e}")))
}

fn normalize_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let replaced = raw.replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    if s.contains("/./") {
        let mut out = s.to_string();
        while out.contains("/./") {
            out = out.replace("/./", "/");
        }
        out
    } else {
        s.to_string()
    }
}

impl Default for Config {
    fn default() -> Self {
        let mut config = Self {
            test_patterns: default_test_patterns(),
            ignore_patterns: default_ignore_patterns(),
            extensions: default_extensions(),
            cache_enabled: default_cache_enabled(),
            default_base: default_base(),
            expand_barrels: default_expand_barrels(),
            barrel_filenames: default_barrel_filenames(),
            ignore_type_imports: false,
            global_dependencies: default_global_dependencies(),
            package_global_dependencies: default_package_global_dependencies(),
            asset_extensions: default_asset_extensions(),
            runners: HashMap::new(),
            symbol_level: false,
            test_glob: None,
            ignore_glob: None,
            global_deps_glob: None,
            package_global_deps_glob: None,
        };
        config
            .compile()
            .expect("Default config glob patterns must be valid");
        config
    }
}

impl Config {
    pub fn load(root: &Path) -> Result<Self, ConfigError> {
        let config_path = root.join(CONFIG_FILE);

        if !config_path.exists() {
            return Ok(Self::default());
        }

        let content = std::fs::read_to_string(&config_path)
            .map_err(|e| ConfigError::ReadError(e.to_string()))?;

        let mut config: Self =
            serde_json::from_str(&content).map_err(|e| ConfigError::ParseError(e.to_string()))?;
        config.compile()?;
        Ok(config)
    }

    pub fn compile(&mut self) -> Result<(), ConfigError> {
        self.test_glob = Some(CompiledGlobSet::compile(&self.test_patterns)?);
        self.ignore_glob = Some(CompiledGlobSet::compile(&self.ignore_patterns)?);
        self.global_deps_glob = Some(CompiledGlobSet::compile(&self.global_dependencies)?);
        self.package_global_deps_glob =
            Some(CompiledGlobSet::compile(&self.package_global_dependencies)?);

        for key in self.runners.keys() {
            let trimmed = key.trim();
            if trimmed.is_empty() {
                return Err(ConfigError::ParseError(format!(
                    "Invalid runner glob pattern '{key}': pattern cannot be empty"
                )));
            }
            let norm_key = normalize_path(Path::new(trimmed));
            if norm_key.is_empty() {
                return Err(ConfigError::ParseError(format!(
                    "Invalid runner glob pattern '{key}': pattern cannot be empty"
                )));
            }
            Glob::new(&norm_key).map_err(|e| {
                ConfigError::ParseError(format!("Invalid runner glob pattern '{key}': {e}"))
            })?;
        }

        Ok(())
    }

    fn matches_glob(
        compiled: &Option<CompiledGlobSet>,
        patterns: &[String],
        normalized_path: &str,
    ) -> bool {
        if patterns.is_empty() {
            return false;
        }
        if let Some(cached) = compiled
            && cached.patterns == patterns
        {
            return cached.set.is_match(normalized_path);
        }
        compile_glob_set(patterns)
            .map(|set| set.is_match(normalized_path))
            .unwrap_or(false)
    }

    pub fn is_test_file(&self, path: &Path) -> bool {
        let normalized = normalize_path(path);
        if normalized
            .split('/')
            .any(|component| component == "__mocks__")
        {
            return false;
        }
        Self::matches_glob(&self.test_glob, &self.test_patterns, &normalized)
    }

    pub fn should_ignore(&self, path: &Path) -> bool {
        let normalized = normalize_path(path);
        if normalized
            .split('/')
            .any(|component| component == "node_modules" || component == ".git")
        {
            return true;
        }
        Self::matches_glob(&self.ignore_glob, &self.ignore_patterns, &normalized)
    }

    pub fn is_supported_extension(&self, path: &Path) -> bool {
        let normalized = normalize_path(path);
        Path::new(&normalized)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                let ext_with_dot = format!(".{ext}");
                self.extensions.contains(&ext_with_dot)
            })
    }

    pub fn is_asset_extension(&self, path: &Path) -> bool {
        let normalized = normalize_path(path);
        Path::new(&normalized)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                let ext_with_dot = format!(".{ext}");
                self.asset_extensions
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case(&ext_with_dot) || e.eq_ignore_ascii_case(ext))
            })
    }

    pub fn is_barrel_filename(&self, path: &Path) -> bool {
        let normalized = normalize_path(path);
        let filename = normalized.rsplit('/').next().unwrap_or(&normalized);
        !filename.is_empty() && self.barrel_filenames.iter().any(|b| b == filename)
    }

    pub fn is_global_dependency(&self, rel_path: &Path) -> bool {
        let normalized = normalize_path(rel_path);
        Self::matches_glob(
            &self.global_deps_glob,
            &self.global_dependencies,
            &normalized,
        )
    }

    pub fn is_package_global_dependency(&self, rel_path: &Path) -> bool {
        let normalized = normalize_path(rel_path);
        Self::matches_glob(
            &self.package_global_deps_glob,
            &self.package_global_dependencies,
            &normalized,
        )
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        let bytes = serde_json::to_vec(self).expect("Config serialization should not fail");
        *blake3::hash(&bytes).as_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert!(!config.test_patterns.is_empty());
        assert!(!config.ignore_patterns.is_empty());
        assert!(config.cache_enabled);
        assert_eq!(config.default_base, "main");
        assert!(config.expand_barrels);
        assert!(!config.ignore_type_imports);
        assert!(!config.symbol_level);
        assert!(config.runners.is_empty());
        assert!(
            config
                .barrel_filenames
                .contains(&"public-api.ts".to_string())
        );
        assert!(config.barrel_filenames.contains(&"index.mts".to_string()));
        assert!(config.barrel_filenames.contains(&"index.cts".to_string()));
        assert!(config.extensions.contains(&".mts".to_string()));
        assert!(config.extensions.contains(&".cts".to_string()));
        assert!(
            config
                .global_dependencies
                .contains(&"package-lock.json".to_string())
        );
        assert!(
            config
                .package_global_dependencies
                .contains(&"**/tsconfig.json".to_string())
        );
        assert!(config.asset_extensions.contains(&".svg".to_string()));
        assert!(config.test_glob.is_some());
        assert!(config.ignore_glob.is_some());
        assert!(config.global_deps_glob.is_some());
        assert!(config.package_global_deps_glob.is_some());
    }

    #[test]
    fn test_is_test_file() {
        let config = Config::default();

        assert!(config.is_test_file(Path::new("foo.spec.ts")));
        assert!(config.is_test_file(Path::new("./foo.spec.ts")));
        assert!(config.is_test_file(Path::new("src/foo.spec.ts")));
        assert!(config.is_test_file(Path::new("src/a/foo.spec.ts")));
        assert!(config.is_test_file(Path::new("src\\a\\foo.spec.ts")));
        assert!(config.is_test_file(Path::new("src/foo.test.tsx")));
        assert!(config.is_test_file(Path::new("/abs/repo/src/bar.test.jsx")));
        assert!(!config.is_test_file(Path::new("src/foo.ts")));
        assert!(!config.is_test_file(Path::new("src/spec.ts")));
        assert!(!config.is_test_file(Path::new("foo.spec.ts.bak")));
    }

    #[test]
    fn test_custom_test_patterns_override_does_not_match_spec_ts() {
        let json = r#"{"testPatterns": ["**/*.custom.ts"]}"#;
        let config: Config = serde_json::from_str(json).unwrap();

        assert!(!config.is_test_file(Path::new("foo.spec.ts")));
        assert!(!config.is_test_file(Path::new("src/foo.spec.ts")));
        assert!(!config.is_test_file(Path::new("src/foo.test.tsx")));
        assert!(config.is_test_file(Path::new("foo.custom.ts")));
        assert!(config.is_test_file(Path::new("src/a/foo.custom.ts")));

        // Verify struct update syntax fallback without calling compile() explicitly.
        let manual = Config {
            test_patterns: vec!["**/__tests__/*.ts".to_string()],
            ..Default::default()
        };
        assert!(!manual.is_test_file(Path::new("src/foo.spec.ts")));
        assert!(manual.is_test_file(Path::new("__tests__/a.ts")));
        assert!(manual.is_test_file(Path::new("src/__tests__/a.ts")));
    }

    #[test]
    fn test_load_from_disk_and_invalid_glob_error() {
        let temp = TempDir::new().unwrap();

        // Missing config file falls back to default.
        let loaded_default = Config::load(temp.path()).unwrap();
        assert_eq!(
            loaded_default.fingerprint(),
            Config::default().fingerprint()
        );

        // Partial JSON config loads camelCase fields and compiles globs.
        std::fs::write(
            temp.path().join(CONFIG_FILE),
            r#"{
                "testPatterns": ["**/*.e2e.ts"],
                "ignoreTypeImports": true,
                "symbolLevel": true,
                "runners": {"vitest": "npx vitest run"}
            }"#,
        )
        .unwrap();
        let loaded = Config::load(temp.path()).unwrap();
        assert!(loaded.ignore_type_imports);
        assert!(loaded.symbol_level);
        assert_eq!(
            loaded.runners.get("vitest").map(String::as_str),
            Some("npx vitest run")
        );
        assert!(!loaded.is_test_file(Path::new("src/a.spec.ts")));
        assert!(loaded.is_test_file(Path::new("e2e/login.e2e.ts")));

        // Invalid glob returns ConfigError::ParseError.
        std::fs::write(
            temp.path().join(CONFIG_FILE),
            r#"{"testPatterns": ["[unclosed"]}"#,
        )
        .unwrap();
        let err = Config::load(temp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::ParseError(_)));
    }

    #[test]
    fn test_should_ignore() {
        let config = Config::default();

        assert!(config.should_ignore(Path::new("node_modules/foo/index.js")));
        assert!(config.should_ignore(Path::new("packages/a/node_modules/x.ts")));
        assert!(config.should_ignore(Path::new("node_modules")));
        assert!(config.should_ignore(Path::new(".git/config")));
        assert!(config.should_ignore(Path::new(".git")));
        assert!(config.should_ignore(Path::new("packages\\a\\.git\\HEAD")));
        assert!(config.should_ignore(Path::new("dist/bundle.js")));
        assert!(config.should_ignore(Path::new("dist\\bundle.js")));
        assert!(config.should_ignore(Path::new("build/out.js")));
        assert!(config.should_ignore(Path::new("coverage/lcov.info")));
        assert!(!config.should_ignore(Path::new("src/foo.ts")));
        assert!(!config.should_ignore(Path::new("src/.gitignore")));
        assert!(!config.should_ignore(Path::new("src/my_node_modules/a.ts")));
        assert!(!config.should_ignore(Path::new("src/distribution.ts")));
    }

    #[test]
    fn test_is_supported_extension() {
        let config = Config::default();

        assert!(config.is_supported_extension(Path::new("foo.ts")));
        assert!(config.is_supported_extension(Path::new("foo.tsx")));
        assert!(config.is_supported_extension(Path::new("foo.mts")));
        assert!(config.is_supported_extension(Path::new("foo.cts")));
        assert!(config.is_supported_extension(Path::new("foo.js")));
        assert!(config.is_supported_extension(Path::new("foo.jsx")));
        assert!(config.is_supported_extension(Path::new("foo.mjs")));
        assert!(config.is_supported_extension(Path::new("foo.cjs")));
        assert!(!config.is_supported_extension(Path::new("foo.css")));
        assert!(!config.is_supported_extension(Path::new("Makefile")));
    }

    #[test]
    fn test_is_asset_extension() {
        let config = Config::default();

        for ext in [
            ".json", ".css", ".scss", ".sass", ".less", ".svg", ".graphql", ".gql", ".yaml", ".yml",
        ] {
            let path_str = format!("src/assets/file{ext}");
            assert!(
                config.is_asset_extension(Path::new(&path_str)),
                "expected {path_str} to be recognized as asset"
            );
        }
        assert!(config.is_asset_extension(Path::new("styles\\main.CSS")));
        assert!(!config.is_asset_extension(Path::new("src/index.ts")));
        assert!(!config.is_asset_extension(Path::new("src/app.mts")));
        assert!(!config.is_asset_extension(Path::new("README")));
    }

    #[test]
    fn test_is_barrel_filename() {
        let config = Config::default();

        for name in [
            "index.ts",
            "index.tsx",
            "index.js",
            "index.jsx",
            "index.mts",
            "index.cts",
            "index.mjs",
            "index.cjs",
            "public-api.ts",
        ] {
            assert!(config.is_barrel_filename(Path::new(name)));
            let nested = format!("packages/ui/src/{name}");
            assert!(config.is_barrel_filename(Path::new(&nested)));
        }
        assert!(config.is_barrel_filename(Path::new("packages\\ui\\public-api.ts")));
        assert!(!config.is_barrel_filename(Path::new("src/my-index.ts")));
        assert!(!config.is_barrel_filename(Path::new("src/utils.ts")));
        assert!(!config.is_barrel_filename(Path::new("src/")));
        assert!(!config.is_barrel_filename(Path::new("")));
    }

    #[test]
    fn test_global_dependencies() {
        let config = Config::default();

        assert!(config.is_global_dependency(Path::new("package-lock.json")));
        assert!(config.is_global_dependency(Path::new("./tsconfig.json")));
        assert!(config.is_global_dependency(Path::new("jest.config.ts")));
        assert!(config.is_global_dependency(Path::new("vitest.config.mts")));
        assert!(config.is_global_dependency(Path::new("babel.config.js")));
        assert!(!config.is_global_dependency(Path::new("packages/app/tsconfig.json")));
        assert!(!config.is_global_dependency(Path::new("src/index.ts")));

        assert!(config.is_package_global_dependency(Path::new("tsconfig.json")));
        assert!(config.is_package_global_dependency(Path::new("packages/app/tsconfig.json")));
        assert!(config.is_package_global_dependency(Path::new("packages\\app\\jest.config.ts")));
        assert!(config.is_package_global_dependency(Path::new("apps/web/vitest.config.mts")));
        assert!(!config.is_package_global_dependency(Path::new("packages/app/my-tsconfig.json")));
        assert!(!config.is_package_global_dependency(Path::new("package-lock.json")));
    }

    #[test]
    fn test_fingerprint_stability_and_sensitivity() {
        let a = Config::default();
        let b: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_eq!(a.fingerprint(), a.fingerprint());

        // HashMap key order must not affect fingerprint.
        let mut c1 = Config::default();
        c1.runners.insert("alpha".to_string(), "cmd1".to_string());
        c1.runners.insert("beta".to_string(), "cmd2".to_string());
        c1.runners.insert("gamma".to_string(), "cmd3".to_string());

        let mut c2 = Config::default();
        c2.runners.insert("gamma".to_string(), "cmd3".to_string());
        c2.runners.insert("alpha".to_string(), "cmd1".to_string());
        c2.runners.insert("beta".to_string(), "cmd2".to_string());
        assert_eq!(c1.fingerprint(), c2.fingerprint());

        // Sensitivity to field changes.
        let base = a.fingerprint();

        let changed = Config {
            symbol_level: true,
            ..Default::default()
        };
        assert_ne!(base, changed.fingerprint());

        let changed = Config {
            ignore_type_imports: true,
            ..Default::default()
        };
        assert_ne!(base, changed.fingerprint());

        let mut changed = Config::default();
        changed.test_patterns.push("**/*.e2e.ts".to_string());
        assert_ne!(base, changed.fingerprint());

        let mut changed = Config::default();
        changed
            .runners
            .insert("jest".to_string(), "npx jest".to_string());
        assert_ne!(base, changed.fingerprint());

        let mut changed = Config::default();
        changed.asset_extensions.push(".png".to_string());
        assert_ne!(base, changed.fingerprint());
    }

    #[test]
    fn test_expanded_global_and_package_global_dependencies() {
        let config = Config::default();

        for path in [
            "tsconfig.spec.json",
            "vite.config.ts",
            "playwright.config.ts",
            ".babelrc",
            ".babelrc.json",
            ".swcrc",
            ".scopetestrc.json",
        ] {
            assert!(
                config.is_global_dependency(Path::new(path)),
                "expected {path} to be a global dependency"
            );
        }
        assert!(!config.is_global_dependency(Path::new("packages/app/vite.config.ts")));
        assert!(!config.is_global_dependency(Path::new("packages/app/.scopetestrc.json")));

        for path in [
            "packages/app/tsconfig.spec.json",
            "packages/app/vite.config.ts",
            "packages/app/playwright.config.ts",
            "packages/app/.babelrc",
            "packages/app/.babelrc.json",
            "packages/app/.swcrc",
        ] {
            assert!(
                config.is_package_global_dependency(Path::new(path)),
                "expected {path} to be a package global dependency"
            );
        }
        assert!(!config.is_package_global_dependency(Path::new("packages/app/.scopetestrc.json")));
    }

    #[test]
    fn test_expanded_test_patterns_and_mocks_exclusion() {
        let config = Config::default();

        for path in [
            "src/foo.spec.mts",
            "src/foo.test.mts",
            "src/foo.spec.cts",
            "src/foo.test.cts",
            "src/foo.spec.mjs",
            "src/foo.test.mjs",
            "src/foo.spec.cjs",
            "src/foo.test.cjs",
            "src/Component.spec.vue",
            "src/Component.test.vue",
            "__tests__/a.ts",
            "src/__tests__/a.ts",
            "src/__tests__/nested/a.tsx",
            "src/__tests__/a.mts",
            "src/__tests__/a.cts",
            "src/__tests__/a.js",
            "src/__tests__/a.jsx",
            "src/__tests__/a.mjs",
            "src/__tests__/a.cjs",
            "src/__tests__/my__mocks__.ts",
        ] {
            assert!(
                config.is_test_file(Path::new(path)),
                "expected {path} to be recognized as a test file"
            );
        }

        for path in [
            "__tests__/__mocks__/a.ts",
            "src/__tests__/__mocks__/foo.ts",
            "src\\__tests__\\__mocks__\\foo.ts",
            "src/__mocks__/foo.spec.ts",
            "__mocks__/foo.test.mts",
        ] {
            assert!(
                !config.is_test_file(Path::new(path)),
                "expected {path} NOT to be recognized as a test file"
            );
        }
    }

    #[test]
    fn test_runner_glob_validation() {
        let mut config = Config::default();
        config
            .runners
            .insert("packages/[".to_string(), "npx vitest run".to_string());
        let err = config.compile().unwrap_err();
        assert!(matches!(err, ConfigError::ParseError(_)));
        assert!(err.to_string().contains("Invalid runner glob pattern"));

        for empty_key in ["", "   ", "./"] {
            let mut empty_cfg = Config::default();
            empty_cfg
                .runners
                .insert(empty_key.to_string(), "npx jest".to_string());
            let err = empty_cfg.compile().unwrap_err();
            assert!(
                matches!(err, ConfigError::ParseError(_)),
                "expected ParseError for runner key {empty_key:?}"
            );
        }

        let temp = TempDir::new().unwrap();
        std::fs::write(
            temp.path().join(CONFIG_FILE),
            r#"{"runners": {"packages/[": "npx vitest run"}}"#,
        )
        .unwrap();
        let err = Config::load(temp.path()).unwrap_err();
        assert!(matches!(err, ConfigError::ParseError(_)));

        let mut valid_cfg = Config::default();
        valid_cfg
            .runners
            .insert("packages/web/**".to_string(), "npx vitest run".to_string());
        valid_cfg
            .runners
            .insert("packages/api".to_string(), "npx jest".to_string());
        valid_cfg
            .runners
            .insert(".".to_string(), "npm test".to_string());
        valid_cfg.compile().unwrap();
    }
}
