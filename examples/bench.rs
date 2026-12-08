use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use scopetest::cache::CacheManager;
use scopetest::git::ChangeSet;
use scopetest::{AffectedTestFinder, Config, GraphBuilder};
use tempfile::TempDir;

const DEFAULT_FILE_COUNT: usize = 5_000;
const MIN_FILE_COUNT: usize = 3;

struct GeneratedStats {
    packages: usize,
    sources: usize,
    tests: usize,
    barrels: usize,
    sample_leaf: PathBuf,
}

impl GeneratedStats {
    fn total_ts_files(&self) -> usize {
        self.sources + self.tests + self.barrels
    }
}

fn parse_target_files() -> Result<Option<usize>> {
    let mut args = env::args().skip(1);
    let Some(first) = args.next() else {
        return Ok(Some(DEFAULT_FILE_COUNT));
    };

    if matches!(first.as_str(), "-h" | "--help") {
        println!(
            "Usage: cargo run --release --example bench -- [N]\n\n\
             Generates a synthetic TypeScript monorepo with N files (default: {DEFAULT_FILE_COUNT}, min: {MIN_FILE_COUNT})\n\
             and benchmarks cold build, cache save/load, incremental update, and affected query."
        );
        return Ok(None);
    }

    if args.next().is_some() {
        bail!("Expected at most one positional argument [N]");
    }

    let count: usize = first
        .parse()
        .with_context(|| format!("Invalid file count '{first}'; expected a positive integer"))?;
    if count < MIN_FILE_COUNT {
        bail!("File count N must be at least {MIN_FILE_COUNT} (got {count})");
    }

    Ok(Some(count))
}

