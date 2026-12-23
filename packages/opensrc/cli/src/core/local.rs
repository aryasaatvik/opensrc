//! Clones the user already keeps. They are only ever read: opensrc never
//! fetches into, checks out, records or removes them.

use std::fs;
use std::path::{Path, PathBuf};

use super::cache::get_repo_display_name;
use super::git;

const DEFAULT_DIR: &str = "Developer";

pub struct LocalClones {
    dir: Option<PathBuf>,
}

impl LocalClones {
    /// `OPENSRC_LOCAL_DIR`, or `~/Developer`. An empty value turns this off.
    pub fn open() -> Self {
        let dir = match std::env::var_os("OPENSRC_LOCAL_DIR") {
            Some(dir) if dir.is_empty() => None,
            Some(dir) => std::path::absolute(dir).ok(),
            None => dirs::home_dir().map(|home| home.join(DEFAULT_DIR)),
        };
        Self { dir }
    }

    #[cfg(test)]
    pub fn at(dir: Option<PathBuf>) -> Self {
        Self { dir }
    }

    /// Where the user keeps their clones.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// The clone whose `origin` is this repository. Of several, the one named
    /// after the repository wins, then the first by name.
    pub fn find(&self, display_name: &str) -> Option<PathBuf> {
        let mut matches: Vec<PathBuf> = clones_in(self.dir.as_deref()?)
            .into_iter()
            .filter(|clone| origin_display_name(clone).as_deref() == Some(display_name))
            .collect();
        let repo = display_name.rsplit('/').next();
        matches.sort_by_key(|clone| {
            let name = clone
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase());
            (name.as_deref() != repo, clone.clone())
        });
        matches.into_iter().next()
    }
}

/// Clones directly inside `dir`, and inside folders there that group clones.
fn clones_in(dir: &Path) -> Vec<PathBuf> {
    let (clones, groups): (Vec<_>, Vec<_>) =
        subdirectories(dir).into_iter().partition(|d| is_clone(d));
    let nested = groups
        .iter()
        .flat_map(|group| subdirectories(group))
        .filter(|d| is_clone(d));
    clones.iter().cloned().chain(nested).collect()
}

fn subdirectories(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect()
}

/// A linked worktree has a `.git` file instead of a directory. It belongs to
/// work in progress on some branch, so it is not offered as a copy.
fn is_clone(dir: &Path) -> bool {
    dir.join(".git").is_dir()
}

fn origin_display_name(clone: &Path) -> Option<String> {
    // Read directly: running git once per clone takes seconds for hundreds.
    let config = fs::read_to_string(clone.join(".git/config")).ok()?;
    get_repo_display_name(&origin_url(&config)?)
}

fn origin_url(config: &str) -> Option<String> {
    let mut in_origin = false;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            in_origin = line == r#"[remote "origin"]"#;
        } else if in_origin {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim() == "url" {
                    return Some(value.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    None
}

/// One line on what is being used, so a copy that is old or changed is never
/// mistaken for current upstream source.
pub fn describe(clone: &Path) -> String {
    let mut details = vec![match git::current_branch(clone) {
        Some(branch) => format!("branch {branch}"),
        None => "no branch".to_string(),
    }];
    if let Ok(commit) = git::head_summary(clone) {
        details.push(commit);
    }
    match git::commits_ahead(clone) {
        Some(1) => details.push("1 local commit".to_string()),
        Some(count) if count > 1 => details.push(format!("{count} local commits")),
        _ => {}
    }
    if !git::is_unmodified(clone) {
        details.push("uncommitted changes".to_string());
    }
    format!(
        "Using your copy {} ({})",
        clone.display(),
        details.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("opensrc-local-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn clone(&self, path: &str, origin: &str) {
            let git = self.0.join(path).join(".git");
            fs::create_dir_all(&git).unwrap();
            let config =
                format!("[core]\n\tbare = false\n[remote \"origin\"]\n\turl = {origin}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n[remote \"fork\"]\n\turl = git@github.com:me/fork.git\n");
            fs::write(git.join("config"), config).unwrap();
        }

        fn find(&self, display_name: &str) -> Option<String> {
            LocalClones::at(Some(self.0.clone()))
                .find(display_name)
                .map(|p| p.strip_prefix(&self.0).unwrap().display().to_string())
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn finds_clones_by_origin_in_every_url_form() {
        let dir = TestDir::new("forms");
        for (i, origin) in [
            "git@github.com:Acme/one.git",
            "https://github.com/acme/two",
            "org-123@github.com:acme/three.git",
            "ssh://git@github.com/acme/four.git",
        ]
        .iter()
        .enumerate()
        {
            dir.clone(&format!("clone-{i}"), origin);
        }
        assert_eq!(dir.find("github.com/acme/one"), Some("clone-0".into()));
        assert_eq!(dir.find("github.com/acme/two"), Some("clone-1".into()));
        assert_eq!(dir.find("github.com/acme/three"), Some("clone-2".into()));
        assert_eq!(dir.find("github.com/acme/four"), Some("clone-3".into()));
        assert_eq!(dir.find("github.com/me/fork"), None);
    }

    #[test]
    fn the_folder_named_after_the_repository_wins() {
        let dir = TestDir::new("duplicates");
        dir.clone("a-project", "git@github.com:acme/template.git");
        dir.clone("template", "git@github.com:acme/template.git");
        assert_eq!(
            dir.find("github.com/acme/template"),
            Some("template".into())
        );
    }

    #[test]
    fn looks_inside_grouping_folders_but_not_inside_clones() {
        let dir = TestDir::new("nested");
        dir.clone("acme/widget", "git@github.com:acme/widget.git");
        dir.clone("other", "git@github.com:acme/other.git");
        dir.clone("other/vendored", "git@github.com:acme/vendored.git");
        assert_eq!(
            dir.find("github.com/acme/widget"),
            Some("acme/widget".into())
        );
        assert_eq!(dir.find("github.com/acme/vendored"), None);
    }

    #[test]
    fn linked_worktrees_are_ignored() {
        let dir = TestDir::new("worktree");
        fs::create_dir_all(dir.0.join("widget-feature")).unwrap();
        fs::write(dir.0.join("widget-feature/.git"), "gitdir: elsewhere").unwrap();
        assert_eq!(dir.find("github.com/acme/widget"), None);
    }
}
