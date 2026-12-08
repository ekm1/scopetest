use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Paths,
    Json,
    List,
    Markdown,
}

impl std::str::FromStr for OutputFormat {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_lowercase().as_str() {
            "paths" | "jest" | "vitest" => Ok(OutputFormat::Paths),
            "json" => Ok(OutputFormat::Json),
            "list" => Ok(OutputFormat::List),
            "md" | "markdown" => Ok(OutputFormat::Markdown),
            _ => Err(format!(
                "Unknown format: {s}. Use: paths, list, json, markdown"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AffectedStats {
    pub total_tests: usize,
    pub affected_tests: usize,
    pub total_sources: usize,
    pub affected_sources: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonOutput {
    pub tests: Vec<String>,
    pub sources: Vec<String>,
    pub stats: AffectedStats,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
}

pub struct OutputFormatter;

impl OutputFormatter {
    /// Space-separated paths for test runners
    pub fn format_paths(files: &[PathBuf]) -> String {
        files
            .iter()
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Shell-quoted space-separated paths so special characters like `app/(auth)/[id]/page.spec.tsx`
    /// or spaces never break `sh -c` or Windows command execution.
    pub fn format_paths_quoted(files: &[PathBuf]) -> String {
        files
            .iter()
            .map(|p| quote_arg(&p.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn format_json(
        tests: &[PathBuf],
        sources: &[PathBuf],
        total_tests: usize,
        total_sources: usize,
        trigger_reason: Option<String>,
        packages: Vec<String>,
    ) -> String {
        let output = JsonOutput {
            tests: tests
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            sources: sources
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            stats: AffectedStats {
                total_tests,
                affected_tests: tests.len(),
                total_sources,
                affected_sources: sources.len(),
            },
            trigger_reason,
            packages,
        };

        serde_json::to_string_pretty(&output).unwrap_or_default()
    }

    pub fn format_list(files: &[PathBuf]) -> String {
        files
            .iter()
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn format_markdown(
        tests: &[PathBuf],
        sources: &[PathBuf],
        total_tests: usize,
        total_sources: usize,
        trigger_reason: Option<&str>,
        top_drivers: &[(PathBuf, usize)],
    ) -> String {
        let mut out = String::from("## Scopetest Affected Summary\n\n");

        if let Some(reason) = trigger_reason {
            let _ = writeln!(out, "> **Trigger:** {reason}\n");
        }

        let test_pct = percentage(tests.len(), total_tests);
        let source_pct = percentage(sources.len(), total_sources);

        out.push_str("| Metric | Affected | Total | Share |\n");
        out.push_str("| --- | ---: | ---: | ---: |\n");
        let _ = writeln!(
            out,
            "| Tests | {} | {} | {:.1}% |",
            tests.len(),
            total_tests,
            test_pct
        );
        let _ = writeln!(
            out,
            "| Sources | {} | {} | {:.1}% |",
            sources.len(),
            total_sources,
            source_pct
        );

        if !top_drivers.is_empty() {
            out.push_str("\n### Top Drivers\n\n");
            for (driver, count) in top_drivers {
                let noun = if *count == 1 { "test" } else { "tests" };
                let _ = writeln!(out, "- `{}` ({} {})", driver.to_string_lossy(), count, noun);
            }
        }

        if tests.is_empty() {
            out.push_str("\nNo affected tests.\n");
        } else {
            let _ = writeln!(out, "\n### Affected Tests ({})\n", tests.len());
            append_markdown_file_list(&mut out, tests, "tests");
        }

        if !sources.is_empty() {
            let _ = writeln!(out, "\n### Affected Sources ({})\n", sources.len());
            append_markdown_file_list(&mut out, sources, "sources");
        }

        out
    }
}

fn percentage(part: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        (part as f64 / total as f64) * 100.0
    }
}

fn append_markdown_file_list(out: &mut String, files: &[PathBuf], label: &str) {
    const COLLAPSE_THRESHOLD: usize = 25;

    if files.len() > COLLAPSE_THRESHOLD {
        let _ = writeln!(
            out,
            "<details>\n<summary>Show all {} {}</summary>\n",
            files.len(),
            label
        );
        for file in files {
            let _ = writeln!(out, "- `{}`", file.to_string_lossy());
        }
        out.push_str("\n</details>\n");
    } else {
        for file in files {
            let _ = writeln!(out, "- `{}`", file.to_string_lossy());
        }
    }
}

#[cfg(not(windows))]
fn quote_arg(s: &str) -> String {
    shlex::try_quote(s)
        .map(|cow| cow.into_owned())
        .unwrap_or_else(|_| format!("'{}'", s.replace('\'', "'\\''")))
}

#[cfg(windows)]
fn quote_arg(s: &str) -> String {
    quote_windows_arg(s)
}

#[cfg(any(windows, test))]
fn quote_windows_arg(s: &str) -> String {
    if s.is_empty() {
        return "\"\"".to_string();
    }

    let is_safe = s.bytes().all(|b| {
        matches!(
            b,
            b'a'..=b'z'
                | b'A'..=b'Z'
                | b'0'..=b'9'
                | b'/'
                | b'\\'
                | b'.'
                | b'_'
                | b'-'
                | b':'
        )
    });

    if is_safe {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('"', "\\\""))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_paths_empty() {
        let pattern = OutputFormatter::format_paths(&[]);
        assert_eq!(pattern, "");
    }

    #[test]
    fn test_paths_single() {
        let tests = vec![PathBuf::from("src/foo.spec.ts")];
        let pattern = OutputFormatter::format_paths(&tests);
        assert_eq!(pattern, "src/foo.spec.ts");
    }

    #[test]
    fn test_paths_multiple() {
        let tests = vec![
            PathBuf::from("src/foo.spec.ts"),
            PathBuf::from("src/bar.test.ts"),
        ];
        let pattern = OutputFormatter::format_paths(&tests);
        assert_eq!(pattern, "src/foo.spec.ts src/bar.test.ts");
    }

    #[test]
    fn test_format_paths_quoted_special_chars_and_spaces() {
        let tests = vec![
            PathBuf::from("src/simple.spec.ts"),
            PathBuf::from("app/(auth)/[id]/page.spec.tsx"),
            PathBuf::from("src/my component/foo.spec.ts"),
        ];

        let quoted = OutputFormatter::format_paths_quoted(&tests);

        #[cfg(not(windows))]
        {
            assert_eq!(
                quoted,
                "src/simple.spec.ts 'app/(auth)/[id]/page.spec.tsx' 'src/my component/foo.spec.ts'"
            );
            let parsed = shlex::split(&quoted).unwrap();
            assert_eq!(
                parsed,
                vec![
                    "src/simple.spec.ts",
                    "app/(auth)/[id]/page.spec.tsx",
                    "src/my component/foo.spec.ts",
                ]
            );
        }

        #[cfg(windows)]
        {
            assert_eq!(
                quoted,
                "src/simple.spec.ts \"app/(auth)/[id]/page.spec.tsx\" \"src/my component/foo.spec.ts\""
            );
        }

        assert_eq!(
            quote_windows_arg("app/(auth)/[id]/page.spec.tsx"),
            "\"app/(auth)/[id]/page.spec.tsx\""
        );
        assert_eq!(quote_windows_arg("src/my file.ts"), "\"src/my file.ts\"");
        assert_eq!(quote_windows_arg("src/simple.ts"), "src/simple.ts");
    }

    #[test]
    fn test_format_list() {
        let files = vec![PathBuf::from("src/a.ts"), PathBuf::from("src/b.ts")];
        let list = OutputFormatter::format_list(&files);
        assert_eq!(list, "src/a.ts\nsrc/b.ts");
    }

    #[test]
    fn test_format_parse() {
        assert!(matches!(
            "paths".parse::<OutputFormat>(),
            Ok(OutputFormat::Paths)
        ));
        assert!(matches!(
            "jest".parse::<OutputFormat>(),
            Ok(OutputFormat::Paths)
        ));
        assert!(matches!(
            "vitest".parse::<OutputFormat>(),
            Ok(OutputFormat::Paths)
        ));
        assert!(matches!(
            "list".parse::<OutputFormat>(),
            Ok(OutputFormat::List)
        ));
        assert!(matches!(
            "json".parse::<OutputFormat>(),
            Ok(OutputFormat::Json)
        ));
        assert!(matches!(
            "md".parse::<OutputFormat>(),
            Ok(OutputFormat::Markdown)
        ));
        assert!(matches!(
            "markdown".parse::<OutputFormat>(),
            Ok(OutputFormat::Markdown)
        ));
        assert!(matches!(
            "Markdown".parse::<OutputFormat>(),
            Ok(OutputFormat::Markdown)
        ));
        assert!("invalid".parse::<OutputFormat>().is_err());
    }

    #[test]
    fn test_format_json_separate_tests_sources_and_optional_fields() {
        let tests = vec![
            PathBuf::from("src/a.spec.ts"),
            PathBuf::from("src/b.spec.ts"),
        ];
        let sources = vec![PathBuf::from("src/a.ts")];

        let json_minimal = OutputFormatter::format_json(&tests, &sources, 10, 50, None, Vec::new());
        let val_minimal: serde_json::Value = serde_json::from_str(&json_minimal).unwrap();
        assert_eq!(
            val_minimal["tests"],
            serde_json::json!(["src/a.spec.ts", "src/b.spec.ts"])
        );
        assert_eq!(val_minimal["sources"], serde_json::json!(["src/a.ts"]));
        assert_eq!(val_minimal["stats"]["total_tests"], 10);
        assert_eq!(val_minimal["stats"]["affected_tests"], 2);
        assert_eq!(val_minimal["stats"]["total_sources"], 50);
        assert_eq!(val_minimal["stats"]["affected_sources"], 1);
        assert!(val_minimal.get("trigger_reason").is_none());
        assert!(val_minimal.get("packages").is_none());

        let json_full = OutputFormatter::format_json(
            &tests,
            &sources,
            10,
            50,
            Some("Global config changed: tsconfig.json".to_string()),
            vec!["@app/web".to_string()],
        );
        let val_full: serde_json::Value = serde_json::from_str(&json_full).unwrap();
        assert_eq!(
            val_full["trigger_reason"],
            "Global config changed: tsconfig.json"
        );
        assert_eq!(val_full["packages"], serde_json::json!(["@app/web"]));

        let parsed: JsonOutput = serde_json::from_str(&json_minimal).unwrap();
        assert_eq!(parsed.trigger_reason, None);
        assert!(parsed.packages.is_empty());
    }

    #[test]
    fn test_format_markdown() {
        let tests = vec![
            PathBuf::from("src/foo.spec.ts"),
            PathBuf::from("src/bar.test.ts"),
        ];
        let sources = vec![PathBuf::from("src/utils.ts")];
        let drivers = vec![
            (PathBuf::from("src/utils.ts"), 2),
            (PathBuf::from("src/single.ts"), 1),
        ];

        let md = OutputFormatter::format_markdown(
            &tests,
            &sources,
            20,
            100,
            Some("Lockfile updated: pnpm-lock.yaml"),
            &drivers,
        );

        assert!(md.contains("## Scopetest Affected Summary"));
        assert!(md.contains("Lockfile updated: pnpm-lock.yaml"));
        assert!(md.contains("| Tests | 2 | 20 | 10.0% |"));
        assert!(md.contains("| Sources | 1 | 100 | 1.0% |"));
        assert!(md.contains("### Top Drivers"));
        assert!(md.contains("- `src/utils.ts` (2 tests)"));
        assert!(md.contains("- `src/single.ts` (1 test)"));
        assert!(md.contains("### Affected Tests (2)"));
        assert!(md.contains("- `src/foo.spec.ts`"));
        assert!(md.contains("- `src/bar.test.ts`"));
        assert!(md.contains("### Affected Sources (1)"));
        assert!(md.contains("- `src/utils.ts`"));

        let md_empty = OutputFormatter::format_markdown(&[], &[], 0, 0, None, &[]);
        assert!(md_empty.contains("No affected tests."));
        assert!(!md_empty.contains("### Top Drivers"));
        assert!(!md_empty.contains("### Affected Sources"));
    }
}
