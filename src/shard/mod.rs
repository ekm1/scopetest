use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::graph::DependencyGraph;

const DEFAULT_FALLBACK_DURATION_MS: f64 = 1000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TestOrder {
    #[default]
    Alpha,
    Distance,
}

impl FromStr for TestOrder {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "alpha" => Ok(Self::Alpha),
            "distance" => Ok(Self::Distance),
            _ => Err(format!(
                "Invalid test order '{s}': expected 'alpha' or 'distance'"
            )),
        }
    }
}

impl fmt::Display for TestOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Alpha => f.write_str("alpha"),
            Self::Distance => f.write_str("distance"),
        }
    }
}

pub fn order_tests(
    tests: &[PathBuf],
    distances: &HashMap<PathBuf, usize>,
    order: TestOrder,
) -> Vec<PathBuf> {
    let mut ordered = tests.to_vec();
    match order {
        TestOrder::Alpha => {
            ordered.sort();
        }
        TestOrder::Distance => {
            ordered.sort_by(|a, b| {
                let da = lookup_distance(distances, a);
                let db = lookup_distance(distances, b);
                da.cmp(&db).then_with(|| a.cmp(b))
            });
        }
    }
    ordered
}

fn lookup_distance(distances: &HashMap<PathBuf, usize>, path: &Path) -> usize {
    distances
        .get(path)
        .copied()
        .or_else(|| {
            let norm = DependencyGraph::normalize_rel_path(path);
            distances.get(&norm).copied()
        })
        .unwrap_or(usize::MAX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardSpec {
    pub index: usize,
    pub total: usize,
}

impl FromStr for ShardSpec {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let Some((index_raw, total_raw)) = trimmed.split_once('/') else {
            return Err(format!("Invalid shard format '{s}': expected K/N"));
        };
        if total_raw.contains('/') {
            return Err(format!("Invalid shard format '{s}': expected K/N"));
        }

        let index = index_raw
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("Invalid shard format '{s}': expected K/N"))?;
        let total = total_raw
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("Invalid shard format '{s}': expected K/N"))?;

        if total == 0 {
            return Err("Shard total must be >= 1".to_string());
        }
        if index == 0 || index > total {
            return Err(format!(
                "Shard index must be between 1 and total ({total}), got {index}"
            ));
        }

        Ok(Self { index, total })
    }
}

impl fmt::Display for ShardSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.index, self.total)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TimingData {
    durations_ms: HashMap<PathBuf, f64>,
}

impl TimingData {
    pub fn from_file(path: &Path, root: &Path) -> Result<Self, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("Failed to read timing file '{}': {e}", path.display()))?;
        Self::from_str_auto(&content, root)
    }

    pub fn from_str_auto(content: &str, root: &Path) -> Result<Self, String> {
        let trimmed = content.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() {
            return Err("Timing data is empty".to_string());
        }

        let normalizer = PathNormalizer::new(root);
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            parse_jest_json(trimmed, &normalizer)
        } else if trimmed.starts_with('<') {
            parse_junit_xml(trimmed, &normalizer)
        } else {
            Err("Unrecognized timing format: expected Jest JSON or JUnit XML".to_string())
        }
    }

    pub fn insert(&mut self, path: PathBuf, duration_ms: f64) {
        if !duration_ms.is_finite() || duration_ms < 0.0 {
            return;
        }
        let norm = DependencyGraph::normalize_rel_path(&path);
        if norm.as_os_str().is_empty() || norm == Path::new(".") {
            return;
        }
        self.durations_ms.insert(norm, duration_ms);
    }

    pub fn duration_ms(&self, path: &Path) -> Option<f64> {
        self.durations_ms.get(path).copied().or_else(|| {
            let norm = DependencyGraph::normalize_rel_path(path);
            self.durations_ms.get(&norm).copied()
        })
    }

    pub fn average_ms(&self) -> f64 {
        if self.durations_ms.is_empty() {
            DEFAULT_FALLBACK_DURATION_MS
        } else {
            let total: f64 = self.durations_ms.values().sum();
            total / self.durations_ms.len() as f64
        }
    }

    pub fn len(&self) -> usize {
        self.durations_ms.len()
    }

    pub fn is_empty(&self) -> bool {
        self.durations_ms.is_empty()
    }
}

