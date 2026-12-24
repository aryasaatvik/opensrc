use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use super::error::{Error, Result};
use super::git::{self, Revision, RevisionKind};
use super::registries::{is_commit_hash, Registry};

static RE_URL_REPO: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^(?:https?|ssh|git)://(?:[^/@]+@)?([^/]+)/([^/]+)/([^/#?]+)").unwrap()
});
/// The scp-like form, `user@host:owner/repo`.
static RE_SCP_REPO: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[^/@:]+@([^/:]+):([^/]+)/([^/#?]+)").unwrap());

const OPENSRC_DIR: &str = ".opensrc";
const REPOS_DIR: &str = "repos";
const STAGING_DIR: &str = "tmp";
const SOURCES_FILE: &str = "sources.json";
const LOCK_FILE: &str = ".lock";

/// `repos/<host>/<owner>/<repo>/<revision>`
const CHECKOUT_DEPTH: usize = 5;

/// A clone is removed once nothing has asked for it for this long.
const MAX_UNUSED: TimeDelta = TimeDelta::days(30);

/// An interrupted fetch leaves its staging directory behind. Anything this old
/// cannot belong to a fetch that is still running.
const STAGING_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageEntry {
    pub name: String,
    pub version: String,
    pub registry: Registry,
    /// The package's own directory, relative to the cache root.
    pub path: String,
    #[serde(rename = "fetchedAt")]
    pub fetched_at: String,
    /// Absent until the first request after the fetch.
    #[serde(
        rename = "lastUsedAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_used_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoEntry {
    pub name: String,
    pub version: String,
    pub path: String,
    #[serde(rename = "fetchedAt")]
    pub fetched_at: String,
    /// Absent until the first request after the fetch.
    #[serde(
        rename = "lastUsedAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_used_at: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SourcesIndex {
    #[serde(rename = "updatedAt", skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<PackageEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<RepoEntry>,
}

impl SourcesIndex {
    pub fn is_empty(&self) -> bool {
        self.packages.is_empty() && self.repos.is_empty()
    }

    pub fn package(&self, registry: Registry, name: &str, version: &str) -> Option<&PackageEntry> {
        self.packages
            .iter()
            .find(|p| p.registry == registry && p.name == name && p.version == version)
    }

    pub fn repo(&self, name: &str, version: &str) -> Option<&RepoEntry> {
        self.repos
            .iter()
            .find(|r| r.name == name && r.version == version)
    }

    fn insert_package(&mut self, entry: PackageEntry) {
        self.packages.retain(|p| {
            !(p.registry == entry.registry && p.name == entry.name && p.version == entry.version)
        });
        self.packages.push(entry);
    }

    fn insert_repo(&mut self, entry: RepoEntry) {
        self.repos
            .retain(|r| !(r.name == entry.name && r.version == entry.version));
        self.repos.push(entry);
    }

    /// Every entry's path, with when it was last asked for.
    fn uses(&self) -> impl Iterator<Item = (&str, Option<DateTime<Utc>>)> {
        let packages = self.packages.iter().map(|p| {
            let used = last_used(&p.fetched_at, p.last_used_at.as_deref());
            (p.path.as_str(), used)
        });
        let repos = self.repos.iter().map(|r| {
            let used = last_used(&r.fetched_at, r.last_used_at.as_deref());
            (r.path.as_str(), used)
        });
        packages.chain(repos)
    }

    /// Checkouts that none of their entries has been asked for lately. One
    /// without a readable date never expires.
    fn expired(&self, now: DateTime<Utc>) -> BTreeSet<String> {
        let mut expired = BTreeSet::new();
        let mut in_use = BTreeSet::new();
        for (path, used) in self.uses() {
            let Some(checkout) = checkout_of(path) else {
                continue;
            };
            if used.is_some_and(|used| now - used > MAX_UNUSED) {
                expired.insert(checkout);
            } else {
                in_use.insert(checkout);
            }
        }
        &expired - &in_use
    }

    /// Every checkout an entry still points into.
    fn checkouts(&self) -> BTreeSet<String> {
        self.uses().filter_map(|(p, _)| checkout_of(p)).collect()
    }
}

fn last_used(fetched_at: &str, last_used_at: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(last_used_at.unwrap_or(fetched_at))
        .ok()
        .map(|date| date.to_utc())
}

/// When a source is due for removal if nothing asks for it again.
pub fn expires_at(fetched_at: &str, last_used_at: Option<&str>) -> Option<DateTime<Utc>> {
    last_used(fetched_at, last_used_at).map(|used| used + MAX_UNUSED)
}

pub enum SourceEntry {
    Package(PackageEntry),
    Repo(RepoEntry),
}

#[derive(Debug, Default)]
pub struct Removed {
    pub packages: Vec<PackageEntry>,
    pub repos: Vec<RepoEntry>,
    /// Checkouts deleted from disk, relative to the cache root.
    pub checkouts: Vec<String>,
    /// Checkouts that matched but were left alone, because they hold local
    /// work or could not be checked for it.
    pub kept: Vec<PathBuf>,
}

impl Removed {
    pub fn names(&self) -> Vec<String> {
        let packages = self.packages.iter().map(|p| (&p.name, &p.version));
        let repos = self.repos.iter().map(|r| (&r.name, &r.version));
        packages
            .chain(repos)
            .map(|(name, version)| format!("{name}@{version}"))
            .collect()
    }
}

/// The checkout an entry's path lies in. `None` for a path that is not inside
/// the cache, so a damaged index can never direct a deletion elsewhere.
fn checkout_of(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split('/').collect();
    let safe = parts
        .iter()
        .all(|part| !matches!(*part, "" | "." | "..") && !part.contains('\\'));
    (safe && parts.len() >= CHECKOUT_DEPTH && parts[0] == REPOS_DIR)
        .then(|| parts[..CHECKOUT_DEPTH].join("/"))
}

/// Where a revision of a repository is stored, relative to the cache root.
///
/// Releases are stored by commit, so packages released together share one
/// checkout and packages that merely share a version number never do.
pub fn checkout_path(display_name: &str, revision: &Revision) -> Result<String> {
    let key = match &revision.kind {
        RevisionKind::Branch(name) => branch_key(name),
        RevisionKind::Tag(_) | RevisionKind::Commit => revision.commit.clone(),
    };
    let path = format!("{REPOS_DIR}/{display_name}/{key}");
    match checkout_of(&path) {
        Some(checkout) if checkout == path => Ok(path),
        _ => Err(Error::InvalidRepoSpec(display_name.to_string())),
    }
}

/// A branch name as a single directory name.
fn branch_key(name: &str) -> String {
    name.replace('%', "%25").replace('/', "%2F")
}

/// Extract host/owner/repo from a git URL.
pub fn parse_repo_url(url: &str) -> Option<(String, String, String)> {
    let caps = RE_URL_REPO
        .captures(url)
        .or_else(|| RE_SCP_REPO.captures(url))?;
    let repo = caps[3].trim_end_matches(".git").to_string();
    Some((caps[1].to_string(), caps[2].to_string(), repo))
}

/// The lowercase `host/owner/repo` a repository is known by. Hosts treat these
/// names as case-insensitive, and so do most macOS and Windows disks.
pub fn get_repo_display_name(repo_url: &str) -> Option<String> {
    parse_repo_url(repo_url)
        .map(|(host, owner, repo)| format!("{host}/{owner}/{repo}").to_lowercase())
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339()
}

pub struct Cache {
    root: PathBuf,
}

/// A directory outside the visible cache, deleted when dropped. A fetch fills
/// one and moves it into place once complete. Removal moves a checkout into one
/// so that the slow deletion happens after the index is unlocked.
pub struct Staging {
    path: PathBuf,
}

impl Staging {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl Cache {
    pub fn open() -> Result<Self> {
        if let Ok(home) = std::env::var("OPENSRC_HOME") {
            return Ok(Self::at(std::path::absolute(home)?));
        }
        dirs::home_dir()
            .map(|h| Self::at(h.join(OPENSRC_DIR)))
            .ok_or(Error::HomeDirNotFound)
    }

    pub fn at(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn absolute(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    pub fn index(&self) -> Result<SourcesIndex> {
        let path = self.root.join(SOURCES_FILE);
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SourcesIndex::default())
            }
            Err(e) => return Err(e.into()),
        };
        serde_json::from_str(&content).or_else(|e| {
            let bak = path.with_extension("json.bak");
            fs::copy(&path, &bak)?;
            eprintln!(
                "Warning: {} is corrupt ({e}), backed up to {}",
                path.display(),
                bak.display()
            );
            Ok(SourcesIndex::default())
        })
    }

    /// Run `change` on the index while no other opensrc process can, then
    /// save it. Nothing is saved if `change` fails.
    fn update<T>(&self, change: impl FnOnce(&mut SourcesIndex) -> Result<T>) -> Result<T> {
        fs::create_dir_all(&self.root)?;
        let lock = File::create(self.root.join(LOCK_FILE))?;
        lock.lock()?;
        let mut index = self.index()?;
        let result = change(&mut index)?;
        self.save(index)?;
        Ok(result)
    }

    /// Readers never see a partially written index: it is renamed into place.
    fn save(&self, mut index: SourcesIndex) -> Result<()> {
        let path = self.root.join(SOURCES_FILE);
        if index.is_empty() {
            return match fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            };
        }
        index.updated_at = Some(now_iso());
        let tmp = self.root.join(".sources.json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(&index)?)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Reserve a new directory to fetch into.
    pub fn stage(&self) -> Result<Staging> {
        remove_abandoned(&self.root.join(STAGING_DIR), STAGING_MAX_AGE);
        self.reserve()
    }

    fn reserve(&self) -> Result<Staging> {
        static NEXT: AtomicU32 = AtomicU32::new(0);

        let dir = self.root.join(STAGING_DIR);
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // Left over from an interrupted process that had the same id.
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        Ok(Staging { path })
    }

    /// Record `entry`, moving `staging` into place first. If another process
    /// stored the same checkout in the meantime, that one is kept.
    pub fn insert(&self, entry: SourceEntry, staging: Option<Staging>) -> Result<()> {
        self.update(|index| {
            if let Some(staging) = &staging {
                let path = match &entry {
                    SourceEntry::Package(p) => &p.path,
                    SourceEntry::Repo(r) => &r.path,
                };
                let checkout = checkout_of(path)
                    .ok_or_else(|| Error::Other(format!("Invalid cache path: {path}")))?;
                let target = self.absolute(&checkout);
                if !target.exists() {
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::rename(staging.path(), &target)?;
                }
            }
            match entry {
                SourceEntry::Package(p) => index.insert_package(p),
                SourceEntry::Repo(r) => index.insert_repo(r),
            }
            Ok(())
        })
    }

    /// Restart the removal timer of everything stored at `path`.
    pub fn mark_used(&self, path: &str) -> Result<()> {
        self.update(|index| {
            let now = Some(now_iso());
            for package in index.packages.iter_mut().filter(|p| p.path == path) {
                package.last_used_at.clone_from(&now);
            }
            for repo in index.repos.iter_mut().filter(|r| r.path == path) {
                repo.last_used_at.clone_from(&now);
            }
            Ok(())
        })
    }

    /// Remove the matching entries, and every checkout nothing else uses.
    /// Entries whose checkout holds local work stay, unless `force` is set.
    pub fn remove(
        &self,
        package: impl Fn(&PackageEntry) -> bool,
        repo: impl Fn(&RepoEntry) -> bool,
        force: bool,
    ) -> Result<Removed> {
        self.remove_selected(force, |_| (package, repo))
    }

    /// Remove checkouts nothing has asked for in a while.
    pub fn remove_expired(&self) -> Result<Removed> {
        self.remove_expired_at(Utc::now())
    }

    fn remove_expired_at(&self, now: DateTime<Utc>) -> Result<Removed> {
        // Usually there is nothing to do, and no reason to take the lock.
        if self.index()?.expired(now).is_empty() {
            return Ok(Removed::default());
        }
        self.remove_selected(false, |index| {
            // Decided again under the lock: one may just have been used.
            let expired = index.expired(now);
            let is_expired =
                move |path: &str| checkout_of(path).is_some_and(|c| expired.contains(&c));
            let is_expired_repo = is_expired.clone();
            (
                move |p: &PackageEntry| is_expired(&p.path),
                move |r: &RepoEntry| is_expired_repo(&r.path),
            )
        })
    }

    fn remove_selected<P, R>(
        &self,
        force: bool,
        select: impl FnOnce(&SourcesIndex) -> (P, R),
    ) -> Result<Removed>
    where
        P: Fn(&PackageEntry) -> bool,
        R: Fn(&RepoEntry) -> bool,
    {
        let mut discarded = Vec::new();
        let removed = self.update(|index| {
            let (package, repo) = select(index);
            let before = index.checkouts();
            let mut removed = Removed {
                packages: index.packages.extract_if(.., |p| package(p)).collect(),
                repos: index.repos.extract_if(.., |r| repo(r)).collect(),
                ..Removed::default()
            };

            let mut kept = BTreeSet::new();
            for checkout in &before - &index.checkouts() {
                let path = self.absolute(&checkout);
                if !path.exists() {
                    continue;
                }
                if !force && git::has_local_work(&path).unwrap_or(true) {
                    kept.insert(checkout);
                    removed.kept.push(path);
                    continue;
                }
                discarded.push(self.discard(&path)?);
                removed.checkouts.push(checkout);
            }

            let is_kept = |path: &str| checkout_of(path).is_some_and(|c| kept.contains(&c));
            index
                .packages
                .extend(removed.packages.extract_if(.., |p| is_kept(&p.path)));
            index
                .repos
                .extend(removed.repos.extract_if(.., |r| is_kept(&r.path)));
            Ok(removed)
        })?;
        drop(discarded);
        Ok(removed)
    }

    fn checkout_containing(&self, path: &Path) -> Result<String> {
        path.strip_prefix(&self.root)
            .ok()
            .and_then(Path::to_str)
            .and_then(checkout_of)
            .ok_or_else(|| Error::Other(format!("{} is not in the cache", path.display())))
    }

    /// How the checkout containing `path` differs from what it was fetched as.
    /// It is an ordinary clone, so whoever reads it can also change it.
    pub fn drift(&self, path: &Path) -> Option<String> {
        let checkout = self.checkout_containing(path).ok()?;
        let root = self.absolute(&checkout);
        let key = checkout.rsplit('/').next()?;
        let on_revision = if is_commit_hash(key) {
            git::head(&root).ok()? == key
        } else {
            git::current_branch(&root).is_some_and(|branch| branch_key(&branch) == key)
        };
        if !on_revision {
            return Some(format!(
                "This cached copy has been switched away from {key}: {}",
                root.display()
            ));
        }
        (!git::is_unmodified(&root))
            .then(|| format!("This cached copy has local changes: {}", root.display()))
    }

    /// The name of the repository a cached path belongs to.
    pub fn repo_name(&self, path: &Path) -> Result<String> {
        let checkout = self.checkout_containing(path)?;
        Ok(checkout.split('/').nth(3).unwrap_or_default().to_string())
    }

    /// Hand the checkout containing `path` over to the user by moving it to
    /// `target`, and forget it.
    pub fn move_out(&self, path: &Path, target: &Path) -> Result<()> {
        let checkout = self.checkout_containing(path)?;
        self.update(|index| {
            // Checked here because rename replaces an empty directory.
            if target.exists() {
                return Err(Error::Other(format!("{} already exists", target.display())));
            }
            let source = self.absolute(&checkout);
            fs::rename(&source, target).map_err(|e| {
                Error::Other(format!(
                    "Could not move {} to {}: {e}",
                    source.display(),
                    target.display()
                ))
            })?;
            remove_empty_parents(&source);
            let moved = |path: &str| checkout_of(path).as_deref() == Some(checkout.as_str());
            index.packages.retain(|p| !moved(&p.path));
            index.repos.retain(|r| !moved(&r.path));
            Ok(())
        })
    }

    /// Take a checkout out of the cache. It is deleted when the result drops.
    fn discard(&self, checkout: &Path) -> Result<Staging> {
        let staging = self.reserve()?;
        fs::rename(checkout, staging.path())?;
        remove_empty_parents(checkout);
        Ok(staging)
    }
}

/// Drop the repo, owner and host directories once they are empty. remove_dir
/// refuses to delete anything that is not.
fn remove_empty_parents(checkout: &Path) {
    for parent in checkout.ancestors().skip(1).take(CHECKOUT_DEPTH - 2) {
        if fs::remove_dir(parent).is_err() {
            break;
        }
    }
}

fn remove_abandoned(dir: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok());
        if age.is_some_and(|age| age > max_age) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A cache in its own temporary directory, removed on drop.
    pub struct TestCache {
        pub cache: Cache,
    }

    impl TestCache {
        pub fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("opensrc-cache-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Self {
                cache: Cache::at(root),
            }
        }
    }

    impl Drop for TestCache {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.cache.root);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::TestCache;
    use super::*;

    const CHECKOUT: &str = "repos/github.com/acme/widget/abc";

    fn package(name: &str, version: &str, path: &str) -> PackageEntry {
        PackageEntry {
            name: name.into(),
            version: version.into(),
            registry: Registry::Npm,
            path: path.into(),
            fetched_at: now_iso(),
            last_used_at: None,
        }
    }

    /// A clean git checkout, so that removal finds no local work in it.
    fn staged_git(cache: &Cache) -> Option<Staging> {
        let staging = cache.stage().unwrap();
        fs::create_dir_all(staging.path()).unwrap();
        for args in [
            &["init", "--quiet"][..],
            &[
                "commit",
                "--quiet",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "x",
            ],
            &["update-ref", "refs/opensrc/source", "HEAD"],
        ] {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .arg("-C")
                .arg(staging.path())
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        }
        Some(staging)
    }

    fn insert_git(cache: &Cache, entry: PackageEntry) {
        let staging = staged_git(cache);
        cache.insert(SourceEntry::Package(entry), staging).unwrap();
    }

    fn after_days(days: i64) -> DateTime<Utc> {
        Utc::now() + TimeDelta::days(days)
    }

    fn staged(cache: &Cache, content: &str) -> Option<Staging> {
        let staging = cache.stage().unwrap();
        fs::create_dir_all(staging.path()).unwrap();
        fs::write(staging.path().join("file"), content).unwrap();
        Some(staging)
    }

    fn insert(cache: &Cache, entry: PackageEntry, content: &str) {
        let staging = staged(cache, content);
        cache.insert(SourceEntry::Package(entry), staging).unwrap();
    }

    #[test]
    fn test_parse_repo_url() {
        let expected = Some(("github.com".into(), "colinhacks".into(), "zod".into()));
        for url in [
            "https://github.com/colinhacks/zod",
            "https://user@github.com/colinhacks/zod.git#main",
            "git@github.com:colinhacks/zod.git",
            "org-123@github.com:colinhacks/zod.git",
            "ssh://git@github.com/colinhacks/zod.git",
        ] {
            assert_eq!(parse_repo_url(url), expected, "{url}");
        }
    }

    #[test]
    fn test_display_name_is_lowercase() {
        assert_eq!(
            get_repo_display_name("https://github.com/Effect-TS/effect"),
            Some("github.com/effect-ts/effect".into())
        );
    }

    #[test]
    fn test_checkout_path_keeps_branches_in_one_directory() {
        let branch = Revision {
            commit: "abc".into(),
            kind: RevisionKind::Branch("feature/x".into()),
        };
        assert_eq!(
            checkout_path("github.com/acme/widget", &branch).unwrap(),
            "repos/github.com/acme/widget/feature%2Fx"
        );
    }

    #[test]
    fn test_paths_outside_the_cache_are_rejected() {
        let revision = Revision::commit("abc");
        assert!(checkout_path("github.com/../..", &revision).is_err());
        assert_eq!(checkout_of("repos/github.com/a/../../x"), None);
        assert_eq!(checkout_of("/repos/github.com/a/b/c"), None);
        assert_eq!(checkout_of("repos/github.com/a/b"), None);
        assert_eq!(checkout_of("repos/github.com/a/b/"), None);
        assert_eq!(checkout_of("repos/./github.com/a/b"), None);
    }

    #[test]
    fn versions_are_kept_side_by_side() {
        let test = TestCache::new("versions");
        insert(&test.cache, package("w", "1.0.0", CHECKOUT), "one");
        let other = "repos/github.com/acme/widget/def";
        insert(&test.cache, package("w", "2.0.0", other), "two");

        let index = test.cache.index().unwrap();
        assert!(index.package(Registry::Npm, "w", "1.0.0").is_some());
        assert!(index.package(Registry::Npm, "w", "2.0.0").is_some());
        assert!(test.cache.absolute(CHECKOUT).join("file").exists());
        assert!(test.cache.absolute(other).join("file").exists());
    }

    #[test]
    fn a_shared_checkout_outlives_one_of_its_packages() {
        let test = TestCache::new("shared");
        insert_git(&test.cache, package("a", "1.0.0", CHECKOUT));
        insert_git(&test.cache, package("b", "2.0.0", CHECKOUT));

        let removed = test
            .cache
            .remove(|p| p.name == "a", |_| false, false)
            .unwrap();
        assert_eq!(removed.checkouts, Vec::<String>::new());
        assert!(test.cache.absolute(CHECKOUT).exists());

        let removed = test
            .cache
            .remove(|p| p.name == "b", |_| false, false)
            .unwrap();
        assert_eq!(removed.checkouts, vec![CHECKOUT.to_string()]);
        assert!(!test.cache.absolute("repos").join("github.com").exists());
    }

    #[test]
    fn unused_clones_are_removed_after_30_days() {
        let test = TestCache::new("expiry");
        insert_git(&test.cache, package("w", "1.0.0", CHECKOUT));

        let removed = test.cache.remove_expired_at(after_days(29)).unwrap();
        assert!(removed.names().is_empty());
        assert!(test.cache.absolute(CHECKOUT).exists());

        let removed = test.cache.remove_expired_at(after_days(31)).unwrap();
        assert_eq!(removed.names(), ["w@1.0.0"]);
        assert!(!test.cache.absolute(CHECKOUT).exists());
        assert!(test.cache.index().unwrap().is_empty());
    }

    #[test]
    fn each_request_restarts_the_timer() {
        let test = TestCache::new("restart");
        let mut old = package("w", "1.0.0", CHECKOUT);
        old.fetched_at = "2020-01-01T00:00:00Z".into();
        insert_git(&test.cache, old);

        test.cache.mark_used(CHECKOUT).unwrap();
        assert!(test.cache.remove_expired().unwrap().names().is_empty());
        assert!(test.cache.absolute(CHECKOUT).exists());
    }

    #[test]
    fn one_recently_used_package_keeps_a_shared_clone() {
        let test = TestCache::new("shared-expiry");
        let mut old = package("a", "1.0.0", CHECKOUT);
        old.fetched_at = "2020-01-01T00:00:00Z".into();
        insert_git(&test.cache, old);
        insert_git(&test.cache, package("b", "1.0.0", CHECKOUT));

        assert!(test.cache.remove_expired().unwrap().names().is_empty());
        assert_eq!(test.cache.index().unwrap().packages.len(), 2);
    }

    #[test]
    fn local_work_is_only_removed_by_force() {
        let test = TestCache::new("local-work");
        insert_git(&test.cache, package("w", "1.0.0", CHECKOUT));
        let path = test.cache.absolute(CHECKOUT);
        fs::write(path.join("notes"), "mine").unwrap();

        let removed = test.cache.remove_expired_at(after_days(31)).unwrap();
        assert!(removed.names().is_empty());
        assert_eq!(removed.kept, vec![path.clone()]);

        let removed = test.cache.remove(|_| true, |_| true, false).unwrap();
        assert_eq!(removed.kept, vec![path.clone()]);
        assert_eq!(test.cache.index().unwrap().packages.len(), 1);
        assert!(path.join("notes").exists());

        test.cache.remove(|_| true, |_| true, true).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_clone_that_cannot_be_checked_is_not_removed() {
        let test = TestCache::new("unchecked");
        insert(&test.cache, package("w", "1.0.0", CHECKOUT), "no git data");
        let removed = test.cache.remove_expired_at(after_days(31)).unwrap();
        assert_eq!(removed.kept.len(), 1);
        assert!(test.cache.absolute(CHECKOUT).exists());
    }

    #[test]
    fn an_unreadable_date_never_expires() {
        let test = TestCache::new("bad-date");
        let mut entry = package("w", "1.0.0", CHECKOUT);
        entry.fetched_at = "yesterday".into();
        insert_git(&test.cache, entry);
        let removed = test.cache.remove_expired_at(after_days(365)).unwrap();
        assert!(removed.names().is_empty());
    }

    #[test]
    fn a_clone_moved_out_is_forgotten_and_complete() {
        let test = TestCache::new("move-out");
        let inside = format!("{CHECKOUT}/packages/w");
        insert(&test.cache, package("w", "1.0.0", &inside), "x");
        insert(&test.cache, package("v", "1.0.0", CHECKOUT), "x");
        let target = test.cache.absolute("kept");

        let path = test.cache.absolute(&inside);
        test.cache.move_out(&path, &target).unwrap();
        assert!(target.join("file").exists());
        assert!(!test.cache.absolute(CHECKOUT).exists());
        assert!(test.cache.index().unwrap().is_empty());
    }

    #[test]
    fn moving_out_never_replaces_or_reaches_outside() {
        let test = TestCache::new("move-out-refused");
        insert(&test.cache, package("w", "1.0.0", CHECKOUT), "x");
        let taken = test.cache.absolute("taken");
        fs::create_dir_all(&taken).unwrap();

        let path = test.cache.absolute(CHECKOUT);
        assert!(test.cache.move_out(&path, &taken).is_err());
        assert!(path.exists());
        assert_eq!(test.cache.index().unwrap().packages.len(), 1);
        assert!(test
            .cache
            .move_out(&std::env::temp_dir(), &test.cache.absolute("x"))
            .is_err());
    }

    #[test]
    fn the_first_of_two_identical_fetches_is_kept() {
        let test = TestCache::new("race");
        let second = staged(&test.cache, "second");
        insert(&test.cache, package("w", "1.0.0", CHECKOUT), "first");
        let entry = SourceEntry::Package(package("w", "1.0.0", CHECKOUT));
        test.cache.insert(entry, second).unwrap();

        let file = test.cache.absolute(CHECKOUT).join("file");
        assert_eq!(fs::read_to_string(file).unwrap(), "first");
        let staging = fs::read_dir(test.cache.absolute(STAGING_DIR)).unwrap();
        assert_eq!(staging.count(), 0);
    }

    #[test]
    fn parallel_inserts_are_all_recorded() {
        let test = TestCache::new("parallel");
        std::thread::scope(|scope| {
            for i in 0..16 {
                let cache = &test.cache;
                scope.spawn(move || {
                    let path = format!("repos/github.com/acme/widget/{i}");
                    insert(cache, package("w", &i.to_string(), &path), "x");
                });
            }
        });
        assert_eq!(test.cache.index().unwrap().packages.len(), 16);
    }

    #[test]
    fn only_old_staging_directories_are_abandoned() {
        let test = TestCache::new("abandoned");
        let staging = staged(&test.cache, "x").unwrap();
        let dir = test.cache.absolute(STAGING_DIR);
        remove_abandoned(&dir, STAGING_MAX_AGE);
        assert!(staging.path().exists());
        remove_abandoned(&dir, Duration::ZERO);
        assert!(!staging.path().exists());
    }

    #[test]
    fn a_corrupt_index_is_backed_up() {
        let test = TestCache::new("corrupt");
        let path = test.cache.absolute(SOURCES_FILE);
        fs::write(&path, "NOT VALID JSON {{{").unwrap();

        assert!(test.cache.index().unwrap().is_empty());
        let backup = fs::read_to_string(path.with_extension("json.bak")).unwrap();
        assert_eq!(backup, "NOT VALID JSON {{{");
    }

    #[test]
    fn an_index_without_repos_is_readable() {
        let test = TestCache::new("valid");
        fs::write(
            test.cache.absolute(SOURCES_FILE),
            r#"{"updatedAt":"2024-01-01T00:00:00Z","packages":[{"name":"zod","version":"3.22.0","registry":"npm","path":"repos/github.com/colinhacks/zod/3.22.0","fetchedAt":"2024-01-01T00:00:00Z"}]}"#,
        )
        .unwrap();
        assert_eq!(test.cache.index().unwrap().packages.len(), 1);
    }
}
