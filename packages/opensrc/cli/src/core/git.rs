use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use super::error::{Error, Result};
use super::registries::{authenticated_clone_url, is_commit_hash};

/// Where a commit-pinned checkout records the commit it was made from.
const PINNED_REF: &str = "refs/opensrc/source";

/// The exact revision to check out, known before anything is downloaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    pub commit: String,
    pub kind: RevisionKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevisionKind {
    Branch(String),
    Tag(String),
    Commit,
}

impl Revision {
    pub fn commit(sha: &str) -> Self {
        Self {
            commit: sha.to_ascii_lowercase(),
            kind: RevisionKind::Commit,
        }
    }

    fn refspec(&self) -> String {
        match &self.kind {
            RevisionKind::Branch(name) => {
                format!("+refs/heads/{name}:refs/remotes/origin/{name}")
            }
            RevisionKind::Tag(name) => format!("+refs/tags/{name}:refs/tags/{name}"),
            RevisionKind::Commit => format!("+{}:{PINNED_REF}", self.commit),
        }
    }
}

impl std::fmt::Display for Revision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let short = &self.commit[..self.commit.len().min(12)];
        match &self.kind {
            RevisionKind::Branch(name) => write!(f, "branch {name} ({short})"),
            RevisionKind::Tag(name) => write!(f, "tag {name} ({short})"),
            RevisionKind::Commit => write!(f, "commit {short}"),
        }
    }
}

/// A git command that never prompts and ignores any repository the caller's
/// environment points at (such as when run from inside a git hook).
fn git_command() -> Command {
    let mut command = Command::new("git");
    command
        // Background maintenance would keep writing after the command returns.
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        .env("GIT_TERMINAL_PROMPT", "0")
        // Keeps status from writing to clones that are only being read.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null());
    command
}

/// Supply credentials for `url` through the environment, so tokens reach
/// neither the process list nor the clone's own config.
fn authenticate(command: &mut Command, url: &str) {
    let authenticated = authenticated_clone_url(url);
    if authenticated == url {
        return;
    }
    let count: usize = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    command
        .env("GIT_CONFIG_COUNT", (count + 1).to_string())
        .env(
            format!("GIT_CONFIG_KEY_{count}"),
            format!("url.{authenticated}.insteadOf"),
        )
        .env(format!("GIT_CONFIG_VALUE_{count}"), url);
}

fn run(mut command: Command) -> Result<String> {
    let output = command
        .output()
        .map_err(|e| Error::Other(format!("Failed to run git: {e}")))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(Error::Git(
        String::from_utf8_lossy(&output.stderr).trim().to_string(),
    ))
}

fn git_in(dir: &Path, args: &[&str]) -> Result<String> {
    let mut command = git_command();
    command.arg("-C").arg(dir).args(args);
    run(command)
}

/// List the requested refs as `(name, commit)` pairs. Annotated tags also
/// appear as `<name>^{}`, which is the commit they point at.
fn ls_remote(url: &str, patterns: &[String]) -> Result<Vec<(String, String)>> {
    let mut command = git_command();
    authenticate(&mut command, url);
    command
        .args(["ls-remote", "--symref", "--", url])
        .args(patterns);
    let stdout = run(command).map_err(|e| Error::RepoUnreachable {
        url: url.to_string(),
        reason: e.to_string(),
    })?;
    Ok(stdout
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(value, name)| (name.to_string(), value.to_string()))
        .collect())
}

fn find_commit(refs: &[(String, String)], name: &str) -> Option<String> {
    let peeled = format!("{name}^{{}}");
    refs.iter()
        .find(|(n, _)| *n == peeled)
        .or_else(|| refs.iter().find(|(n, _)| n == name))
        .map(|(_, commit)| commit.clone())
}

