use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::core::cache::{
    checkout_path, get_repo_display_name, now_iso, Cache, PackageEntry, RepoEntry, SourceEntry,
    Staging,
};
use crate::core::error::{Error, Result};
use crate::core::git::{self, Revision, RevisionKind};
use crate::core::local::{self, LocalClones};
use crate::core::registries::repo::{parse_repo_spec, RepoSpec};
use crate::core::registries::{
    detect_input_type, parse_package_spec, resolve_package, PackageSpec, Registry, ResolvedPackage,
};
use crate::core::version::detect_installed_version;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Fetched,
    Cached,
    /// One of the user's own clones, outside the cache.
    Local,
}

/// Source that is ready to read.
#[derive(Debug)]
pub struct FetchOutcome {
    pub path: PathBuf,
    pub name: String,
    pub version: String,
    pub source_label: String,
    pub origin: Origin,
    /// Something the reader should know about this copy.
    pub note: Option<String>,
}

/// A clone in the user's own directory.
#[derive(Debug)]
pub struct Kept {
    pub path: PathBuf,
    /// It was there already.
    pub was_kept: bool,
}

/// Source at an exact revision.
struct Checkout {
    /// Where its files are right now.
    path: PathBuf,
    /// Its place in the cache. `None` for one of the user's own clones.
    cached: Option<CachedCheckout>,
}

struct CachedCheckout {
    /// Relative to the cache root.
    relative: String,
    /// Set while the files still have to be moved there.
    staging: Option<Staging>,
}

/// The package's directory inside a checkout, or "" when the registry names
/// none or names one that does not exist at this revision.
fn package_directory(checkout: &Path, package: &ResolvedPackage) -> String {
    let Some(dir) = &package.repo_directory else {
        return String::new();
    };
    let parts: Option<Vec<&str>> = Path::new(dir)
        .components()
        .filter(|c| *c != Component::CurDir)
        .map(|c| match c {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect();
    parts
        .map(|parts| parts.join("/"))
        .filter(|dir| checkout.join(dir).is_dir())
        .unwrap_or_default()
}

/// The version in the package's own manifest, when the checkout has a manifest
/// for this package.
fn manifest_version(checkout: &Path, package: &ResolvedPackage) -> Option<String> {
    if package.registry != Registry::Npm {
        return None;
    }
    let dir = checkout.join(package_directory(checkout, package));
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("package.json")).ok()?).ok()?;
    if manifest["name"].as_str()? != package.name {
        return None;
    }
    // Some projects only write the real version while publishing.
    manifest["version"]
        .as_str()
        .filter(|version| !version.starts_with("0.0.0"))
        .map(str::to_string)
}

/// Gets source from the user's own clones, the cache or the network.
pub struct Fetcher {
    cache: Cache,
    local: LocalClones,
    verbose: bool,
}

impl Fetcher {
    pub fn open(verbose: bool) -> Result<Self> {
        Ok(Self {
            cache: Cache::open()?,
            local: LocalClones::open(),
            verbose,
        })
    }

    /// Get the source of a package or repo, fetching it if necessary.
    pub fn ensure(&self, spec: &str, cwd: &str) -> Result<FetchOutcome> {
        if detect_input_type(spec) == "repo" {
            self.ensure_repo(spec)
        } else {
            self.ensure_package(spec, cwd)
        }
    }

    fn log(&self, msg: &str) {
        if self.verbose {
            eprintln!("{msg}");
        }
    }

    fn ensure_package(&self, spec: &str, cwd: &str) -> Result<FetchOutcome> {
        let PackageSpec {
            registry,
            name,
            mut version,
        } = parse_package_spec(spec);

        if version.is_none() && registry == Registry::Npm {
            version = detect_installed_version(&name, Path::new(cwd));
        }
        if let Some(version) = &version {
            if let Some(outcome) = self.cached_package(registry, &name, version)? {
                return Ok(outcome);
            }
        }

        self.log(&format!("Fetching {name} from {}...", registry.label()));
        let package = resolve_package(&PackageSpec {
            registry,
            name,
            version,
        })?;
        // With no version requested, only now is it known which one is wanted.
        if let Some(outcome) = self.cached_package(registry, &package.name, &package.version)? {
            return Ok(outcome);
        }

        let display = get_repo_display_name(&package.repo_url).ok_or_else(|| {
            Error::Other(format!(
                "Could not parse repository URL: {}",
                package.repo_url
            ))
        })?;
        let checkout = self.obtain_release(&package, &display, &format!("https://{display}"))?;
        self.store_package(package, checkout)
    }