fn generate_monorepo(root: &Path, target_files: usize) -> Result<GeneratedStats> {
    let pkg_count = if target_files < 12 {
        1
    } else {
        (target_files / 200).clamp(2, 50)
    };

    let barrels = pkg_count;
    let remaining = target_files - barrels;
    let max_tests = remaining - pkg_count;
    let total_tests = (target_files / 4).clamp(1, max_tests);
    let total_sources = remaining - total_tests;

    let root_pkg = serde_json::json!({
        "name": "scopetest-bench-monorepo",
        "private": true,
        "workspaces": ["packages/*"]
    });
    fs::write(
        root.join("package.json"),
        serde_json::to_string_pretty(&root_pkg)?,
    )
    .context("Failed to write root package.json")?;

    let root_tsconfig = serde_json::json!({
        "compilerOptions": {
            "target": "ES2022",
            "module": "ESNext",
            "moduleResolution": "bundler",
            "baseUrl": ".",
            "paths": {
                "@bench/*": ["packages/*/src"]
            }
        }
    });
    fs::write(
        root.join("tsconfig.json"),
        serde_json::to_string_pretty(&root_tsconfig)?,
    )
    .context("Failed to write root tsconfig.json")?;

    let source_counts: Vec<usize> = (0..pkg_count)
        .map(|p| (total_sources / pkg_count) + usize::from(p < (total_sources % pkg_count)))
        .collect();
    let test_counts: Vec<usize> = (0..pkg_count)
        .map(|p| (total_tests / pkg_count) + usize::from(p < (total_tests % pkg_count)))
        .collect();

    for (pkg_idx, (&sources_in_pkg, &tests_in_pkg)) in
        source_counts.iter().zip(&test_counts).enumerate()
    {
        let pkg_dir = root.join("packages").join(format!("pkg-{pkg_idx}"));
        let src_dir = pkg_dir.join("src");
        fs::create_dir_all(&src_dir)
            .with_context(|| format!("Failed to create directory {}", src_dir.display()))?;

        let pkg_json = serde_json::json!({
            "name": format!("@bench/pkg-{pkg_idx}"),
            "version": "1.0.0",
            "main": "dist/index.js",
            "source": "src/index.ts"
        });
        fs::write(
            pkg_dir.join("package.json"),
            serde_json::to_string_pretty(&pkg_json)?,
        )
        .with_context(|| format!("Failed to write package.json for pkg-{pkg_idx}"))?;

        let mut barrel_content = String::with_capacity(sources_in_pkg * 96);

        for mod_idx in 0..sources_in_pkg {
            let mut src = String::with_capacity(384);

            let has_neighbor = !mod_idx.is_multiple_of(4);
            if has_neighbor {
                let prev = mod_idx - 1;
                let _ = writeln!(
                    src,
                    "import {{ compute_{pkg_idx}_{prev} }} from './mod_{prev}';"
                );
            }

            let has_type_neighbor = mod_idx > 0 && mod_idx.is_multiple_of(8);
            if has_type_neighbor {
                let prev4 = mod_idx - 4;
                let _ = writeln!(
                    src,
                    "import type {{ Model_{pkg_idx}_{prev4} }} from './mod_{prev4}';"
                );
            }

            let cross_dep = if pkg_idx > 0 {
                let dep_pkg = if mod_idx.is_multiple_of(3) {
                    0
                } else {
                    pkg_idx - 1
                };
                let dep_mod = mod_idx % source_counts[dep_pkg];
                let _ = writeln!(
                    src,
                    "import {{ compute_{dep_pkg}_{dep_mod} }} from '@bench/pkg-{dep_pkg}';"
                );
                Some((dep_pkg, dep_mod))
            } else {
                None
            };

            let _ = writeln!(src);
            let _ = writeln!(
                src,
                "export interface Model_{pkg_idx}_{mod_idx} {{\n  id: number;\n  value: number;\n}}"
            );

            if has_type_neighbor {
                let prev4 = mod_idx - 4;
                let _ = writeln!(
                    src,
                    "export type DerivedModel_{pkg_idx}_{mod_idx} = Model_{pkg_idx}_{mod_idx} & Pick<Model_{pkg_idx}_{prev4}, 'value'>;"
                );
            }

            let _ = writeln!(src);
            let _ = writeln!(
                src,
                "export function compute_{pkg_idx}_{mod_idx}(x: number): number {{"
            );
            let _ = writeln!(src, "  let acc = x + {mod_idx} + 1;");
            if has_neighbor {
                let prev = mod_idx - 1;
                let _ = writeln!(src, "  acc += compute_{pkg_idx}_{prev}(x);");
            }
            if let Some((dep_pkg, dep_mod)) = cross_dep {
                let _ = writeln!(src, "  acc += compute_{dep_pkg}_{dep_mod}(x);");
            }
            let _ = writeln!(src, "  return acc;");
            let _ = writeln!(src, "}}");

            fs::write(src_dir.join(format!("mod_{mod_idx}.ts")), src)
                .with_context(|| format!("Failed to write pkg-{pkg_idx}/src/mod_{mod_idx}.ts"))?;

            let _ = writeln!(
                barrel_content,
                "export {{ compute_{pkg_idx}_{mod_idx} }} from './mod_{mod_idx}';"
            );
            let _ = writeln!(
                barrel_content,
                "export type {{ Model_{pkg_idx}_{mod_idx} }} from './mod_{mod_idx}';"
            );
        }

        fs::write(src_dir.join("index.ts"), barrel_content)
            .with_context(|| format!("Failed to write barrel for pkg-{pkg_idx}"))?;

        for t_idx in 0..tests_in_pkg {
            let target_mod = (t_idx * sources_in_pkg) / tests_in_pkg;
            let mut spec = String::with_capacity(256);
            let _ = writeln!(
                spec,
                "import {{ compute_{pkg_idx}_{target_mod} }} from './mod_{target_mod}';"
            );
            let _ = writeln!(spec);
            let _ = writeln!(spec, "describe('pkg-{pkg_idx}/mod_{target_mod}', () => {{");
            let _ = writeln!(spec, "  it('computes value', () => {{");
            let _ = writeln!(
                spec,
                "    const result = compute_{pkg_idx}_{target_mod}(1);"
            );
            let _ = writeln!(spec, "    expect(result).toBeGreaterThan(0);");
            let _ = writeln!(spec, "  }});");
            let _ = writeln!(spec, "}});");

            fs::write(src_dir.join(format!("mod_{target_mod}.spec.ts")), spec).with_context(
                || format!("Failed to write pkg-{pkg_idx}/src/mod_{target_mod}.spec.ts"),
            )?;
        }
    }

    Ok(GeneratedStats {
        packages: pkg_count,
        sources: total_sources,
        tests: total_tests,
        barrels,
        sample_leaf: PathBuf::from("packages/pkg-0/src/mod_0.ts"),
    })
}

fn format_duration(dur: Duration) -> String {
    let secs = dur.as_secs_f64();
    if secs >= 1.0 {
        format!("{secs:.2} s")
    } else if secs >= 1e-3 {
        format!("{:.2} ms", secs * 1e3)
    } else {
        format!("{:.1} µs", secs * 1e6)
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.2} MB", b / MB)
    } else {
        format!("{:.2} KB", b / KB)
    }
}