/// The tags in `candidates` that exist in the repository, in the given order.
pub fn resolve_tags(url: &str, candidates: &[String]) -> Result<Vec<Revision>> {
    let patterns: Vec<String> = candidates
        .iter()
        .flat_map(|tag| [format!("refs/tags/{tag}"), format!("refs/tags/{tag}^{{}}")])
        .collect();
    let refs = ls_remote(url, &patterns)?;
    Ok(candidates
        .iter()
        .filter_map(|tag| {
            find_commit(&refs, &format!("refs/tags/{tag}")).map(|commit| Revision {
                commit,
                kind: RevisionKind::Tag(tag.clone()),
            })
        })
        .collect())
}

/// Resolve a branch, tag or full commit, or the default branch when no ref is
/// given. A ref that does not exist is an error, never a fallback.
pub fn resolve_ref(url: &str, git_ref: Option<&str>) -> Result<Revision> {
    let Some(name) = git_ref else {
        return resolve_default_branch(url);
    };

    let branch = format!("refs/heads/{name}");
    let tag = format!("refs/tags/{name}");
    let refs = ls_remote(url, &[branch.clone(), tag.clone(), format!("{tag}^{{}}")])?;

    if let Some(commit) = find_commit(&refs, &branch) {
        return Ok(Revision {
            commit,
            kind: RevisionKind::Branch(name.to_string()),
        });
    }
    if let Some(commit) = find_commit(&refs, &tag) {
        return Ok(Revision {
            commit,
            kind: RevisionKind::Tag(name.to_string()),
        });
    }

    if is_commit_hash(name) {
        return Ok(Revision::commit(name));
    }
    let looks_short = name.len() >= 7 && name.chars().all(|c| c.is_ascii_hexdigit());
    let hint = if looks_short {
        " Commits need the full 40-character hash."
    } else {
        ""
    };
    Err(Error::VersionNotFound(format!(
        "No branch, tag or commit \"{name}\" in {url}.{hint}"
    )))
}

fn resolve_default_branch(url: &str) -> Result<Revision> {
    let refs = ls_remote(url, &["HEAD".to_string()])?;
    let branch = refs
        .iter()
        .find_map(|(_, value)| value.strip_prefix("ref: refs/heads/"));
    let commit = refs
        .iter()
        .find(|(name, value)| name == "HEAD" && !value.starts_with("ref: "))
        .map(|(_, commit)| commit.clone());
    match (branch, commit) {
        (Some(branch), Some(commit)) => Ok(Revision {
            commit,
            kind: RevisionKind::Branch(branch.to_string()),
        }),
        _ => Err(Error::VersionNotFound(format!(
            "{url} has no default branch to check out"
        ))),
    }
}

/// Shallow-clone exactly `revision` into `target`, leaving nothing behind on
/// failure.
pub fn checkout(url: &str, revision: &Revision, target: &Path) -> Result<()> {
    let result = checkout_into(url, revision, target);
    if result.is_err() {
        let _ = fs::remove_dir_all(target);
    }
    result.map_err(|e| Error::CloneFailed(format!("Failed to clone {url} at {revision}: {e}")))
}

fn checkout_into(url: &str, revision: &Revision, target: &Path) -> Result<()> {
    fs::create_dir_all(target)?;
    git_in(target, &["init", "--quiet"])?;
    git_in(target, &["remote", "add", "origin", url])?;
    git_in(target, &["config", "remote.origin.tagOpt", "--no-tags"])?;
    // Only this revision, so fetching more history later stays small too.
    git_in(
        target,
        &["config", "remote.origin.fetch", &revision.refspec()],
    )?;

    let mut fetch = git_command();
    authenticate(&mut fetch, url);
    fetch
        .arg("-C")
        .arg(target)
        .args(["fetch", "--quiet", "--depth", "1", "origin"]);
    run(fetch)?;

    match &revision.kind {
        // Tags are recorded too, so has_local_work can tell what was fetched.
        RevisionKind::Tag(_) => {
            git_in(target, &["update-ref", PINNED_REF, &revision.commit])?;
        }
        RevisionKind::Branch(_) | RevisionKind::Commit => {}
    }

    match &revision.kind {
        RevisionKind::Branch(name) => {
            let upstream = format!("origin/{name}");
            git_in(
                target,
                &["checkout", "--quiet", "-B", name, "--track", &upstream],
            )?;
        }
        RevisionKind::Tag(_) | RevisionKind::Commit => {
            git_in(
                target,
                &["checkout", "--quiet", "--detach", &revision.commit],
            )?;
        }
    }
    Ok(())
}