    fn store_package(&self, package: ResolvedPackage, checkout: Checkout) -> Result<FetchOutcome> {
        let directory = package_directory(&checkout.path, &package);
        let (path, origin, note) = match checkout.cached {
            None => (
                checkout.path.join(directory),
                Origin::Local,
                Some(local::describe(&checkout.path)),
            ),
            Some(CachedCheckout { relative, staging }) => {
                let path = match directory.as_str() {
                    "" => relative,
                    directory => format!("{relative}/{directory}"),
                };
                let entry = PackageEntry {
                    name: package.name.clone(),
                    version: package.version.clone(),
                    registry: package.registry,
                    path: path.clone(),
                    fetched_at: now_iso(),
                    last_used_at: None,
                };
                self.cache.insert(SourceEntry::Package(entry), staging)?;
                let path = self.cache.absolute(&path);
                let note = self.cache.drift(&path);
                (path, Origin::Fetched, note)
            }
        };
        Ok(FetchOutcome {
            path,
            name: package.name,
            version: package.version,
            source_label: package.registry.label().to_string(),
            origin,
            note,
        })
    }

    fn cached_package(
        &self,
        registry: Registry,
        name: &str,
        version: &str,
    ) -> Result<Option<FetchOutcome>> {
        let index = self.cache.index()?;
        let Some(entry) = index.package(registry, name, version) else {
            return Ok(None);
        };
        Ok(self.use_cached(&entry.path).map(|path| FetchOutcome {
            note: self.cache.drift(&path),
            path,
            name: entry.name.clone(),
            version: entry.version.clone(),
            source_label: registry.label().to_string(),
            origin: Origin::Cached,
        }))
    }

    /// Restart the removal timer of a cached path. `None` if its files are
    /// gone, in which case it has to be fetched again.
    fn use_cached(&self, relative: &str) -> Option<PathBuf> {
        // Reading must still work where the cache cannot be written, such as
        // in an agent's sandbox.
        if let Err(e) = self.cache.mark_used(relative) {
            eprintln!("Warning: could not record that {relative} was used: {e}");
        }
        Some(self.cache.absolute(relative)).filter(|path| path.exists())
    }

    fn ensure_repo(&self, spec: &str) -> Result<FetchOutcome> {
        let repo = parse_repo_spec(spec).ok_or_else(|| Error::InvalidRepoSpec(spec.to_string()))?;
        if let Some(outcome) = self.local_repo(&repo) {
            return Ok(outcome);
        }
        if let Some(git_ref) = &repo.git_ref {
            if let Some(outcome) = self.cached_repo(&repo, git_ref)? {
                return Ok(outcome);
            }
        }
        self.fetch_repo(&repo, &repo.url())
    }

    fn fetch_repo(&self, repo: &RepoSpec, url: &str) -> Result<FetchOutcome> {
        let name = repo.display_name();
        let revision = git::resolve_ref(url, repo.git_ref.as_deref())?;
        let version = match &revision.kind {
            RevisionKind::Branch(name) | RevisionKind::Tag(name) => name.clone(),
            RevisionKind::Commit => revision.commit.clone(),
        };
        if let Some(mut outcome) = self.cached_repo(repo, &version)? {
            let behind = git::head(&outcome.path).is_ok_and(|head| head != revision.commit);
            if outcome.note.is_none() && behind {
                outcome.note = Some(format!(
                    "This copy of {name} is not at the latest {version}. To update it: \
                     git -C {} pull --ff-only",
                    outcome.path.display()
                ));
            }
            return Ok(outcome);
        }

        self.log(&format!("Fetching {name}..."));
        let checkout = self.obtain(&name, url, &revision)?;
        let (path, origin, note) = match checkout.cached {
            None => {
                let note = local::describe(&checkout.path);
                (checkout.path, Origin::Local, Some(note))
            }
            Some(CachedCheckout { relative, staging }) => {
                let path = self.cache.absolute(&relative);
                let entry = RepoEntry {
                    name: name.clone(),
                    version: version.clone(),
                    path: relative,
                    fetched_at: now_iso(),
                    last_used_at: None,
                };
                self.cache.insert(SourceEntry::Repo(entry), staging)?;
                let note = self.cache.drift(&path);
                (path, Origin::Fetched, note)
            }
        };
        Ok(FetchOutcome {
            path,
            name,
            version,
            source_label: repo.host.clone(),
            origin,
            note,
        })
    }

