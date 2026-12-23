use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::core::cache::{
    checkout_path, get_repo_display_name, now_iso, Cache, PackageEntry, RepoEntry, SourceEntry,
    Staging,
};
use crate::core::error::{Error, Result};
use crate::core::git::{self, Revision, RevisionKind};
use crate::core::registries::repo::parse_repo_spec;
use crate::core::registries::{
    detect_input_type, parse_package_spec, resolve_package, PackageSpec, Registry, ResolvedPackage,
};
use crate::core::version::detect_installed_version;

/// The outcome of ensuring a package or repo is cached locally.
pub struct FetchOutcome {
    pub path: PathBuf,
    pub name: String,
    pub version: String,
    pub source_label: String,
    pub from_cache: bool,
}

/// Source at an exact revision: already cached, or staged and waiting to be
/// moved into the cache.
struct Checkout {
    /// Where it is, or will be, relative to the cache root.
    relative: String,
    /// Where its files are right now.
    path: PathBuf,
    staging: Option<Staging>,
}

fn log(verbose: bool, msg: &str) {
    if verbose {
        eprintln!("{msg}");
    }
}

fn obtain(
    cache: &Cache,
    display: &str,
    url: &str,
    revision: &Revision,
    verbose: bool,
) -> Result<Checkout> {
    let relative = checkout_path(display, revision)?;
    let path = cache.absolute(&relative);
    if path.exists() {
        return Ok(Checkout {
            relative,
            path,
            staging: None,
        });
    }

    log(verbose, &format!("  → Cloning {revision}..."));
    let staging = cache.stage()?;
    git::checkout(url, revision, staging.path())?;
    Ok(Checkout {
        relative,
        path: staging.path().to_path_buf(),
        staging: Some(staging),
    })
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

/// Obtain the source of exactly this release: the commit the registry
/// recorded, then a tag that names the release. Anything else is an error.
fn obtain_release(
    cache: &Cache,
    package: &ResolvedPackage,
    display: &str,
    url: &str,
    verbose: bool,
) -> Result<Checkout> {
    if let Some(commit) = &package.commit {
        match obtain(cache, display, url, &Revision::commit(commit), verbose) {
            Ok(checkout) => return Ok(checkout),
            Err(e) => log(verbose, &format!("  ⚠ {e}")),
        }
    }

    for revision in git::resolve_tags(url, &package.tag_candidates())? {
        let checkout = obtain(cache, display, url, &revision, verbose)?;
        let RevisionKind::Tag(tag) = &revision.kind else {
            return Ok(checkout);
        };
        match manifest_version(&checkout.path, package) {
            Some(found) if package.is_plain_tag(tag) && found != package.version => {
                log(verbose, &format!("  ⚠ Tag {tag} contains {found}"));
            }
            _ => return Ok(checkout),
        }
    }

    let recorded = match &package.commit {
        Some(commit) => format!("its recorded commit {commit} is not available"),
        None => format!("{} recorded no commit", package.registry.label()),
    };
    Err(Error::VersionNotFound(format!(
        "Could not find the source of {name}@{version} in {url}: {recorded}, and no tag matches \
         that version. If you know the right ref, use `opensrc path {display}@<ref>`.",
        name = package.name,
        version = package.version,
    )))
}

fn cached_package(
    cache: &Cache,
    registry: Registry,
    name: &str,
    version: &str,
) -> Result<Option<FetchOutcome>> {
    Ok(cache
        .index()?
        .package(registry, name, version)
        .map(|entry| FetchOutcome {
            path: cache.absolute(&entry.path),
            name: entry.name.clone(),
            version: entry.version.clone(),
            source_label: registry.label().to_string(),
            from_cache: true,
        })
        .filter(|outcome| outcome.path.exists()))
}

fn ensure_package_cached(
    cache: &Cache,
    spec: &str,
    cwd: &str,
    verbose: bool,
) -> Result<FetchOutcome> {
    let PackageSpec {
        registry,
        name,
        mut version,
    } = parse_package_spec(spec);

    if version.is_none() && registry == Registry::Npm {
        version = detect_installed_version(&name, Path::new(cwd));
    }
    if let Some(version) = &version {
        if let Some(outcome) = cached_package(cache, registry, &name, version)? {
            return Ok(outcome);
        }
    }

    log(
        verbose,
        &format!("Fetching {name} from {}...", registry.label()),
    );
    let package = resolve_package(&PackageSpec {
        registry,
        name,
        version,
    })?;
    // With no version requested, only now is it known which one is wanted.
    if let Some(outcome) = cached_package(cache, registry, &package.name, &package.version)? {
        return Ok(outcome);
    }

    let display = get_repo_display_name(&package.repo_url).ok_or_else(|| {
        Error::Other(format!(
            "Could not parse repository URL: {}",
            package.repo_url
        ))
    })?;
    let url = format!("https://{display}");
    let checkout = obtain_release(cache, &package, &display, &url, verbose)?;

    let path = match package_directory(&checkout.path, &package) {
        dir if dir.is_empty() => checkout.relative,
        dir => format!("{}/{dir}", checkout.relative),
    };
    let entry = PackageEntry {
        name: package.name.clone(),
        version: package.version.clone(),
        registry,
        path: path.clone(),
        fetched_at: now_iso(),
    };
    cache.insert(SourceEntry::Package(entry), checkout.staging)?;

    Ok(FetchOutcome {
        path: cache.absolute(&path),
        name: package.name,
        version: package.version,
        source_label: registry.label().to_string(),
        from_cache: false,
    })
}

fn ensure_repo_cached(cache: &Cache, spec: &str, verbose: bool) -> Result<FetchOutcome> {
    let repo = parse_repo_spec(spec).ok_or_else(|| Error::InvalidRepoSpec(spec.to_string()))?;
    let name = repo.display_name();
    let url = repo.url();
    let cached = |version: &str| -> Result<Option<FetchOutcome>> {
        Ok(cache
            .index()?
            .repo(&name, version)
            .map(|entry| FetchOutcome {
                path: cache.absolute(&entry.path),
                name: entry.name.clone(),
                version: entry.version.clone(),
                source_label: repo.host.clone(),
                from_cache: true,
            })
            .filter(|outcome| outcome.path.exists()))
    };

    if let Some(git_ref) = &repo.git_ref {
        if let Some(outcome) = cached(git_ref)? {
            return Ok(outcome);
        }
    }

    let revision = git::resolve_ref(&url, repo.git_ref.as_deref())?;
    let version = match &revision.kind {
        RevisionKind::Branch(name) | RevisionKind::Tag(name) => name.clone(),
        RevisionKind::Commit => revision.commit.clone(),
    };
    if let Some(outcome) = cached(&version)? {
        if git::head(&outcome.path).is_ok_and(|head| head != revision.commit) {
            eprintln!(
                "Note: this copy of {name} is not at the latest {version}. To update it: \
                 git -C {} pull --ff-only",
                outcome.path.display()
            );
        }
        return Ok(outcome);
    }

    log(verbose, &format!("Fetching {name}..."));
    let checkout = obtain(cache, &name, &url, &revision, verbose)?;
    let entry = RepoEntry {
        name: name.clone(),
        version: version.clone(),
        path: checkout.relative.clone(),
        fetched_at: now_iso(),
    };
    cache.insert(SourceEntry::Repo(entry), checkout.staging)?;

    Ok(FetchOutcome {
        path: cache.absolute(&checkout.relative),
        name,
        version,
        source_label: repo.host,
        from_cache: false,
    })
}

/// Ensure the given spec (package or repo) is cached locally, fetching it if
/// necessary. Returns information about where it ended up on disk.
pub fn ensure_cached(cache: &Cache, spec: &str, cwd: &str, verbose: bool) -> Result<FetchOutcome> {
    if detect_input_type(spec) == "repo" {
        ensure_repo_cached(cache, spec, verbose)
    } else {
        ensure_package_cached(cache, spec, cwd, verbose)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::cache::test_support::TestCache;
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

    fn fetched_version(repo: &TestRepo, package: &ResolvedPackage) -> Result<String> {
        let test = TestCache::new(repo.dir.file_name().unwrap().to_str().unwrap());
        let checkout = obtain_release(&test.cache, package, DISPLAY, &repo.url(), false)?;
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
        let test = TestCache::new("same-version");
        repo.commit("file", "a");
        repo.git(&["tag", "a@1.0.0"]);
        repo.commit("file", "b");
        repo.git(&["tag", "b@1.0.0"]);

        for name in ["a", "b"] {
            let mut package = package("1.0.0", None);
            package.name = name.into();
            package.repo_directory = None;
            let checkout =
                obtain_release(&test.cache, &package, DISPLAY, &repo.url(), false).unwrap();
            let entry = PackageEntry {
                name: name.into(),
                version: "1.0.0".into(),
                registry: Registry::Npm,
                path: checkout.relative.clone(),
                fetched_at: now_iso(),
            };
            test.cache
                .insert(SourceEntry::Package(entry), checkout.staging)
                .unwrap();
            let file = test.cache.absolute(&checkout.relative).join("file");
            assert_eq!(fs::read_to_string(file).unwrap(), name);
        }
    }

    #[test]
    fn package_directory_stays_inside_the_checkout() {
        let test = TestCache::new("package-directory");
        let checkout = test.cache.absolute("checkout");
        fs::create_dir_all(checkout.join("packages/widget")).unwrap();
        fs::create_dir_all(test.cache.absolute("outside")).unwrap();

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