pub fn shard_tests(
    tests: &[PathBuf],
    shard: ShardSpec,
    timings: Option<&TimingData>,
) -> Vec<PathBuf> {
    if shard.total <= 1 {
        return tests.to_vec();
    }
    if shard.index == 0 || shard.index > shard.total {
        return Vec::new();
    }

    if let Some(timing_data) = timings
        && !timing_data.is_empty()
    {
        let fallback_ms = timing_data.average_ms();
        let mut indexed: Vec<(usize, &PathBuf, f64)> = tests
            .iter()
            .enumerate()
            .map(|(orig_idx, path)| {
                let est = timing_data.duration_ms(path).unwrap_or(fallback_ms);
                let safe_est = if est.is_finite() && est >= 0.0 {
                    est
                } else {
                    fallback_ms
                };
                (orig_idx, path, safe_est)
            })
            .collect();

        // Longest Processing Time (LPT) first, deterministic tie-break by path asc then input index.
        indexed.sort_by(|a, b| {
            b.2.total_cmp(&a.2)
                .then_with(|| a.1.cmp(b.1))
                .then_with(|| a.0.cmp(&b.0))
        });

        let mut bucket_loads = vec![0.0_f64; shard.total];
        let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); shard.total];

        for (orig_idx, _, duration) in indexed {
            let mut best_bucket = 0usize;
            let mut best_load = bucket_loads[0];
            for (b_idx, &load) in bucket_loads.iter().enumerate().skip(1) {
                if load < best_load {
                    best_load = load;
                    best_bucket = b_idx;
                }
            }
            bucket_loads[best_bucket] += duration;
            buckets[best_bucket].push(orig_idx);
        }

        let mut selected = std::mem::take(&mut buckets[shard.index - 1]);
        selected.sort_unstable();
        selected
            .into_iter()
            .map(|orig_idx| tests[orig_idx].clone())
            .collect()
    } else {
        tests
            .iter()
            .enumerate()
            .filter(|(i, _)| i % shard.total == shard.index - 1)
            .map(|(_, path)| path.clone())
            .collect()
    }
}

struct PathNormalizer {
    norm_root: Option<PathBuf>,
    norm_canon_root: Option<PathBuf>,
}

impl PathNormalizer {
    fn new(root: &Path) -> Self {
        let norm = DependencyGraph::normalize_rel_path(root);
        let norm_root = if norm.as_os_str().is_empty() || norm == Path::new(".") {
            None
        } else {
            Some(norm)
        };
        let norm_canon_root = std::fs::canonicalize(root)
            .ok()
            .map(|p| DependencyGraph::normalize_rel_path(&p))
            .filter(|p| !p.as_os_str().is_empty() && p != Path::new("."));
        Self {
            norm_root,
            norm_canon_root,
        }
    }

    fn normalize(&self, raw: &str) -> PathBuf {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return PathBuf::new();
        }

        let norm_path = DependencyGraph::normalize_rel_path(Path::new(trimmed));
        if norm_path.as_os_str().is_empty() || norm_path == Path::new(".") {
            return PathBuf::new();
        }

        if let Some(root) = &self.norm_root
            && let Ok(rel) = norm_path.strip_prefix(root)
        {
            return clean_stripped(rel);
        }

        if let Some(canon_root) = &self.norm_canon_root {
            if let Ok(rel) = norm_path.strip_prefix(canon_root) {
                return clean_stripped(rel);
            }

            if norm_path.is_absolute()
                && let Ok(canon_file) = std::fs::canonicalize(&norm_path)
            {
                let norm_canon_file = DependencyGraph::normalize_rel_path(&canon_file);
                if let Ok(rel) = norm_canon_file.strip_prefix(canon_root) {
                    return clean_stripped(rel);
                }
                if let Some(root) = &self.norm_root
                    && let Ok(rel) = norm_canon_file.strip_prefix(root)
                {
                    return clean_stripped(rel);
                }
            }
        }

        norm_path
    }
}

fn clean_stripped(rel: &Path) -> PathBuf {
    let clean = DependencyGraph::normalize_rel_path(rel);
    if clean == Path::new(".") {
        PathBuf::new()
    } else {
        clean
    }
}

fn add_duration(map: &mut HashMap<PathBuf, f64>, path: PathBuf, duration_ms: f64) {
    if !duration_ms.is_finite() || duration_ms < 0.0 {
        return;
    }
    if path.as_os_str().is_empty() || path == Path::new(".") {
        return;
    }
    *map.entry(path).or_insert(0.0) += duration_ms;
}

fn parse_jest_json(content: &str, normalizer: &PathNormalizer) -> Result<TimingData, String> {
    let value: serde_json::Value = serde_json::from_str(content)
        .map_err(|e| format!("Failed to parse Jest JSON timing data: {e}"))?;

    let mut durations_ms = HashMap::new();

    match value {
        serde_json::Value::Object(obj) => {
            if let Some(results) = obj.get("testResults").and_then(|v| v.as_array()) {
                for entry in results {
                    extract_jest_result_entry(entry, normalizer, &mut durations_ms);
                }
            } else {
                // Also support a flat JSON map of { "path/to/test.ts": duration_ms }.
                for (key, val) in obj {
                    if let Some(ms) = val.as_f64() {
                        let norm = normalizer.normalize(&key);
                        add_duration(&mut durations_ms, norm, ms);
                    }
                }
            }
        }
        serde_json::Value::Array(results) => {
            for entry in results {
                extract_jest_result_entry(&entry, normalizer, &mut durations_ms);
            }
        }
        _ => {
            return Err("Invalid Jest JSON timing data: expected JSON object or array".to_string());
        }
    }

    Ok(TimingData { durations_ms })
}