fn print_table(rows: &[(&str, String, String)]) {
    let stage_w = rows
        .iter()
        .map(|(stage, _, _)| stage.len())
        .max()
        .unwrap_or(0)
        .max("Benchmark Stage".len());
    let time_w = rows
        .iter()
        .map(|(_, time, _)| time.chars().count())
        .max()
        .unwrap_or(0)
        .max("Time".len());
    let details_w = rows
        .iter()
        .map(|(_, _, details)| details.chars().count())
        .max()
        .unwrap_or(0)
        .max("Details".len());

    let border = format!(
        "+-{}-+-{}-+-{}-+",
        "-".repeat(stage_w),
        "-".repeat(time_w),
        "-".repeat(details_w),
    );

    println!("{border}");
    println!(
        "| {:<stage_w$} | {:>time_w$} | {:<details_w$} |",
        "Benchmark Stage", "Time", "Details"
    );
    println!("{border}");
    for (stage, time, details) in rows {
        println!("| {stage:<stage_w$} | {time:>time_w$} | {details:<details_w$} |");
    }
    println!("{border}");
}

fn main() -> Result<()> {
    let Some(target_files) = parse_target_files()? else {
        return Ok(());
    };

    let temp_dir = TempDir::new().context("Failed to create temporary workspace directory")?;
    let root = temp_dir.path();

    let gen_start = Instant::now();
    let stats = generate_monorepo(root, target_files)?;
    let gen_dur = gen_start.elapsed();

    let builder = GraphBuilder::new(root.to_path_buf(), Config::default());

    let cold_start = Instant::now();
    let graph = builder
        .build()
        .context("Cold dependency graph build failed")?;
    let cold_dur = cold_start.elapsed();

    let graph_files = graph.file_count();
    let graph_edges = graph.edge_count();
    let files_per_sec = graph_files as f64 / cold_dur.as_secs_f64().max(1e-9);

    let cache = CacheManager::new(root);
    let save_start = Instant::now();
    cache.save(&graph).context("Failed to save graph cache")?;
    let save_dur = save_start.elapsed();
    let cache_size = cache
        .cache_file_size()
        .context("Expected cache.bin to exist after save")?;

    let expected_hash = builder.config_and_tsconfig_hash();
    let load_start = Instant::now();
    let mut loaded_graph = cache
        .load(Some(expected_hash))
        .context("Failed to load graph cache")?
        .context("Expected cache.bin to contain a saved graph")?;
    let load_dur = load_start.elapsed();
    let loaded_files = loaded_graph.file_count();
    let loaded_edges = loaded_graph.edge_count();

    // Modify one leaf source file on disk (changing both content and size).
    let modified_abs = root.join(&stats.sample_leaf);
    let mut modified_content = fs::read_to_string(&modified_abs)
        .with_context(|| format!("Failed to read {}", modified_abs.display()))?;
    modified_content.push_str("\nexport const benchUpdatedMarker = 42;\n");
    fs::write(&modified_abs, modified_content)
        .with_context(|| format!("Failed to update {}", modified_abs.display()))?;

    let inc_start = Instant::now();
    let update = builder
        .update_incremental(&mut loaded_graph)
        .context("Incremental graph update failed")?;
    let inc_dur = inc_start.elapsed();

    let finder = AffectedTestFinder::new(&loaded_graph);
    let (total_graph_tests, _) = finder.get_totals();
    let changes = ChangeSet {
        modified: vec![stats.sample_leaf.clone()],
        ..Default::default()
    };

    let aff_start = Instant::now();
    let affected = finder.find_affected(&changes);
    let aff_dur = aff_start.elapsed();

    let affected_pct = if total_graph_tests > 0 {
        (affected.tests.len() as f64 / total_graph_tests as f64) * 100.0
    } else {
        0.0
    };

    println!("scopetest Synthetic Monorepo Benchmark");
    println!("======================================");
    println!(
        "Packages        : {} (@bench/pkg-0 .. @bench/pkg-{})",
        stats.packages,
        stats.packages - 1
    );
    println!(
        "Generated files : {} TS files ({} sources + {} tests + {} barrels)",
        stats.total_ts_files(),
        stats.sources,
        stats.tests,
        stats.barrels
    );
    println!("Generation time : {}", format_duration(gen_dur));
    println!("Modified leaf   : {}", stats.sample_leaf.display());
    println!();

    let rows = [
        (
            "Cold build",
            format_duration(cold_dur),
            format!("{files_per_sec:.0} files/s | {graph_files} nodes, {graph_edges} edges"),
        ),
        (
            "Cache save",
            format_duration(save_dur),
            format!(
                "cache.bin: {} ({cache_size} bytes)",
                format_bytes(cache_size)
            ),
        ),
        (
            "Cache load",
            format_duration(load_dur),
            format!("{loaded_files} nodes, {loaded_edges} edges restored"),
        ),
        (
            "Warm incremental update",
            format_duration(inc_dur),
            format!("updated_count: {}", update.updated_count),
        ),
        (
            "Affected query",
            format_duration(aff_dur),
            format!(
                "{} / {total_graph_tests} tests affected ({affected_pct:.1}%)",
                affected.tests.len()
            ),
        ),
    ];

    print_table(&rows);

    Ok(())
}