    /// The user's own clone, when no ref is requested or it is on that branch.
    fn local_repo(&self, repo: &RepoSpec) -> Option<FetchOutcome> {
        let name = repo.display_name();
        let path = self.local.find(&name)?;
        let branch = git::current_branch(&path);
        if repo.git_ref.is_some() && repo.git_ref != branch {
            return None;
        }
        Some(FetchOutcome {
            version: branch.or_else(|| git::head(&path).ok())?,
            note: Some(local::describe(&path)),
            path,
            name,
            source_label: repo.host.clone(),
            origin: Origin::Local,
        })
    }

    fn cached_repo(&self, repo: &RepoSpec, version: &str) -> Result<Option<FetchOutcome>> {
        let index = self.cache.index()?;
        let Some(entry) = index.repo(&repo.display_name(), version) else {
            return Ok(None);
        };
        Ok(self.use_cached(&entry.path).map(|path| FetchOutcome {
            note: self.cache.drift(&path),
            path,
            name: entry.name.clone(),
            version: entry.version.clone(),
            source_label: repo.host.clone(),
            origin: Origin::Cached,
        }))
    }

    /// Move a source into the user's own clones, fetching it if necessary, so
    /// it is never removed automatically.
    pub fn keep(&self, spec: &str, cwd: &str, name: Option<&str>) -> Result<Kept> {
        let dir = self.local.dir().ok_or_else(|| {
            Error::Other("There is no directory to keep clones in. Set OPENSRC_LOCAL_DIR.".into())
        })?;
        if !dir.is_dir() {
            return Err(Error::Other(format!("{} does not exist", dir.display())));
        }

        let outcome = self.ensure(spec, cwd)?;
        if outcome.origin == Origin::Local {
            return Ok(Kept {
                path: outcome.path,
                was_kept: true,
            });
        }

        let name = match name {
            Some(name) => name.to_string(),
            None => self.cache.repo_name(&outcome.path)?,
        };
        let mut parts = Path::new(&name).components();
        if !matches!(
            (parts.next(), parts.next()),
            (Some(Component::Normal(_)), None)
        ) {
            return Err(Error::Other(format!("Invalid folder name: {name}")));
        }
        let path = dir.join(&name);
        if path.exists() {
            return Err(Error::Other(format!(
                "{} already exists. Choose another folder with --name.",
                path.display()
            )));
        }
        self.cache.move_out(&outcome.path, &path)?;
        Ok(Kept {
            path,
            was_kept: false,
        })
    }

    /// Obtain the source of exactly this release: the commit the registry
    /// recorded, then a tag that names the release. Anything else is an error.
    fn obtain_release(
        &self,
        package: &ResolvedPackage,
        display: &str,
        url: &str,
    ) -> Result<Checkout> {
        if let Some(commit) = &package.commit {
            match self.obtain(display, url, &Revision::commit(commit)) {
                Ok(checkout) => return Ok(checkout),
                Err(e) => self.log(&format!("  ⚠ {e}")),
            }
        }

        for revision in git::resolve_tags(url, &package.tag_candidates())? {
            let checkout = self.obtain(display, url, &revision)?;
            let RevisionKind::Tag(tag) = &revision.kind else {
                return Ok(checkout);
            };
            match manifest_version(&checkout.path, package) {
                Some(found) if package.is_plain_tag(tag) && found != package.version => {
                    self.log(&format!("  ⚠ Tag {tag} contains {found}"));
                }
                _ => return Ok(checkout),
            }
        }

        let recorded = match &package.commit {
            Some(commit) => format!("its recorded commit {commit} is not available"),
            None => format!("{} recorded no commit", package.registry.label()),
        };
        Err(Error::VersionNotFound(format!(
            "Could not find the source of {name}@{version} in {url}: {recorded}, and no tag \
             matches that version. If you know the right ref, use `opensrc path {display}@<ref>`.",
            name = package.name,
            version = package.version,
        )))
    }

