use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use thiserror::Error;

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum GitError {
    #[error("Not a git repository")]
    NotARepo,
    #[error("Git command failed: {0}")]
    CommandFailed(String),
    #[error("Invalid base reference: {0}")]
    InvalidRef(String),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChangeSet {
    pub modified: Vec<PathBuf>,
    pub added: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
    pub renamed: Vec<(PathBuf, PathBuf)>,
}

impl ChangeSet {
    pub fn all_changed(&self) -> Vec<PathBuf> {
        let mut result = Vec::new();
        let mut seen = HashSet::new();

        for path in self.modified.iter().chain(self.added.iter()) {
            if seen.insert(path.clone()) {
                result.push(path.clone());
            }
        }

        for (old, new) in &self.renamed {
            if seen.insert(new.clone()) {
                result.push(new.clone());
            }
            if seen.insert(old.clone()) {
                result.push(old.clone());
            }
        }

        result
    }

    pub fn all_deleted_or_renamed_old(&self) -> Vec<PathBuf> {
        let mut result = Vec::new();
        let mut seen = HashSet::new();

        for path in &self.deleted {
            if seen.insert(path.clone()) {
                result.push(path.clone());
            }
        }

        for (old, _) in &self.renamed {
            if seen.insert(old.clone()) {
                result.push(old.clone());
            }
        }

        result
    }

    pub fn is_empty(&self) -> bool {
        self.modified.is_empty()
            && self.added.is_empty()
            && self.deleted.is_empty()
            && self.renamed.is_empty()
    }

    pub fn from_files(root: &Path, files: Vec<PathBuf>) -> Self {
        let mut modified = Vec::new();
        let mut seen = HashSet::new();

        for file in files {
            let normalized = normalize_file_to_root(root, file);
            if !normalized.as_os_str().is_empty() && seen.insert(normalized.clone()) {
                modified.push(normalized);
            }
        }

        Self {
            modified,
            ..Default::default()
        }
    }
}

pub struct GitChangeDetector {
    project_root: PathBuf,
    git_root: PathBuf,
    subdir_prefix: PathBuf,
}

impl GitChangeDetector {
    pub fn new(project_root: PathBuf) -> Result<Self, GitError> {
        let canonical_project_root = std::fs::canonicalize(&project_root).map_err(|e| {
            GitError::CommandFailed(format!("Failed to canonicalize project root: {e}"))
        })?;

        let output = Command::new("git")
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(&canonical_project_root)
            .output()
            .map_err(|e| GitError::CommandFailed(e.to_string()))?;

        if !output.status.success() {
            return Err(GitError::NotARepo);
        }

        let git_root_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if git_root_str.is_empty() {
            return Err(GitError::NotARepo);
        }

        let git_root =
            std::fs::canonicalize(&git_root_str).unwrap_or_else(|_| PathBuf::from(&git_root_str));

        let subdir_prefix = canonical_project_root
            .strip_prefix(&git_root)
            .map(Path::to_path_buf)
            .unwrap_or_default();

        Ok(Self {
            project_root: canonical_project_root,
            git_root,
            subdir_prefix,
        })
    }

    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    pub fn git_root(&self) -> &Path {
        &self.git_root
    }

    pub fn get_default_base(&self, config_default: Option<&str>) -> String {
        if let Some(cfg_ref) = config_default.map(str::trim).filter(|s| !s.is_empty())
            && self.ref_exists(cfg_ref)
        {
            return cfg_ref.to_string();
        }

        for candidate in ["origin/main", "main", "origin/master", "master"] {
            if self.ref_exists(candidate) {
                return candidate.to_string();
            }
        }

        if let Ok(output) = Command::new("git")
            .args(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
            .current_dir(&self.git_root)
            .output()
            && output.status.success()
        {
            let resolved = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !resolved.is_empty() && self.ref_exists(&resolved) {
                return resolved;
            }
        }

        if self.ref_exists("refs/remotes/origin/HEAD") {
            return "refs/remotes/origin/HEAD".to_string();
        }

        "main".to_string()
    }

    pub fn merge_base_checked(&self, base_ref: &str) -> Result<(String, bool), GitError> {
        if !self.ref_exists(base_ref) {
            return Err(GitError::InvalidRef(base_ref.to_string()));
        }

        let output = Command::new("git")
            .args(["merge-base", base_ref, "HEAD"])
            .current_dir(&self.git_root)
            .output()
            .map_err(|e| GitError::CommandFailed(e.to_string()))?;

        if output.status.success() {
            let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !sha.is_empty() {
                return Ok((sha, false));
            }
        }

        // Shallow clones or unrelated histories may lack a merge base; fall back to base_ref.
        eprintln!(
            "Warning: could not find merge-base between '{base_ref}' and HEAD (shallow clone or unrelated history); diffing directly against '{base_ref}' may include unrelated commits. In CI, use fetch-depth: 0 or `git fetch --unshallow`."
        );
        Ok((base_ref.to_string(), true))
    }

    pub fn merge_base(&self, base_ref: &str) -> Result<String, GitError> {
        self.merge_base_checked(base_ref).map(|(r, _)| r)
    }

    pub fn detect_changes(&self, base_ref: &str) -> Result<ChangeSet, GitError> {
        self.detect_changes_with_options(base_ref, true)
    }

    pub fn detect_changes_with_options(
        &self,
        base_ref: &str,
        include_untracked: bool,
    ) -> Result<ChangeSet, GitError> {
        let merge_base = self.merge_base(base_ref)?;

        let output = Command::new("git")
            .args(["diff", "-z", "--name-status", &merge_base])
            .current_dir(&self.git_root)
            .output()
            .map_err(|e| GitError::CommandFailed(e.to_string()))?;

        if !output.status.success() {
            return Err(GitError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }

        let mut changeset = self.parse_diff_output(&output.stdout)?;

        if include_untracked {
            let untracked = Command::new("git")
                // Never report scopetest's own cache directory as a change, even in
                // repositories that do not gitignore it.
                .args([
                    "ls-files",
                    "-z",
                    "--others",
                    "--exclude-standard",
                    "--exclude=.scopetest/",
                ])
                .current_dir(&self.project_root)
                .output()
                .map_err(|e| GitError::CommandFailed(e.to_string()))?;

            if !untracked.status.success() {
                return Err(GitError::CommandFailed(
                    String::from_utf8_lossy(&untracked.stderr).to_string(),
                ));
            }

            let mut existing_added: HashSet<PathBuf> = changeset.added.iter().cloned().collect();
            for entry in untracked
                .stdout
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
            {
                let entry_str = String::from_utf8_lossy(entry);
                let rel = normalize_rel_path(Path::new(entry_str.as_ref()));
                if !rel.as_os_str().is_empty() && existing_added.insert(rel.clone()) {
                    changeset.added.push(rel);
                }
            }
        }

        Ok(changeset)
    }

    pub fn detect_changes_since(&self, since_ref: &str) -> Result<ChangeSet, GitError> {
        if !self.ref_exists(since_ref) {
            return Err(GitError::InvalidRef(since_ref.to_string()));
        }

        let range = format!("{since_ref}..HEAD");
        let output = Command::new("git")
            .args(["diff", "-z", "--name-status", &range])
            .current_dir(&self.git_root)
            .output()
            .map_err(|e| GitError::CommandFailed(e.to_string()))?;

        if !output.status.success() {
            return Err(GitError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }

        self.parse_diff_output(&output.stdout)
    }

    pub fn detect_changes_staged(&self) -> Result<ChangeSet, GitError> {
        let output = Command::new("git")
            .args(["diff", "-z", "--cached", "--name-status"])
            .current_dir(&self.git_root)
            .output()
            .map_err(|e| GitError::CommandFailed(e.to_string()))?;

        if !output.status.success() {
            return Err(GitError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }

        self.parse_diff_output(&output.stdout)
    }

    pub fn get_file_at_ref(&self, git_ref: &str, project_rel_path: &Path) -> Option<String> {
        let rel = if project_rel_path.is_absolute() {
            normalize_file_to_root(&self.project_root, project_rel_path.to_path_buf())
        } else {
            normalize_rel_path(project_rel_path)
        };

        if rel.as_os_str().is_empty() || rel.is_absolute() {
            return None;
        }

        let mut parts: Vec<String> = Vec::new();
        for comp in self.subdir_prefix.components() {
            if let Component::Normal(s) = comp {
                parts.push(s.to_string_lossy().into_owned());
            }
        }
        for comp in rel.components() {
            if let Component::Normal(s) = comp {
                parts.push(s.to_string_lossy().into_owned());
            }
        }

        if parts.is_empty() {
            return None;
        }

        let git_rel_path = parts.join("/");
        let spec = format!("{git_ref}:{git_rel_path}");

        let output = Command::new("git")
            .args(["show", &spec])
            .current_dir(&self.git_root)
            .output()
            .ok()?;

        if output.status.success() {
            Some(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            None
        }
    }

    fn ref_exists(&self, git_ref: &str) -> bool {
        Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", git_ref])
            .current_dir(&self.git_root)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn translate_git_path(&self, git_rel_str: &str) -> Option<PathBuf> {
        let git_path = Path::new(git_rel_str);
        let rel = if self.subdir_prefix.as_os_str().is_empty() {
            normalize_rel_path(git_path)
        } else {
            let stripped = git_path.strip_prefix(&self.subdir_prefix).ok()?;
            normalize_rel_path(stripped)
        };

        if rel.as_os_str().is_empty() {
            None
        } else {
            Some(rel)
        }
    }

    fn parse_diff_output(&self, output: &[u8]) -> Result<ChangeSet, GitError> {
        let mut changeset = ChangeSet::default();
        let trimmed = output.strip_suffix(b"\0").unwrap_or(output);
        if trimmed.is_empty() {
            return Ok(changeset);
        }

        let tokens: Vec<String> = trimmed
            .split(|&b| b == 0)
            .map(|slice| String::from_utf8_lossy(slice).into_owned())
            .collect();

        let mut i = 0;
        while i < tokens.len() {
            let status = &tokens[i];
            if status.is_empty() {
                i += 1;
                continue;
            }

            match status.chars().next() {
                Some('M' | 'T' | 'U') => {
                    if let Some(path_str) = tokens.get(i + 1)
                        && let Some(rel) = self.translate_git_path(path_str)
                    {
                        changeset.modified.push(rel);
                    }
                    i += 2;
                }
                Some('A') => {
                    if let Some(path_str) = tokens.get(i + 1)
                        && let Some(rel) = self.translate_git_path(path_str)
                    {
                        changeset.added.push(rel);
                    }
                    i += 2;
                }
                Some('D') => {
                    if let Some(path_str) = tokens.get(i + 1)
                        && let Some(rel) = self.translate_git_path(path_str)
                    {
                        changeset.deleted.push(rel);
                    }
                    i += 2;
                }
                Some('R') => {
                    if let (Some(old_str), Some(new_str)) = (tokens.get(i + 1), tokens.get(i + 2)) {
                        match (
                            self.translate_git_path(old_str),
                            self.translate_git_path(new_str),
                        ) {
                            (Some(old_rel), Some(new_rel)) => {
                                changeset.renamed.push((old_rel, new_rel));
                            }
                            (Some(old_rel), None) => {
                                changeset.deleted.push(old_rel);
                            }
                            (None, Some(new_rel)) => {
                                changeset.added.push(new_rel);
                            }
                            (None, None) => {}
                        }
                    }
                    i += 3;
                }
                Some('C') => {
                    if let Some(new_str) = tokens.get(i + 2)
                        && let Some(rel) = self.translate_git_path(new_str)
                    {
                        changeset.added.push(rel);
                    }
                    i += 3;
                }
                _ => {
                    i += 2;
                }
            }
        }

        Ok(changeset)
    }
}

fn normalize_rel_path(path: &Path) -> PathBuf {
    let mut parts: Vec<String> = Vec::new();

    for comp in path.components() {
        match comp {
            Component::Normal(os) => {
                let s = os.to_string_lossy();
                if !s.is_empty() {
                    parts.push(s.into_owned());
                }
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                parts.pop();
            }
        }
    }

    if parts.is_empty() {
        PathBuf::new()
    } else {
        PathBuf::from(parts.join("/"))
    }
}

fn clean_path(path: &Path) -> PathBuf {
    let mut prefix_or_root = PathBuf::new();
    let mut parts: Vec<String> = Vec::new();
    let mut is_absolute = false;

    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                prefix_or_root.push(p.as_os_str());
                is_absolute = true;
            }
            Component::RootDir => {
                prefix_or_root.push(comp.as_os_str());
                is_absolute = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if let Some(last) = parts.last() {
                    if last != ".." {
                        parts.pop();
                    } else if !is_absolute {
                        parts.push("..".to_string());
                    }
                } else if !is_absolute {
                    parts.push("..".to_string());
                }
            }
            Component::Normal(os) => {
                parts.push(os.to_string_lossy().into_owned());
            }
        }
    }

    if is_absolute {
        let mut out = prefix_or_root;
        for part in parts {
            out.push(part);
        }
        out
    } else if parts.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(parts.join("/"))
    }
}

fn canonicalize_best_effort(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Some(canon);
    }

    let parent = path.parent()?;
    let file_name = path.file_name()?;
    let canon_parent = std::fs::canonicalize(parent).ok()?;
    Some(canon_parent.join(file_name))
}

fn normalize_file_to_root(root: &Path, file: PathBuf) -> PathBuf {
    let clean_root = clean_path(root);
    let clean_file = clean_path(&file);

    if let Ok(rel) = clean_file.strip_prefix(&clean_root) {
        let norm = normalize_rel_path(rel);
        if !norm.as_os_str().is_empty() {
            return norm;
        }
    }

    if let Ok(canon_root) = std::fs::canonicalize(root) {
        if let Some(canon_file) = canonicalize_best_effort(&file)
            && let Ok(rel) = canon_file.strip_prefix(&canon_root)
        {
            let norm = normalize_rel_path(rel);
            if !norm.as_os_str().is_empty() {
                return norm;
            }
        }

        if clean_file.is_absolute()
            && let Ok(rel) = clean_file.strip_prefix(&canon_root)
        {
            let norm = normalize_rel_path(rel);
            if !norm.as_os_str().is_empty() {
                return norm;
            }
        }
    }

    if !clean_file.is_absolute() {
        let norm = normalize_rel_path(&clean_file);
        if !norm.as_os_str().is_empty() {
            return norm;
        }
    }

    clean_file
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn git_cmd(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("failed to run git");
        assert!(
            output.status.success(),
            "git {:?} failed in {}:\nstdout: {}\nstderr: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn init_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        git_cmd(dir.path(), &["init"]);
        git_cmd(dir.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git_cmd(dir.path(), &["config", "user.email", "test@example.com"]);
        git_cmd(dir.path(), &["config", "user.name", "Test User"]);
        git_cmd(dir.path(), &["config", "commit.gpgsign", "false"]);
        dir
    }

    #[test]
    fn test_parse_diff_output_nul_delimited() {
        let detector = GitChangeDetector {
            project_root: PathBuf::from("/repo"),
            git_root: PathBuf::from("/repo"),
            subdir_prefix: PathBuf::new(),
        };

        let output = b"M\0src/my file.ts\0\
            A\0src/caf\xc3\xa9.ts\0\
            D\0app/(auth)/[id]/old.ts\0\
            T\0src/symlink.ts\0\
            R092\0src/a old.ts\0src/b new.ts\0\
            C100\0src/template.ts\0src/copied.ts\0";

        let changeset = detector.parse_diff_output(output).unwrap();

        assert_eq!(
            changeset.modified,
            vec![
                PathBuf::from("src/my file.ts"),
                PathBuf::from("src/symlink.ts"),
            ]
        );
        assert_eq!(
            changeset.added,
            vec![PathBuf::from("src/café.ts"), PathBuf::from("src/copied.ts"),]
        );
        assert_eq!(
            changeset.deleted,
            vec![PathBuf::from("app/(auth)/[id]/old.ts")]
        );
        assert_eq!(
            changeset.renamed,
            vec![(PathBuf::from("src/a old.ts"), PathBuf::from("src/b new.ts"))]
        );
    }

    #[test]
    fn test_parse_diff_output_subdir_translation() {
        let detector = GitChangeDetector {
            project_root: PathBuf::from("/repo/packages/app"),
            git_root: PathBuf::from("/repo"),
            subdir_prefix: PathBuf::from("packages/app"),
        };

        let output = b"M\0packages/app/src/in.ts\0\
            M\0packages/app-extra/src/out.ts\0\
            A\0packages/other/src/out.ts\0\
            T\0packages/app/src/type.ts\0\
            C100\0packages/other/base.ts\0packages/app/src/copy_in.ts\0\
            R100\0packages/app/src/old.ts\0packages/app/src/new.ts\0\
            R100\0packages/other/moved.ts\0packages/app/src/moved_in.ts\0\
            R100\0packages/app/src/moved_out.ts\0packages/other/moved.ts\0";

        let changeset = detector.parse_diff_output(output).unwrap();

        assert_eq!(
            changeset.modified,
            vec![PathBuf::from("src/in.ts"), PathBuf::from("src/type.ts")]
        );
        assert_eq!(
            changeset.added,
            vec![
                PathBuf::from("src/copy_in.ts"),
                PathBuf::from("src/moved_in.ts"),
            ]
        );
        assert_eq!(changeset.deleted, vec![PathBuf::from("src/moved_out.ts")]);
        assert_eq!(
            changeset.renamed,
            vec![(PathBuf::from("src/old.ts"), PathBuf::from("src/new.ts"))]
        );
    }

    #[test]
    fn test_changeset_helpers_and_from_files() {
        let empty = ChangeSet::default();
        assert!(empty.is_empty());
        assert!(empty.all_changed().is_empty());
        assert!(empty.all_deleted_or_renamed_old().is_empty());

        let changes = ChangeSet {
            modified: vec![PathBuf::from("src/mod.ts")],
            added: vec![PathBuf::from("src/add.ts")],
            deleted: vec![PathBuf::from("src/del.ts")],
            renamed: vec![(PathBuf::from("src/old.ts"), PathBuf::from("src/new.ts"))],
        };

        assert!(!changes.is_empty());

        let all = changes.all_changed();
        assert_eq!(
            all,
            vec![
                PathBuf::from("src/mod.ts"),
                PathBuf::from("src/add.ts"),
                PathBuf::from("src/new.ts"),
                PathBuf::from("src/old.ts"),
            ]
        );

        let deleted_or_old = changes.all_deleted_or_renamed_old();
        assert_eq!(
            deleted_or_old,
            vec![PathBuf::from("src/del.ts"), PathBuf::from("src/old.ts")]
        );

        let temp = TempDir::new().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let real_file = src.join("a.ts");
        fs::write(&real_file, "export const a = 1;").unwrap();

        let from_files = ChangeSet::from_files(
            temp.path(),
            vec![
                real_file,
                PathBuf::from("./src/b.ts"),
                PathBuf::from("src/nested/../b.ts"),
                temp.path().join("src/nonexistent.ts"),
            ],
        );
        assert_eq!(
            from_files.modified,
            vec![
                PathBuf::from("src/a.ts"),
                PathBuf::from("src/b.ts"),
                PathBuf::from("src/nonexistent.ts"),
            ]
        );
    }

    #[test]
    fn test_real_repo_not_a_repo() {
        let temp = TempDir::new().unwrap();
        let err = GitChangeDetector::new(temp.path().to_path_buf())
            .err()
            .expect("expected NotARepo");
        assert_eq!(err, GitError::NotARepo);
    }

    #[test]
    fn test_real_repo_diff_spaces_renames_copies_deletions_typechanges() {
        let repo = init_repo();
        git_cmd(repo.path(), &["config", "diff.renames", "copies"]);

        let src = repo.path().join("src");
        fs::create_dir_all(&src).unwrap();

        let unique_lines: String = (0..30)
            .map(|i| format!("export const rename_line_{i} = {i};\n"))
            .collect();
        let copy_lines: String = (0..30)
            .map(|i| format!("export const copy_line_{i} = {i};\n"))
            .collect();

        fs::write(src.join("mod file.ts"), "export const m = 1;\n").unwrap();
        fs::write(src.join("del file.ts"), "// deleted module content\n").unwrap();
        fs::write(src.join("rename old.ts"), &unique_lines).unwrap();
        fs::write(src.join("copy src.ts"), &copy_lines).unwrap();
        fs::write(src.join("type change.ts"), "regular file\n").unwrap();

        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "initial"]);

        fs::write(src.join("mod file.ts"), "export const m = 2;\n").unwrap();
        fs::write(src.join("café added.ts"), "export const cafe = 'added';\n").unwrap();
        fs::remove_file(src.join("del file.ts")).unwrap();
        fs::rename(src.join("rename old.ts"), src.join("rename new.ts")).unwrap();
        fs::write(src.join("copy dst.ts"), &copy_lines).unwrap();
        fs::write(src.join("copy src.ts"), format!("{copy_lines}// touched\n")).unwrap();

        #[cfg(unix)]
        {
            fs::remove_file(src.join("type change.ts")).unwrap();
            std::os::unix::fs::symlink("mod file.ts", src.join("type change.ts")).unwrap();
        }

        git_cmd(repo.path(), &["add", "-A"]);

        let detector = GitChangeDetector::new(repo.path().to_path_buf()).unwrap();
        let staged = detector.detect_changes_staged().unwrap();

        assert!(staged.modified.contains(&PathBuf::from("src/mod file.ts")));
        assert!(staged.modified.contains(&PathBuf::from("src/copy src.ts")));
        #[cfg(unix)]
        assert!(
            staged
                .modified
                .contains(&PathBuf::from("src/type change.ts"))
        );

        assert!(staged.added.contains(&PathBuf::from("src/café added.ts")));
        assert!(staged.added.contains(&PathBuf::from("src/copy dst.ts")));
        assert!(staged.deleted.contains(&PathBuf::from("src/del file.ts")));
        assert!(staged.renamed.contains(&(
            PathBuf::from("src/rename old.ts"),
            PathBuf::from("src/rename new.ts"),
        )));

        let deleted_or_old = staged.all_deleted_or_renamed_old();
        assert!(deleted_or_old.contains(&PathBuf::from("src/del file.ts")));
        assert!(deleted_or_old.contains(&PathBuf::from("src/rename old.ts")));
    }

    #[test]
    fn test_real_repo_root_subdir_translation() {
        let repo = init_repo();
        let app_src = repo.path().join("packages/app/src");
        let other_src = repo.path().join("packages/other/src");
        fs::create_dir_all(&app_src).unwrap();
        fs::create_dir_all(&other_src).unwrap();

        fs::write(app_src.join("a.ts"), "export const a = 1;\n").unwrap();
        fs::write(other_src.join("b.ts"), "export const b = 1;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "init"]);

        fs::write(app_src.join("a.ts"), "export const a = 2;\n").unwrap();
        fs::write(other_src.join("b.ts"), "export const b = 2;\n").unwrap();
        fs::write(app_src.join("untracked app.ts"), "export const u = 1;\n").unwrap();
        fs::write(
            other_src.join("untracked other.ts"),
            "export const o = 1;\n",
        )
        .unwrap();

        let app_root = repo.path().join("packages/app");
        let detector = GitChangeDetector::new(app_root.clone()).unwrap();

        assert_eq!(detector.git_root(), fs::canonicalize(repo.path()).unwrap());
        assert_eq!(
            detector.project_root(),
            fs::canonicalize(&app_root).unwrap()
        );

        let changes = detector.detect_changes("HEAD").unwrap();
        assert_eq!(changes.modified, vec![PathBuf::from("src/a.ts")]);
        assert_eq!(changes.added, vec![PathBuf::from("src/untracked app.ts")]);
        assert!(changes.deleted.is_empty());
        assert!(changes.renamed.is_empty());
    }

    #[test]
    fn test_real_repo_merge_base_ignores_unrelated_main_commits() {
        let repo = init_repo();
        let src = repo.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(src.join("base.ts"), "export const base = 1;\n").unwrap();
        fs::write(src.join("unrelated.ts"), "export const unrelated = 1;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "c0"]);
        let fork_sha = git_cmd(repo.path(), &["rev-parse", "HEAD"]);

        git_cmd(repo.path(), &["checkout", "-b", "feature"]);
        fs::write(src.join("feature.ts"), "export const feature = 1;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "feature commit"]);

        git_cmd(repo.path(), &["checkout", "main"]);
        fs::write(src.join("unrelated.ts"), "export const unrelated = 2;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "unrelated main commit"]);

        git_cmd(repo.path(), &["checkout", "feature"]);

        let detector = GitChangeDetector::new(repo.path().to_path_buf()).unwrap();
        assert_eq!(detector.merge_base("main").unwrap(), fork_sha);

        let changes = detector.detect_changes("main").unwrap();
        assert_eq!(changes.added, vec![PathBuf::from("src/feature.ts")]);
        assert!(
            !changes
                .modified
                .contains(&PathBuf::from("src/unrelated.ts"))
        );

        let invalid = detector.merge_base("refs/heads/does-not-exist");
        assert_eq!(
            invalid,
            Err(GitError::InvalidRef(
                "refs/heads/does-not-exist".to_string()
            ))
        );
    }

    #[test]
    fn test_real_repo_merge_base_fallback_when_no_common_ancestor() {
        let repo = init_repo();
        fs::write(repo.path().join("a.ts"), "export const a = 1;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "main commit"]);

        git_cmd(repo.path(), &["checkout", "--orphan", "shallow-base"]);
        git_cmd(repo.path(), &["rm", "-rf", "."]);
        fs::write(repo.path().join("b.ts"), "export const b = 1;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "orphan"]);

        git_cmd(repo.path(), &["checkout", "main"]);

        let detector = GitChangeDetector::new(repo.path().to_path_buf()).unwrap();
        let mb = detector.merge_base("shallow-base").unwrap();
        assert_eq!(mb, "shallow-base");
    }

    #[test]
    fn test_real_repo_merge_base_checked_normal_and_orphan() {
        let repo = init_repo();
        fs::write(repo.path().join("base.ts"), "export const base = 1;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "base commit"]);
        let fork_sha = git_cmd(repo.path(), &["rev-parse", "HEAD"]);

        git_cmd(repo.path(), &["checkout", "-b", "feature"]);
        fs::write(repo.path().join("feature.ts"), "export const f = 1;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "feature commit"]);

        let detector = GitChangeDetector::new(repo.path().to_path_buf()).unwrap();
        let (resolved, used_fallback) = detector.merge_base_checked("main").unwrap();
        assert_eq!(resolved, fork_sha);
        assert!(!used_fallback);

        git_cmd(repo.path(), &["checkout", "--orphan", "unrelated"]);
        git_cmd(repo.path(), &["rm", "-rf", "."]);
        fs::write(repo.path().join("orphan.ts"), "export const o = 1;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "orphan commit"]);

        git_cmd(repo.path(), &["checkout", "feature"]);

        let (resolved_fallback, used_fallback) = detector.merge_base_checked("unrelated").unwrap();
        assert_eq!(resolved_fallback, "unrelated");
        assert!(used_fallback);

        assert_eq!(
            detector.merge_base_checked("refs/heads/nonexistent"),
            Err(GitError::InvalidRef("refs/heads/nonexistent".to_string()))
        );
    }

    #[test]
    fn test_real_repo_untracked_ignores_scopetest_cache_dir() {
        let repo = init_repo();
        let src = repo.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.ts"), "export const a = 1;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "base"]);

        // No .gitignore entry for the cache: it must still not count as a change.
        let cache_dir = repo.path().join(".scopetest");
        fs::create_dir_all(cache_dir.join("nx")).unwrap();
        fs::write(cache_dir.join("cache.bin"), b"bin").unwrap();
        fs::write(cache_dir.join("nx").join("selection.json"), "{}").unwrap();
        fs::write(src.join("b.ts"), "export const b = 1;\n").unwrap();

        let detector = GitChangeDetector::new(repo.path().to_path_buf()).unwrap();
        let changes = detector.detect_changes("HEAD").unwrap();
        assert_eq!(changes.added, vec![PathBuf::from("src/b.ts")]);
    }

    #[test]
    fn test_real_repo_untracked_and_staged_and_since() {
        let repo = init_repo();
        let src = repo.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(repo.path().join(".gitignore"), "*.log\n").unwrap();
        fs::write(src.join("staged.ts"), "export const s = 1;\n").unwrap();
        fs::write(src.join("unstaged.ts"), "export const u = 1;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "base"]);

        fs::write(src.join("committed_later.ts"), "export const l = 1;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "second"]);

        fs::write(src.join("staged.ts"), "export const s = 2;\n").unwrap();
        git_cmd(repo.path(), &["add", "src/staged.ts"]);
        fs::write(src.join("unstaged.ts"), "export const u = 2;\n").unwrap();
        fs::write(src.join("new_untracked.ts"), "export const n = 1;\n").unwrap();
        fs::write(repo.path().join("ignored.log"), "ignored\n").unwrap();

        let detector = GitChangeDetector::new(repo.path().to_path_buf()).unwrap();

        let staged = detector.detect_changes_staged().unwrap();
        assert_eq!(staged.modified, vec![PathBuf::from("src/staged.ts")]);
        assert!(staged.added.is_empty());

        let with_untracked = detector.detect_changes("HEAD").unwrap();
        assert!(
            with_untracked
                .modified
                .contains(&PathBuf::from("src/staged.ts"))
        );
        assert!(
            with_untracked
                .modified
                .contains(&PathBuf::from("src/unstaged.ts"))
        );
        assert_eq!(
            with_untracked.added,
            vec![PathBuf::from("src/new_untracked.ts")]
        );

        let without_untracked = detector.detect_changes_with_options("HEAD", false).unwrap();
        assert!(without_untracked.added.is_empty());

        let since = detector.detect_changes_since("HEAD~1").unwrap();
        assert_eq!(since.added, vec![PathBuf::from("src/committed_later.ts")]);
        assert!(since.modified.is_empty());
    }

    #[test]
    fn test_real_repo_get_file_at_ref_and_default_base() {
        let repo = init_repo();
        let app_src = repo.path().join("packages/app/src");
        fs::create_dir_all(&app_src).unwrap();

        fs::write(app_src.join("my file.ts"), "export const v = 1;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "v1"]);

        fs::write(app_src.join("my file.ts"), "export const v = 2;\n").unwrap();
        git_cmd(repo.path(), &["add", "."]);
        git_cmd(repo.path(), &["commit", "-m", "v2"]);

        let detector = GitChangeDetector::new(repo.path().join("packages/app")).unwrap();

        assert_eq!(
            detector.get_file_at_ref("HEAD~1", Path::new("src/my file.ts")),
            Some("export const v = 1;\n".to_string())
        );
        assert_eq!(
            detector.get_file_at_ref("HEAD", Path::new("src/my file.ts")),
            Some("export const v = 2;\n".to_string())
        );
        assert_eq!(
            detector.get_file_at_ref("HEAD", Path::new("src/missing.ts")),
            None
        );
        assert_eq!(
            detector.get_file_at_ref("no-such-ref", Path::new("src/my file.ts")),
            None
        );

        assert_eq!(detector.get_default_base(None), "main");
        git_cmd(repo.path(), &["branch", "develop"]);
        assert_eq!(detector.get_default_base(Some("develop")), "develop");
        assert_eq!(detector.get_default_base(Some("missing")), "main");
    }
}