/// The commit a checkout is currently on.
pub fn head(checkout: &Path) -> Result<String> {
    Ok(git_in(checkout, &["rev-parse", "HEAD"])?.trim().to_string())
}

/// The branch a checkout is on, or `None` when it is detached.
pub fn current_branch(checkout: &Path) -> Option<String> {
    let branch = git_in(checkout, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok()?;
    Some(branch.trim().to_string())
}

/// The commit a checkout is on and when it was made, for people to read.
pub fn head_summary(checkout: &Path) -> Result<String> {
    let summary = git_in(checkout, &["log", "-1", "--format=commit %h from %cs"])?;
    Ok(summary.trim().to_string())
}

/// Commits on the current branch that its upstream does not have. `None`
/// without an upstream.
pub fn commits_ahead(checkout: &Path) -> Option<usize> {
    git_in(checkout, &["rev-list", "--count", "@{upstream}..HEAD"])
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Whether deleting this checkout could lose something that exists nowhere
/// else: edits, new files, local commits, stashes or linked worktrees. Files
/// ignored by the repository do not count. Files only the user's own git
/// settings hide do, since those can be notes rather than build output.
pub fn has_local_work(checkout: &Path) -> Result<bool> {
    if checkout.join(".git/worktrees").exists() {
        return Ok(true);
    }
    let changes = git_in(
        checkout,
        &[
            "-c",
            "core.excludesFile=",
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--",
            ".",
            ":(exclude,glob)**/.DS_Store",
        ],
    )?;
    if !changes.is_empty() {
        return Ok(true);
    }
    if !git_in(checkout, &["for-each-ref", "refs/stash"])?.is_empty() {
        return Ok(true);
    }
    let pinned = format!("--glob={PINNED_REF}*");
    let local_commits = git_in(
        checkout,
        &[
            "rev-list",
            "--max-count=1",
            "HEAD",
            "--branches",
            "--not",
            "--remotes",
            &pinned,
        ],
    )?;
    Ok(!local_commits.is_empty())
}

/// Whether the tracked files are exactly those of the current commit.
pub fn is_unmodified(checkout: &Path) -> bool {
    git_in(checkout, &["status", "--porcelain", "--untracked-files=no"])
        .is_ok_and(|changes| changes.is_empty())
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::path::PathBuf;

    /// A throwaway repository served over `file://`, removed on drop.
    pub struct TestRepo {
        pub dir: PathBuf,
    }

    impl TestRepo {
        pub fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("opensrc-test-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("origin")).unwrap();
            let repo = Self { dir };
            repo.git(&["init", "--quiet", "--initial-branch", "trunk"]);
            repo
        }

        pub fn url(&self) -> String {
            format!("file://{}", self.dir.join("origin").display())
        }

        pub fn git(&self, args: &[&str]) -> String {
            let identity = [
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "tag.gpgsign=false",
            ];
            let args: Vec<&str> = identity.iter().chain(args).copied().collect();
            git_in(&self.dir.join("origin"), &args)
                .unwrap()
                .trim()
                .to_string()
        }

        /// Write `content` to `path`, commit it and return the commit.
        pub fn commit(&self, path: &str, content: &str) -> String {
            let file = self.dir.join("origin").join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, content).unwrap();
            self.git(&["add", "."]);
            self.git(&["commit", "--quiet", "-m", content]);
            self.git(&["rev-parse", "HEAD"])
        }
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::TestRepo;
    use super::*;

    #[test]
    fn default_branch_is_not_assumed_to_be_main() {
        let repo = TestRepo::new("default-branch");
        let commit = repo.commit("file", "one");
        assert_eq!(
            resolve_ref(&repo.url(), None).unwrap(),
            Revision {
                commit,
                kind: RevisionKind::Branch("trunk".into())
            }
        );
    }

    #[test]
    fn missing_ref_is_an_error() {
        let repo = TestRepo::new("missing-ref");
        repo.commit("file", "one");
        let error = resolve_ref(&repo.url(), Some("no-such-branch")).unwrap_err();
        assert!(error.to_string().contains("no-such-branch"), "{error}");
    }

    #[test]
    fn short_commit_error_asks_for_the_full_hash() {
        let repo = TestRepo::new("short-commit");
        let commit = repo.commit("file", "one");
        let error = resolve_ref(&repo.url(), Some(&commit[..8])).unwrap_err();
        assert!(error.to_string().contains("40-character"), "{error}");
    }

    #[test]
    fn tags_resolve_to_their_commit_in_candidate_order() {
        let repo = TestRepo::new("tags");
        let old = repo.commit("file", "one");
        repo.git(&["tag", "-a", "pkg@1.0.0", "-m", "annotated"]);
        let new = repo.commit("file", "two");
        repo.git(&["tag", "v1.0.0"]);

        let tags = resolve_tags(
            &repo.url(),
            &["pkg@1.0.0".into(), "pkg-1.0.0".into(), "v1.0.0".into()],
        )
        .unwrap();
        let commits: Vec<_> = tags.iter().map(|t| t.commit.clone()).collect();
        assert_eq!(commits, vec![old, new]);
    }

    #[test]
    fn checks_out_an_older_commit_no_ref_points_at() {
        let repo = TestRepo::new("old-commit");
        let old = repo.commit("file", "one");
        repo.commit("file", "two");
        repo.commit("file", "three");

        let target = repo.dir.join("clone");
        checkout(&repo.url(), &Revision::commit(&old), &target).unwrap();
        assert_eq!(fs::read_to_string(target.join("file")).unwrap(), "one");
    }

    #[test]
    fn checks_out_a_branch_with_a_slash() {
        let repo = TestRepo::new("slash-branch");
        repo.commit("file", "one");
        repo.git(&["checkout", "--quiet", "-b", "feature/x"]);
        repo.commit("file", "feature");
        repo.git(&["checkout", "--quiet", "trunk"]);

        let revision = resolve_ref(&repo.url(), Some("feature/x")).unwrap();
        let target = repo.dir.join("clone");
        checkout(&repo.url(), &revision, &target).unwrap();
        assert_eq!(fs::read_to_string(target.join("file")).unwrap(), "feature");
    }

    #[test]
    fn a_branch_checkout_can_be_updated() {
        let repo = TestRepo::new("update-branch");
        repo.commit("file", "one");
        let target = repo.dir.join("clone");
        let revision = resolve_ref(&repo.url(), None).unwrap();
        checkout(&repo.url(), &revision, &target).unwrap();

        repo.commit("file", "two");
        let latest = repo.commit("file", "three");
        git_in(&target, &["pull", "--quiet", "--ff-only"]).unwrap();
        assert_eq!(head(&target).unwrap(), latest);
    }

    #[test]
    fn a_pinned_checkout_can_fetch_its_history() {
        let repo = TestRepo::new("deepen");
        repo.commit("file", "one");
        repo.commit("file", "two");
        let pinned = repo.commit("file", "three");
        repo.commit("file", "four");
        let target = repo.dir.join("clone");
        checkout(&repo.url(), &Revision::commit(&pinned), &target).unwrap();

        let count = || git_in(&target, &["rev-list", "--count", "HEAD"]).unwrap();
        assert_eq!(count().trim(), "1");
        git_in(&target, &["fetch", "--quiet", "--unshallow"]).unwrap();
        assert_eq!(count().trim(), "3");
        assert_eq!(head(&target).unwrap(), pinned);
    }

    #[test]
    fn local_work_is_recognised_in_every_kind_of_checkout() {
        let repo = TestRepo::new("local-work");
        let first = repo.commit("file", "one");
        repo.git(&["tag", "v1"]);
        repo.commit("file", "two");
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];

        for git_ref in [None, Some("v1"), Some(first.as_str())] {
            let target = repo.dir.join("clone");
            let revision = resolve_ref(&repo.url(), git_ref).unwrap();
            let fresh = || {
                let _ = fs::remove_dir_all(&target);
                checkout(&repo.url(), &revision, &target).unwrap();
                assert!(!has_local_work(&target).unwrap(), "{git_ref:?}");
            };
            let git = |args: &[&str]| {
                let args: Vec<&str> = identity.iter().chain(args).copied().collect();
                git_in(&target, &args).unwrap();
            };

            fresh();
            git(&["fetch", "--quiet", "--unshallow"]);
            assert!(!has_local_work(&target).unwrap(), "{git_ref:?}");

            fs::write(target.join("new"), "x").unwrap();
            assert!(has_local_work(&target).unwrap());

            // Hidden by the user's own settings, but still their files.
            let ignore = repo.dir.join("global-ignore");
            fs::write(&ignore, "new\n").unwrap();
            git(&["config", "core.excludesFile", ignore.to_str().unwrap()]);
            git(&["config", "status.showUntrackedFiles", "no"]);
            assert!(has_local_work(&target).unwrap());

            fresh();
            fs::write(target.join(".DS_Store"), "x").unwrap();
            assert!(!has_local_work(&target).unwrap());

            fresh();
            fs::write(target.join("file"), "edited").unwrap();
            assert!(has_local_work(&target).unwrap());
            git(&["stash", "--quiet"]);
            assert!(has_local_work(&target).unwrap());

            fresh();
            fs::write(target.join("file"), "edited").unwrap();
            git(&["commit", "--quiet", "--no-gpg-sign", "-am", "local"]);
            assert!(has_local_work(&target).unwrap());

            fresh();
            let worktree = repo.dir.join("worktree");
            git(&[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                worktree.to_str().unwrap(),
            ]);
            assert!(has_local_work(&target).unwrap());
            fs::remove_dir_all(worktree).unwrap();
        }
    }

    #[test]
    fn a_branch_that_was_updated_has_no_local_work() {
        let repo = TestRepo::new("updated-no-work");
        repo.commit("file", "one");
        let target = repo.dir.join("clone");
        let revision = resolve_ref(&repo.url(), None).unwrap();
        checkout(&repo.url(), &revision, &target).unwrap();
        repo.commit("file", "two");

        git_in(&target, &["fetch", "--quiet"]).unwrap();
        assert!(!has_local_work(&target).unwrap());
        git_in(&target, &["pull", "--quiet", "--ff-only"]).unwrap();
        assert!(!has_local_work(&target).unwrap());
    }

    #[test]
    fn local_work_cannot_be_ruled_out_without_git_data() {
        let repo = TestRepo::new("no-git-data");
        let plain = repo.dir.join("plain");
        fs::create_dir_all(&plain).unwrap();
        assert!(has_local_work(&plain).is_err());
    }

    #[test]
    fn failed_checkout_leaves_nothing_behind() {
        let repo = TestRepo::new("failed-checkout");
        repo.commit("file", "one");
        let target = repo.dir.join("clone");
        let missing = Revision::commit("1234567890123456789012345678901234567890");
        assert!(checkout(&repo.url(), &missing, &target).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn unreachable_repository_is_not_reported_as_a_missing_version() {
        let error = resolve_tags("file:///nonexistent/opensrc", &["v1".into()]).unwrap_err();
        assert!(matches!(error, Error::RepoUnreachable { .. }), "{error}");
    }
}