    /// Obtain exactly `revision`: from the user's own clone if it is there and
    /// unmodified, from the cache, or by cloning.
    fn obtain(&self, display: &str, url: &str, revision: &Revision) -> Result<Checkout> {
        if let Some(path) = self.local.find(display) {
            let matches = git::head(&path).is_ok_and(|head| head == revision.commit);
            if matches && git::is_unmodified(&path) {
                return Ok(Checkout { path, cached: None });
            }
        }

        let relative = checkout_path(display, revision)?;
        let path = self.cache.absolute(&relative);
        if path.exists() {
            return Ok(Checkout {
                path,
                cached: Some(CachedCheckout {
                    relative,
                    staging: None,
                }),
            });
        }

        self.log(&format!("  → Cloning {revision}..."));
        let staging = self.cache.stage()?;
        git::checkout(url, revision, staging.path())?;
        Ok(Checkout {
            path: staging.path().to_path_buf(),
            cached: Some(CachedCheckout {
                relative,
                staging: Some(staging),
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::git::test_support::TestRepo;

    const DISPLAY: &str = "github.com/acme/widget";

    fn package(version: &str, commit: Option<String>) -> ResolvedPackage {
        ResolvedPackage {
            registry: Registry::Npm,
            name: "@acme/widget".into(),
            version: version.into(),
            repo_url: String::new(),
            repo_directory: Some("packages/widget".into()),
            commit,
        }
    }

    fn release(repo: &TestRepo, version: &str) -> String {
        repo.commit(
            "packages/widget/package.json",
            &format!(r#"{{"name":"@acme/widget","version":"{version}"}}"#),
        )
    }

    /// A fetcher whose cache and local clones live beside the test repository.
    fn fetcher(repo: &TestRepo) -> Fetcher {
        Fetcher {
            cache: Cache::at(repo.dir.join("cache")),
            local: LocalClones::at(Some(repo.dir.join("local"))),
            verbose: false,
        }
    }

    /// Clone the test repository the way a user would, with a GitHub origin.
    fn local_clone(repo: &TestRepo) -> PathBuf {
        let path = repo.dir.join("local/widget");
        let revision = git::resolve_ref(&repo.url(), None).unwrap();
        git::checkout(&repo.url(), &revision, &path).unwrap();
        let config = path.join(".git/config");
        let content = fs::read_to_string(&config).unwrap();
        let github = "git@github.com:Acme/Widget.git";
        fs::write(&config, content.replace(&repo.url(), github)).unwrap();
        path
    }

    fn fetched_version(repo: &TestRepo, package: &ResolvedPackage) -> Result<String> {
        let checkout = fetcher(repo).obtain_release(package, DISPLAY, &repo.url())?;
        Ok(manifest_version(&checkout.path, package).unwrap())
    }

    #[test]
    fn recorded_commit_wins_over_a_moved_tag() {
        let repo = TestRepo::new("release-commit");
        let commit = release(&repo, "1.0.0");
        release(&repo, "2.0.0");
        repo.git(&["tag", "v1.0.0"]);

        let package = package("1.0.0", Some(commit));
        assert_eq!(fetched_version(&repo, &package).unwrap(), "1.0.0");
    }

    #[test]
    fn unavailable_commit_falls_back_to_the_tag() {
        let repo = TestRepo::new("release-lost-commit");
        release(&repo, "1.0.0");
        repo.git(&["tag", "@acme/widget@1.0.0"]);
        release(&repo, "2.0.0");

        let missing = "1234567890123456789012345678901234567890".to_string();
        let package = package("1.0.0", Some(missing));
        assert_eq!(fetched_version(&repo, &package).unwrap(), "1.0.0");
    }

    #[test]
    fn plain_tag_of_a_sibling_package_is_rejected() {
        let repo = TestRepo::new("release-sibling");
        release(&repo, "7.0.0");
        repo.git(&["tag", "v1.0.0"]);

        let error = fetched_version(&repo, &package("1.0.0", None)).unwrap_err();
        assert!(matches!(error, Error::VersionNotFound(_)), "{error}");
    }

    #[test]
    fn unknown_version_is_an_error_not_the_default_branch() {
        let repo = TestRepo::new("release-missing");
        release(&repo, "2.0.0");

        let error = fetched_version(&repo, &package("1.0.0", None)).unwrap_err();
        assert!(error.to_string().contains("@acme/widget@1.0.0"), "{error}");
    }

    #[test]
    fn packages_sharing_only_a_version_number_get_their_own_source() {
        let repo = TestRepo::new("release-same-version");
        repo.commit("file", "a");
        repo.git(&["tag", "a@1.0.0"]);
        repo.commit("file", "b");
        repo.git(&["tag", "b@1.0.0"]);

        let fetcher = fetcher(&repo);
        for name in ["a", "b"] {
            let mut package = package("1.0.0", None);
            package.name = name.into();
            let checkout = fetcher
                .obtain_release(&package, DISPLAY, &repo.url())
                .unwrap();
            let outcome = fetcher.store_package(package, checkout).unwrap();
            let content = fs::read_to_string(outcome.path.join("file")).unwrap();
            assert_eq!(content, name);
        }
    }

    #[test]
    fn a_local_clone_is_used_when_no_ref_is_requested() {
        let repo = TestRepo::new("local-default");
        repo.commit("file", "one");
        let clone = local_clone(&repo);

        let outcome = fetcher(&repo).ensure("acme/widget", ".").unwrap();
        assert_eq!(outcome.path, clone);
        assert_eq!(outcome.version, "trunk");
        assert_eq!(outcome.origin, Origin::Local);
        assert!(outcome.note.unwrap().contains("branch trunk"));
    }

    #[test]
    fn a_local_clone_is_used_only_at_the_requested_version() {
        let repo = TestRepo::new("local-version");
        let old = release(&repo, "1.0.0");
        let new = release(&repo, "2.0.0");
        let clone = local_clone(&repo);
        let fetcher = fetcher(&repo);
        let get = |version: &str, commit: &str| {
            let package = package(version, Some(commit.to_string()));
            let checkout = fetcher
                .obtain_release(&package, DISPLAY, &repo.url())
                .unwrap();
            fetcher.store_package(package, checkout).unwrap()
        };

        let current = get("2.0.0", &new);
        assert_eq!(current.origin, Origin::Local);
        assert_eq!(current.path, clone.join("packages/widget"));

        let previous = get("1.0.0", &old);
        assert_eq!(previous.origin, Origin::Fetched);
        assert!(!previous.path.starts_with(&clone));
        assert_eq!(git::head(&clone).unwrap(), new);

        // Edited files are no longer that version.
        fs::write(clone.join("packages/widget/package.json"), "{}").unwrap();
        assert_eq!(get("2.0.0", &new).origin, Origin::Fetched);
    }

    #[test]
    fn another_ref_than_the_local_branch_is_fetched() {
        let repo = TestRepo::new("local-other-ref");
        repo.commit("file", "one");
        repo.git(&["tag", "v1"]);
        repo.commit("file", "two");
        let clone = local_clone(&repo);
        let fetcher = fetcher(&repo);

        let spec = parse_repo_spec("acme/widget@v1").unwrap();
        assert!(fetcher.local_repo(&spec).is_none());
        let outcome = fetcher.fetch_repo(&spec, &repo.url()).unwrap();
        assert_eq!(outcome.origin, Origin::Fetched);
        assert!(!outcome.path.starts_with(&clone));
        assert_eq!(
            fs::read_to_string(outcome.path.join("file")).unwrap(),
            "one"
        );
    }

    #[test]
    fn a_cached_branch_that_is_behind_says_so() {
        let repo = TestRepo::new("behind");
        repo.commit("file", "one");
        let fetcher = fetcher(&repo);
        let spec = parse_repo_spec("acme/widget").unwrap();
        let get = || fetcher.fetch_repo(&spec, &repo.url()).unwrap();

        assert_eq!(get().origin, Origin::Fetched);
        assert_eq!(get().note, None);
        repo.commit("file", "two");
        let outcome = get();
        assert_eq!(outcome.origin, Origin::Cached);
        assert!(outcome.note.unwrap().contains("not at the latest trunk"));
    }

    #[test]
    fn a_cached_copy_that_was_changed_says_so() {
        let repo = TestRepo::new("drift");
        let first = repo.commit("file", "one");
        repo.commit("file", "two");
        let fetcher = fetcher(&repo);
        for (spec, detach) in [
            ("acme/widget@trunk", true),
            (&format!("acme/widget@{first}"), false),
        ] {
            let spec = parse_repo_spec(spec).unwrap();
            let outcome = fetcher.fetch_repo(&spec, &repo.url()).unwrap();
            assert_eq!(outcome.note, None);
            let git = |args: &[&str]| {
                let status = std::process::Command::new("git")
                    .arg("-C")
                    .arg(&outcome.path)
                    .args(args)
                    .status();
                assert!(status.unwrap().success());
            };
            let note = || fetcher.fetch_repo(&spec, &repo.url()).unwrap().note;

            fs::write(outcome.path.join("file"), "edited").unwrap();
            assert!(note().unwrap().contains("local changes"));
            git(&["checkout", "--quiet", "--", "file"]);
            assert_eq!(note(), None);

            if detach {
                git(&["checkout", "--quiet", "--detach"]);
                assert!(note().unwrap().contains("switched away"));
            }
        }
    }

    #[test]
    fn a_kept_source_is_then_found_as_a_local_clone() {
        let repo = TestRepo::new("keep");
        repo.commit("file", "one");
        fs::create_dir_all(repo.dir.join("local")).unwrap();
        let fetcher = fetcher(&repo);
        let spec = parse_repo_spec("acme/widget@trunk").unwrap();
        fetcher.fetch_repo(&spec, &repo.url()).unwrap();

        let kept = fetcher.keep("acme/widget@trunk", ".", None).unwrap();
        assert_eq!(kept.path, repo.dir.join("local/widget"));
        assert!(!kept.was_kept);
        assert!(kept.path.join("file").exists());
        assert!(fetcher.cache.index().unwrap().is_empty());
    }

    #[test]
    fn keeping_never_replaces_a_folder_or_leaves_the_directory() {
        let repo = TestRepo::new("keep-refused");
        repo.commit("file", "one");
        fs::create_dir_all(repo.dir.join("local/widget")).unwrap();
        let fetcher = fetcher(&repo);
        let spec = parse_repo_spec("acme/widget@trunk").unwrap();
        let cached = fetcher.fetch_repo(&spec, &repo.url()).unwrap().path;

        for name in [None, Some("../escape"), Some("/tmp/escape"), Some("")] {
            let result = fetcher.keep("acme/widget@trunk", ".", name);
            assert!(result.is_err(), "{name:?}");
            assert!(cached.exists());
        }
        let kept = fetcher.keep("acme/widget@trunk", ".", Some("widget-2"));
        assert_eq!(kept.unwrap().path, repo.dir.join("local/widget-2"));
    }

    #[test]
    fn package_directory_stays_inside_the_checkout() {
        let repo = TestRepo::new("package-directory");
        let checkout = repo.dir.join("checkout");
        fs::create_dir_all(checkout.join("packages/widget")).unwrap();
        fs::create_dir_all(repo.dir.join("outside")).unwrap();

        for (dir, expected) in [
            ("./packages/widget/", "packages/widget"),
            ("packages/moved", ""),
            ("../outside", ""),
        ] {
            let mut package = package("1.0.0", None);
            package.repo_directory = Some(dir.into());
            assert_eq!(package_directory(&checkout, &package), expected, "{dir}");
        }
    }
}