fn extract_jest_result_entry(
    entry: &serde_json::Value,
    normalizer: &PathNormalizer,
    durations_ms: &mut HashMap<PathBuf, f64>,
) {
    let Some(name) = entry
        .get("name")
        .or_else(|| entry.get("file"))
        .and_then(|v| v.as_str())
    else {
        return;
    };

    let Some(duration) = extract_jest_duration_ms(entry) else {
        return;
    };

    let norm = normalizer.normalize(name);
    add_duration(durations_ms, norm, duration);
}

fn extract_jest_duration_ms(entry: &serde_json::Value) -> Option<f64> {
    if let Some(duration) = entry
        .get("duration")
        .and_then(|v| v.as_f64())
        .filter(|d| d.is_finite() && *d >= 0.0)
    {
        return Some(duration);
    }

    if let Some(perf) = entry.get("perfStats") {
        if let Some(runtime) = perf
            .get("runtime")
            .and_then(|v| v.as_f64())
            .filter(|d| d.is_finite() && *d >= 0.0)
        {
            return Some(runtime);
        }

        if let (Some(start), Some(end)) = (
            perf.get("start").and_then(|v| v.as_f64()),
            perf.get("end").and_then(|v| v.as_f64()),
        ) {
            let diff = end - start;
            if diff.is_finite() && diff >= 0.0 {
                return Some(diff);
            }
        }
    }

    if let (Some(start), Some(end)) = (
        entry.get("startTime").and_then(|v| v.as_f64()),
        entry.get("endTime").and_then(|v| v.as_f64()),
    ) {
        let diff = end - start;
        if diff.is_finite() && diff >= 0.0 {
            return Some(diff);
        }
    }

    if let Some(assertions) = entry.get("assertionResults").and_then(|v| v.as_array()) {
        let mut total = 0.0_f64;
        let mut found_any = false;
        for assertion in assertions {
            if let Some(ms) = assertion
                .get("duration")
                .and_then(|v| v.as_f64())
                .filter(|d| d.is_finite() && *d >= 0.0)
            {
                total += ms;
                found_any = true;
            }
        }
        if found_any {
            return Some(total);
        }
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum XmlTagKind {
    Open,
    SelfClosing,
    Close,
}

#[derive(Debug)]
struct XmlTag {
    name: String,
    kind: XmlTagKind,
    attrs: HashMap<String, String>,
}

struct SuiteFrame {
    explicit_file: Option<PathBuf>,
    fallback_path: Option<PathBuf>,
    suite_time_ms: Option<f64>,
    testcase_times_by_file: HashMap<PathBuf, f64>,
    testcase_times_unattributed: f64,
    has_unattributed_testcase: bool,
    has_child_suites: bool,
}

fn parse_junit_xml(content: &str, normalizer: &PathNormalizer) -> Result<TimingData, String> {
    let tags = scan_xml_tags(content)?;

    let mut saw_junit_tag = false;
    let mut durations_ms: HashMap<PathBuf, f64> = HashMap::new();
    let mut suite_stack: Vec<SuiteFrame> = Vec::new();

    for tag in tags {
        let tag_lower = tag.name.to_ascii_lowercase();
        match tag_lower.as_str() {
            "testsuites" => {
                saw_junit_tag = true;
            }
            "testsuite" => {
                saw_junit_tag = true;
                match tag.kind {
                    XmlTagKind::Open | XmlTagKind::SelfClosing => {
                        if let Some(parent) = suite_stack.last_mut() {
                            parent.has_child_suites = true;
                        }

                        let explicit_file = tag
                            .attrs
                            .get("file")
                            .map(|s| normalizer.normalize(s))
                            .filter(|p| !p.as_os_str().is_empty());

                        let fallback_path = if explicit_file.is_none() {
                            tag.attrs
                                .get("classname")
                                .filter(|s| looks_like_file_path(s))
                                .or_else(|| {
                                    tag.attrs.get("name").filter(|s| looks_like_file_path(s))
                                })
                                .map(|s| normalizer.normalize(s))
                                .filter(|p| !p.as_os_str().is_empty())
                        } else {
                            None
                        };

                        let suite_time_ms = tag
                            .attrs
                            .get("time")
                            .and_then(|raw| parse_junit_time_ms(raw));

                        let frame = SuiteFrame {
                            explicit_file,
                            fallback_path,
                            suite_time_ms,
                            testcase_times_by_file: HashMap::new(),
                            testcase_times_unattributed: 0.0,
                            has_unattributed_testcase: false,
                            has_child_suites: false,
                        };

                        if tag.kind == XmlTagKind::SelfClosing {
                            finalize_suite_frame(frame, &mut durations_ms);
                        } else {
                            suite_stack.push(frame);
                        }
                    }
                    XmlTagKind::Close => {
                        if let Some(frame) = suite_stack.pop() {
                            finalize_suite_frame(frame, &mut durations_ms);
                        }
                    }
                }
            }
            "testcase" => {
                saw_junit_tag = true;
                if tag.kind == XmlTagKind::Close {
                    continue;
                }
                let Some(tc_ms) = tag
                    .attrs
                    .get("time")
                    .and_then(|raw| parse_junit_time_ms(raw))
                else {
                    continue;
                };

                let explicit_tc_file = tag
                    .attrs
                    .get("file")
                    .map(|s| normalizer.normalize(s))
                    .filter(|p| !p.as_os_str().is_empty());

                if let Some(frame) = suite_stack.last_mut() {
                    if let Some(tc_file) = explicit_tc_file {
                        add_duration(&mut frame.testcase_times_by_file, tc_file, tc_ms);
                    } else if frame.explicit_file.is_some() {
                        frame.testcase_times_unattributed += tc_ms;
                        frame.has_unattributed_testcase = true;
                    } else if let Some(candidate) = pick_testcase_fallback_path(
                        &tag.attrs,
                        normalizer,
                        frame.fallback_path.is_some(),
                    ) {
                        add_duration(&mut frame.testcase_times_by_file, candidate, tc_ms);
                    } else if frame.fallback_path.is_some() {
                        frame.testcase_times_unattributed += tc_ms;
                        frame.has_unattributed_testcase = true;
                    }
                } else {
                    let target = explicit_tc_file
                        .or_else(|| pick_testcase_fallback_path(&tag.attrs, normalizer, false));
                    if let Some(path) = target {
                        add_duration(&mut durations_ms, path, tc_ms);
                    }
                }
            }
            _ => {}
        }
    }

    while let Some(frame) = suite_stack.pop() {
        finalize_suite_frame(frame, &mut durations_ms);
    }

    if !saw_junit_tag {
        return Err(
            "Invalid JUnit XML: no <testsuites>, <testsuite>, or <testcase> elements found"
                .to_string(),
        );
    }

    Ok(TimingData { durations_ms })
}

fn finalize_suite_frame(frame: SuiteFrame, durations_ms: &mut HashMap<PathBuf, f64>) {
    let suite_path = frame.explicit_file.or(frame.fallback_path);

    for (tc_path, tc_ms) in &frame.testcase_times_by_file {
        if suite_path.as_ref() == Some(tc_path)
            && frame.suite_time_ms.is_some()
            && !frame.has_child_suites
        {
            continue;
        }
        add_duration(durations_ms, tc_path.clone(), *tc_ms);
    }

    if let Some(sp) = suite_path {
        if let Some(st_ms) = frame.suite_time_ms
            && !frame.has_child_suites
        {
            add_duration(durations_ms, sp, st_ms);
        } else if frame.has_unattributed_testcase {
            add_duration(durations_ms, sp, frame.testcase_times_unattributed);
        } else if let Some(st_ms) = frame.suite_time_ms
            && frame.testcase_times_by_file.is_empty()
        {
            add_duration(durations_ms, sp, st_ms);
        }
    }
}

fn pick_testcase_fallback_path(
    attrs: &HashMap<String, String>,
    normalizer: &PathNormalizer,
    suite_has_fallback_path: bool,
) -> Option<PathBuf> {
    let classname = attrs
        .get("classname")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let name = attrs
        .get("name")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(cn) = classname
        && looks_like_file_path(cn)
    {
        let p = normalizer.normalize(cn);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }

    if let Some(n) = name
        && looks_like_file_path(n)
    {
        let p = normalizer.normalize(n);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }

    // If the enclosing suite already provided a file-like path, let non-path
    // testcase classnames/names attribute to that suite instead of shadowing it.
    if suite_has_fallback_path {
        return None;
    }

    classname
        .or(name)
        .map(|s| normalizer.normalize(s))
        .filter(|p| !p.as_os_str().is_empty())
}

fn looks_like_file_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    [
        ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".vue", ".svelte", ".astro",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn parse_junit_time_ms(raw: &str) -> Option<f64> {
    let secs = raw.trim().parse::<f64>().ok()?;
    if secs.is_finite() && secs >= 0.0 {
        Some(secs * 1000.0)
    } else {
        None
    }
}

fn scan_xml_tags(content: &str) -> Result<Vec<XmlTag>, String> {
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut tags = Vec::new();

    while pos < len {
        let Some(rel_lt) = bytes[pos..].iter().position(|&b| b == b'<') else {
            break;
        };
        pos += rel_lt;

        if content[pos..].starts_with("<!--") {
            let search_start = pos + 4;
            let Some(rel_end) = content[search_start..].find("-->") else {
                return Err("Unterminated XML comment".to_string());
            };
            pos = search_start + rel_end + 3;
            continue;
        }

        if content[pos..].starts_with("<![CDATA[") {
            let search_start = pos + 9;
            let Some(rel_end) = content[search_start..].find("]]>") else {
                return Err("Unterminated XML CDATA section".to_string());
            };
            pos = search_start + rel_end + 3;
            continue;
        }

        if content[pos..].starts_with("<?") {
            let search_start = pos + 2;
            let Some(rel_end) = content[search_start..].find("?>") else {
                return Err("Unterminated XML processing instruction".to_string());
            };
            pos = search_start + rel_end + 2;
            continue;
        }

        if content[pos..].starts_with("<!") {
            pos += 2;
            let mut in_quote: Option<u8> = None;
            let mut closed = false;
            while pos < len {
                let b = bytes[pos];
                pos += 1;
                if let Some(q) = in_quote {
                    if b == q {
                        in_quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    in_quote = Some(b);
                } else if b == b'>' {
                    closed = true;
                    break;
                }
            }
            if !closed {
                return Err("Unterminated XML declaration".to_string());
            }
            continue;
        }

        if pos + 1 < len && bytes[pos + 1] == b'/' {
            pos += 2;
            skip_ascii_ws(bytes, &mut pos);
            let name_start = pos;
            while pos < len && !bytes[pos].is_ascii_whitespace() && bytes[pos] != b'>' {
                pos += 1;
            }
            let name = content[name_start..pos].to_string();
            let Some(rel_gt) = bytes[pos..].iter().position(|&b| b == b'>') else {
                return Err("Unterminated XML closing tag".to_string());
            };
            pos += rel_gt + 1;
            if !name.is_empty() {
                tags.push(XmlTag {
                    name,
                    kind: XmlTagKind::Close,
                    attrs: HashMap::new(),
                });
            }
            continue;
        }

        // Opening or self-closing tag.
        pos += 1;
        skip_ascii_ws(bytes, &mut pos);
        let name_start = pos;
        while pos < len
            && !bytes[pos].is_ascii_whitespace()
            && bytes[pos] != b'/'
            && bytes[pos] != b'>'
        {
            pos += 1;
        }
        if name_start == pos {
            return Err("Invalid XML tag: missing tag name".to_string());
        }
        let name = content[name_start..pos].to_string();
        let mut attrs = HashMap::new();
        let kind;

        loop {
            skip_ascii_ws(bytes, &mut pos);
            if pos >= len {
                return Err(format!("Unterminated XML tag '<{name}>'"));
            }
            if bytes[pos] == b'>' {
                pos += 1;
                kind = XmlTagKind::Open;
                break;
            }
            if bytes[pos] == b'/' {
                pos += 1;
                skip_ascii_ws(bytes, &mut pos);
                if pos < len && bytes[pos] == b'>' {
                    pos += 1;
                    kind = XmlTagKind::SelfClosing;
                    break;
                }
                return Err(format!("Expected '>' after '/' in XML tag '<{name}>'"));
            }

            let attr_start = pos;
            while pos < len
                && !bytes[pos].is_ascii_whitespace()
                && bytes[pos] != b'='
                && bytes[pos] != b'/'
                && bytes[pos] != b'>'
            {
                pos += 1;
            }
            if attr_start == pos {
                return Err(format!("Malformed attribute in XML tag '<{name}>'"));
            }
            let attr_name = content[attr_start..pos].to_ascii_lowercase();

            skip_ascii_ws(bytes, &mut pos);
            if pos < len && bytes[pos] == b'=' {
                pos += 1;
                skip_ascii_ws(bytes, &mut pos);
                if pos >= len {
                    return Err(format!(
                        "Unterminated attribute value in XML tag '<{name}>'"
                    ));
                }
                let raw_val = if bytes[pos] == b'"' || bytes[pos] == b'\'' {
                    let quote = bytes[pos];
                    pos += 1;
                    let val_start = pos;
                    let Some(rel_end) = bytes[pos..].iter().position(|&b| b == quote) else {
                        return Err(format!(
                            "Unterminated quoted attribute value in XML tag '<{name}>'"
                        ));
                    };
                    let val_end = pos + rel_end;
                    pos = val_end + 1;
                    &content[val_start..val_end]
                } else {
                    let val_start = pos;
                    while pos < len
                        && !bytes[pos].is_ascii_whitespace()
                        && bytes[pos] != b'/'
                        && bytes[pos] != b'>'
                    {
                        pos += 1;
                    }
                    &content[val_start..pos]
                };
                attrs.insert(attr_name, unescape_xml_entities(raw_val));
            } else {
                attrs.insert(attr_name, String::new());
            }
        }

        tags.push(XmlTag { name, kind, attrs });
    }

    Ok(tags)
}

fn skip_ascii_ws(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
}

fn unescape_xml_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }

    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;

    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];
        if let Some(semi_idx) = after_amp.find(';') {
            let entity = &after_amp[..semi_idx];
            let decoded = if let Some(hex) = entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
            {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = entity.strip_prefix('#') {
                dec.parse::<u32>().ok().and_then(char::from_u32)
            } else {
                match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ => None,
                }
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after_amp[semi_idx + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }

    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashSet;
    use tempfile::TempDir;

    #[test]
    fn test_order_from_str_and_default() {
        assert_eq!(TestOrder::default(), TestOrder::Alpha);
        assert_eq!("alpha".parse::<TestOrder>().unwrap(), TestOrder::Alpha);
        assert_eq!("ALPHA".parse::<TestOrder>().unwrap(), TestOrder::Alpha);
        assert_eq!(
            " distance ".parse::<TestOrder>().unwrap(),
            TestOrder::Distance
        );
        assert!("invalid".parse::<TestOrder>().is_err());
    }

    #[test]
    fn test_shard_spec_from_str_valid_and_invalid() {
        assert_eq!(
            "1/4".parse::<ShardSpec>().unwrap(),
            ShardSpec { index: 1, total: 4 }
        );
        assert_eq!(
            "4/4".parse::<ShardSpec>().unwrap(),
            ShardSpec { index: 4, total: 4 }
        );
        assert_eq!(
            "1/1".parse::<ShardSpec>().unwrap(),
            ShardSpec { index: 1, total: 1 }
        );
        assert_eq!(
            " 2 / 3 ".parse::<ShardSpec>().unwrap(),
            ShardSpec { index: 2, total: 3 }
        );

        let err_zero_idx = "0/4".parse::<ShardSpec>().unwrap_err();
        assert!(
            err_zero_idx.contains("Shard index must be between 1 and total"),
            "unexpected error: {err_zero_idx}"
        );

        let err_gt_total = "5/4".parse::<ShardSpec>().unwrap_err();
        assert!(
            err_gt_total.contains("Shard index must be between 1 and total"),
            "unexpected error: {err_gt_total}"
        );

        let err_zero_total = "1/0".parse::<ShardSpec>().unwrap_err();
        assert!(
            err_zero_total.contains("Shard total must be >= 1"),
            "unexpected error: {err_zero_total}"
        );

        let err_both_zero = "0/0".parse::<ShardSpec>().unwrap_err();
        assert!(
            err_both_zero.contains("Shard total must be >= 1"),
            "unexpected error: {err_both_zero}"
        );

        for bad in ["abc", "1", "1/2/3", "-1/4", "1/abc", ""] {
            let err = bad.parse::<ShardSpec>().unwrap_err();
            assert!(
                err.contains("Invalid shard format") && err.contains("expected K/N"),
                "unexpected error for '{bad}': {err}"
            );
        }
    }

    #[test]
    fn test_order_tests_alpha_vs_distance() {
        let tests = vec![
            PathBuf::from("src/z.test.ts"),
            PathBuf::from("src/m.test.ts"),
            PathBuf::from("src/a.test.ts"),
            PathBuf::from("src/b.test.ts"),
            PathBuf::from("src/u.test.ts"),
        ];

        let mut distances = HashMap::new();
        distances.insert(PathBuf::from("src/z.test.ts"), 0);
        distances.insert(PathBuf::from("src/b.test.ts"), 1);
        distances.insert(PathBuf::from("src/a.test.ts"), 1);
        distances.insert(PathBuf::from("src/m.test.ts"), 3);
        // src/u.test.ts intentionally absent -> usize::MAX

        let alpha = order_tests(&tests, &distances, TestOrder::Alpha);
        assert_eq!(
            alpha,
            vec![
                PathBuf::from("src/a.test.ts"),
                PathBuf::from("src/b.test.ts"),
                PathBuf::from("src/m.test.ts"),
                PathBuf::from("src/u.test.ts"),
                PathBuf::from("src/z.test.ts"),
            ]
        );

        let by_dist = order_tests(&tests, &distances, TestOrder::Distance);
        assert_eq!(
            by_dist,
            vec![
                PathBuf::from("src/z.test.ts"),
                PathBuf::from("src/a.test.ts"),
                PathBuf::from("src/b.test.ts"),
                PathBuf::from("src/m.test.ts"),
                PathBuf::from("src/u.test.ts"),
            ]
        );
    }

    #[test]
    fn test_jest_json_timing_parsing() {
        let root = Path::new("/workspace/repo");
        let jest_json = r#"{
            "testResults": [
                {
                    "name": "/workspace/repo/src/a.test.ts",
                    "startTime": 100,
                    "endTime": 450
                },
                {
                    "name": "/workspace/repo/src/b.test.ts",
                    "perfStats": { "start": 10, "end": 260, "runtime": 250 }
                },
                {
                    "name": "./src/c.test.ts",
                    "duration": 120.5
                },
                {
                    "name": "/workspace/repo/src/d.test.ts",
                    "assertionResults": [
                        { "title": "t1", "duration": 30 },
                        { "title": "t2", "duration": 45 }
                    ]
                }
            ]
        }"#;

        let timings = TimingData::from_str_auto(jest_json, root).unwrap();
        assert_eq!(timings.len(), 4);
        assert!(!timings.is_empty());
        assert_eq!(timings.duration_ms(Path::new("src/a.test.ts")), Some(350.0));
        assert_eq!(timings.duration_ms(Path::new("src/b.test.ts")), Some(250.0));
        assert_eq!(timings.duration_ms(Path::new("src/c.test.ts")), Some(120.5));
        assert_eq!(timings.duration_ms(Path::new("src/d.test.ts")), Some(75.0));
        assert_eq!(timings.duration_ms(Path::new("src/missing.test.ts")), None);

        let expected_avg = (350.0 + 250.0 + 120.5 + 75.0) / 4.0;
        assert!((timings.average_ms() - expected_avg).abs() < 1e-9);
    }

    #[test]
    fn test_junit_xml_timing_parsing() {
        let root = Path::new("/workspace/repo");
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <!-- <testcase file="/workspace/repo/src/ignored.test.ts" time="99.0"/> -->
        <testsuites>
            <testsuite name="suite-a" file="/workspace/repo/src/a.test.ts" time="1.25">
                <testcase classname="suite-a" name="test 1" time="0.5"/>
                <testcase classname="suite-a" name="test 2" time="0.6"/>
            </testsuite>
            <testsuite name="suite-b" file="/workspace/repo/src/b.test.ts">
                <testcase classname="suite-b" name="test 1" time="0.25"/>
                <testcase classname="suite-b" name="test 2" time="0.75"/>
            </testsuite>
            <testsuite name="jest tests" time="2.0">
                <testcase file="/workspace/repo/src/c.test.ts" name="c1" time="0.3"/>
                <testcase file="/workspace/repo/src/c.test.ts" name="c2" time="0.2"/>
                <testcase file="/workspace/repo/src/d.test.ts" name="d1" time="0.4">
                    <failure><![CDATA[<testcase file="src/fake.test.ts" time="5.0"/>]]></failure>
                </testcase>
            </testsuite>
            <testsuite name="src/vitest.test.ts" time="0.85">
                <testcase classname="src/vitest.test.ts" name="works" time="0.4"/>
            </testsuite>
        </testsuites>"#;

        let timings = TimingData::from_str_auto(xml, root).unwrap();
        assert_eq!(timings.len(), 5);
        assert!((timings.duration_ms(Path::new("src/a.test.ts")).unwrap() - 1250.0).abs() < 1e-6);
        assert!((timings.duration_ms(Path::new("src/b.test.ts")).unwrap() - 1000.0).abs() < 1e-6);
        assert!((timings.duration_ms(Path::new("src/c.test.ts")).unwrap() - 500.0).abs() < 1e-6);
        assert!((timings.duration_ms(Path::new("src/d.test.ts")).unwrap() - 400.0).abs() < 1e-6);
        assert!(
            (timings
                .duration_ms(Path::new("src/vitest.test.ts"))
                .unwrap()
                - 850.0)
                .abs()
                < 1e-6
        );
        assert_eq!(timings.duration_ms(Path::new("src/ignored.test.ts")), None);
        assert_eq!(timings.duration_ms(Path::new("src/fake.test.ts")), None);
    }

    #[test]
    fn test_timing_from_file_and_empty_average() {
        let empty = TimingData::default();
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.average_ms(), 1000.0);

        let dir = TempDir::new().unwrap();
        let file = dir.path().join("timings.json");
        let test_abs = dir.path().join("src/sample.test.ts");
        let payload = serde_json::json!({
            "testResults": [
                { "name": test_abs.to_string_lossy(), "startTime": 1000, "endTime": 1420 }
            ]
        });
        std::fs::write(&file, payload.to_string()).unwrap();

        let timings = TimingData::from_file(&file, dir.path()).unwrap();
        assert_eq!(timings.len(), 1);
        assert_eq!(
            timings.duration_ms(Path::new("src/sample.test.ts")),
            Some(420.0)
        );
    }

    #[test]
    fn test_lpt_sharding_balance_and_order_preservation() {
        // Case 1: [100, 90, 50, 40, 20] across 2 shards -> LPT yields loads [160, 140] (near-equal)
        let tests = vec![
            PathBuf::from("t_20.test.ts"),
            PathBuf::from("t_100.test.ts"),
            PathBuf::from("t_40.test.ts"),
            PathBuf::from("t_90.test.ts"),
            PathBuf::from("t_50.test.ts"),
        ];
        let mut timings = TimingData::default();
        timings.insert(PathBuf::from("t_100.test.ts"), 100.0);
        timings.insert(PathBuf::from("t_90.test.ts"), 90.0);
        timings.insert(PathBuf::from("t_50.test.ts"), 50.0);
        timings.insert(PathBuf::from("t_40.test.ts"), 40.0);
        timings.insert(PathBuf::from("t_20.test.ts"), 20.0);

        let s1 = shard_tests(&tests, ShardSpec { index: 1, total: 2 }, Some(&timings));
        let s2 = shard_tests(&tests, ShardSpec { index: 2, total: 2 }, Some(&timings));

        let load1: f64 = s1.iter().map(|p| timings.duration_ms(p).unwrap()).sum();
        let load2: f64 = s2.iter().map(|p| timings.duration_ms(p).unwrap()).sum();
        assert_eq!(load1, 160.0);
        assert_eq!(load2, 140.0);
        assert!((load1 - load2).abs() <= 20.0);

        // Input order is preserved inside each shard.
        assert_eq!(
            s1,
            vec![
                PathBuf::from("t_20.test.ts"),
                PathBuf::from("t_100.test.ts"),
                PathBuf::from("t_40.test.ts"),
            ]
        );
        assert_eq!(
            s2,
            vec![PathBuf::from("t_90.test.ts"), PathBuf::from("t_50.test.ts"),]
        );

        // Case 2: [100, 90, 60, 50] across 2 shards -> exact [150, 150]
        let tests_even = vec![
            PathBuf::from("e_100.test.ts"),
            PathBuf::from("e_90.test.ts"),
            PathBuf::from("e_60.test.ts"),
            PathBuf::from("e_50.test.ts"),
        ];
        let mut timings_even = TimingData::default();
        timings_even.insert(PathBuf::from("e_100.test.ts"), 100.0);
        timings_even.insert(PathBuf::from("e_90.test.ts"), 90.0);
        timings_even.insert(PathBuf::from("e_60.test.ts"), 60.0);
        timings_even.insert(PathBuf::from("e_50.test.ts"), 50.0);

        let e1 = shard_tests(
            &tests_even,
            ShardSpec { index: 1, total: 2 },
            Some(&timings_even),
        );
        let e2 = shard_tests(
            &tests_even,
            ShardSpec { index: 2, total: 2 },
            Some(&timings_even),
        );
        let eload1: f64 = e1
            .iter()
            .map(|p| timings_even.duration_ms(p).unwrap())
            .sum();
        let eload2: f64 = e2
            .iter()
            .map(|p| timings_even.duration_ms(p).unwrap())
            .sum();
        assert_eq!(eload1, 150.0);
        assert_eq!(eload2, 150.0);
    }

    #[test]
    fn test_round_robin_sharding_without_timings() {
        let tests: Vec<PathBuf> = (0..7)
            .map(|i| PathBuf::from(format!("src/t{i}.test.ts")))
            .collect();

        let s1 = shard_tests(&tests, ShardSpec { index: 1, total: 3 }, None);
        let s2 = shard_tests(&tests, ShardSpec { index: 2, total: 3 }, None);
        let s3 = shard_tests(&tests, ShardSpec { index: 3, total: 3 }, None);

        assert_eq!(
            s1,
            vec![
                PathBuf::from("src/t0.test.ts"),
                PathBuf::from("src/t3.test.ts"),
                PathBuf::from("src/t6.test.ts"),
            ]
        );
        assert_eq!(
            s2,
            vec![
                PathBuf::from("src/t1.test.ts"),
                PathBuf::from("src/t4.test.ts"),
            ]
        );
        assert_eq!(
            s3,
            vec![
                PathBuf::from("src/t2.test.ts"),
                PathBuf::from("src/t5.test.ts"),
            ]
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]

        #[test]
        fn prop_shards_disjoint_union_without_timings(
            count in 0usize..40,
            total in 1usize..=10,
        ) {
            let tests: Vec<PathBuf> = (0..count)
                .map(|i| PathBuf::from(format!("src/test_{i:02}.test.ts")))
                .collect();
            let pos_map: HashMap<&PathBuf, usize> = tests
                .iter()
                .enumerate()
                .map(|(i, p)| (p, i))
                .collect();

            let mut union = Vec::new();
            let mut seen = HashSet::new();
            for index in 1..=total {
                let shard = shard_tests(&tests, ShardSpec { index, total }, None);
                // Relative input order is preserved within each shard.
                let positions: Vec<usize> = shard.iter().map(|p| pos_map[p]).collect();
                prop_assert!(positions.windows(2).all(|w| w[0] < w[1]));

                for path in shard {
                    prop_assert!(seen.insert(path.clone()), "duplicate path across shards");
                    union.push(path);
                }
            }

            prop_assert_eq!(union.len(), tests.len());
            let expected: HashSet<PathBuf> = tests.into_iter().collect();
            prop_assert_eq!(seen, expected);
        }

        #[test]
        fn prop_shards_disjoint_union_with_timings(
            durations in prop::collection::vec(prop::option::of(0u32..50_000), 0..40),
            total in 1usize..=10,
        ) {
            let tests: Vec<PathBuf> = (0..durations.len())
                .map(|i| PathBuf::from(format!("src/test_{i:02}.test.ts")))
                .collect();
            let mut timings = TimingData::default();
            for (path, maybe_ms) in tests.iter().zip(durations.iter()) {
                if let Some(ms) = maybe_ms {
                    timings.insert(path.clone(), f64::from(*ms));
                }
            }

            let pos_map: HashMap<&PathBuf, usize> = tests
                .iter()
                .enumerate()
                .map(|(i, p)| (p, i))
                .collect();

            let mut union = Vec::new();
            let mut seen = HashSet::new();
            for index in 1..=total {
                let shard = shard_tests(&tests, ShardSpec { index, total }, Some(&timings));
                // Relative input order is preserved within each shard.
                let positions: Vec<usize> = shard.iter().map(|p| pos_map[p]).collect();
                prop_assert!(positions.windows(2).all(|w| w[0] < w[1]));

                for path in shard {
                    prop_assert!(seen.insert(path.clone()), "duplicate path across shards");
                    union.push(path);
                }
            }

            prop_assert_eq!(union.len(), tests.len());
            let expected: HashSet<PathBuf> = tests.into_iter().collect();
            prop_assert_eq!(seen, expected);
        }
    }
}
