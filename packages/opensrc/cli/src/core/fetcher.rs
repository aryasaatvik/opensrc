use std::fs;
use std::path::{Path, PathBuf};

use crate::core::cache::{
    get_absolute_path, get_package_info, get_repo_display_name, get_repo_info, get_repo_path,
    get_repo_relative_path, list_sources, now_iso, write_sources, PackageEntry, RepoEntry,
};
use crate::core::error::{Error, Result};
use crate::core::git::{
    checkout, remove_git_dir, resolve_ref, resolve_tags, Revision, RevisionKind,
};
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

fn log(verbose: bool, msg: &str) {
    if verbose {
        eprintln!("{msg}");
    }
}

/// The version in the package's own manifest, when the checkout has a manifest
/// for this package.
fn manifest_version(checkout: &Path, package: &ResolvedPackage) -> Option<String> {
    if package.registry != Registry::Npm {
        return None;
    }
    let dir = checkout.join(package.repo_directory.as_deref().unwrap_or(""));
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

/// Check out the source of exactly this release: the commit the registry
/// recorded, then a tag that names the release. Anything else is an error.
fn checkout_release(
    package: &ResolvedPackage,
    url: &str,
    target: &Path,
    verbose: bool,
) -> Result<()> {
    if let Some(commit) = &package.commit {
        let revision = Revision::commit(commit);
        log(verbose, &format!("  → Cloning {revision}..."));
        match checkout(url, &revision, target) {
            Ok(()) => return Ok(()),
            Err(e) => log(verbose, &format!("  ⚠ {e}")),
        }
    }

    for revision in resolve_tags(url, &package.tag_candidates())? {
        log(verbose, &format!("  → Cloning {revision}..."));
        checkout(url, &revision, target)?;
        let RevisionKind::Tag(tag) = &revision.kind else {
            return Ok(());
        };
        match manifest_version(target, package) {
            Some(found) if package.is_plain_tag(tag) && found != package.version => {
                log(verbose, &format!("  ⚠ Tag {tag} contains {found}"));
                fs::remove_dir_all(target)?;
            }
            _ => return Ok(()),
        }
    }

    let recorded = match &package.commit {
        Some(commit) => format!("its recorded commit {commit} is not available"),
        None => format!("{} recorded no commit", package.registry.label()),
    };
    Err(Error::VersionNotFound(format!(
        "Could not find the source of {name}@{version} in {url}: {recorded}, and no tag matches \
         that version. If you know the right ref, use `opensrc path {repo}@<ref>`.",
        name = package.name,
        version = package.version,
        repo = url.trim_start_matches("https://"),
    )))
}

/// Returns the package's source directory, relative to the cache root.
fn fetch_package(package: &ResolvedPackage, verbose: bool) -> Result<String> {
    let display = get_repo_display_name(&package.repo_url).ok_or_else(|| {
        Error::Other(format!(
            "Could not parse repository URL: {}",
            package.repo_url
        ))
    })?;

    let target = get_repo_path(&display, &package.version)?;
    if !target.exists() {
        checkout_release(package, &format!("https://{display}"), &target, verbose)?;
        remove_git_dir(&target);
    }

    let checkout = get_repo_relative_path(&display, &package.version);
    Ok(match &package.repo_directory {
        Some(dir) => format!("{checkout}/{dir}"),
        None => checkout,
    })
}

fn ensure_package_cached(spec: &str, cwd: &str, verbose: bool) -> Result<FetchOutcome> {
    let parsed = parse_package_spec(spec);
    let registry = parsed.registry;
    let name = parsed.name.clone();
    let mut version = parsed.version.clone();

    if let Some(ref v) = version {
        if let Some(existing) = get_package_info(&name, registry)? {
            if existing.version == *v {
                return Ok(FetchOutcome {
                    path: get_absolute_path(&existing.path)?,
                    name: existing.name,
                    version: existing.version,
                    source_label: registry.label().to_string(),
                    from_cache: true,
                });
            }
        }
    }

    if version.is_none() && registry == Registry::Npm {
        let detected = detect_installed_version(&name, &PathBuf::from(cwd));
        if let Some(v) = detected {
            version = Some(v.clone());
            if let Some(existing) = get_package_info(&name, registry)? {
                if existing.version == v {
                    return Ok(FetchOutcome {
                        path: get_absolute_path(&existing.path)?,
                        name: existing.name,
                        version: existing.version,
                        source_label: registry.label().to_string(),
                        from_cache: true,
                    });
                }
            }
        }
    }

    log(
        verbose,
        &format!("Fetching {name} from {}...", registry.label()),
    );

    let pkg_spec = PackageSpec {
        registry,
        name: name.clone(),
        version,
    };
    let resolved = resolve_package(&pkg_spec)?;
    let relative_path = fetch_package(&resolved, verbose)?;

    let (mut packages, repos) = list_sources()?;
    let entry = PackageEntry {
        name: resolved.name.clone(),
        version: resolved.version.clone(),
        registry,
        path: relative_path.clone(),
        fetched_at: now_iso(),
    };
    if let Some(idx) = packages
        .iter()
        .position(|p| p.name == entry.name && p.registry == entry.registry)
    {
        packages[idx] = entry.clone();
    } else {
        packages.push(entry.clone());
    }
    write_sources(packages, repos)?;

    Ok(FetchOutcome {
        path: get_absolute_path(&relative_path)?,
        name: resolved.name,
        version: resolved.version,
        source_label: registry.label().to_string(),
        from_cache: false,
    })
}

fn ensure_repo_cached(spec: &str, verbose: bool) -> Result<FetchOutcome> {
    let repo_spec =
        parse_repo_spec(spec).ok_or_else(|| Error::InvalidRepoSpec(spec.to_string()))?;

    let display = repo_spec.display_name();

    if let Some(ref r) = repo_spec.git_ref {
        if let Some(existing) = get_repo_info(&display)? {
            if existing.version == *r {
                return Ok(FetchOutcome {
                    path: get_absolute_path(&existing.path)?,
                    name: existing.name,
                    version: existing.version,
                    source_label: repo_spec.host.clone(),
                    from_cache: true,
                });
            }
        }
    }

    log(
        verbose,
        &format!("Fetching {}/{}...", repo_spec.owner, repo_spec.repo),
    );
    let url = repo_spec.url();
    let revision = resolve_ref(&url, repo_spec.git_ref.as_deref())?;
    let version = match (&repo_spec.git_ref, &revision.kind) {
        (Some(git_ref), _) => git_ref.clone(),
        (None, RevisionKind::Branch(name)) => name.clone(),
        (None, _) => revision.commit.clone(),
    };
    let target = get_repo_path(&display, &version)?;
    if !target.exists() {
        log(verbose, &format!("  → Cloning {revision}..."));
        checkout(&url, &revision, &target)?;
        remove_git_dir(&target);
    }
    let relative_path = get_repo_relative_path(&display, &version);

    let (packages, mut repos) = list_sources()?;
    let entry = RepoEntry {
        name: display.clone(),
        version: version.clone(),
        path: relative_path.clone(),
        fetched_at: now_iso(),
    };
    if let Some(idx) = repos.iter().position(|r| r.name == entry.name) {
        repos[idx] = entry.clone();
    } else {
        repos.push(entry.clone());
    }
    write_sources(packages, repos)?;

    Ok(FetchOutcome {
        path: get_absolute_path(&relative_path)?,
        name: display,
        version,
        source_label: repo_spec.host,
        from_cache: false,
    })
}

/// Ensure the given spec (package or repo) is cached locally, fetching it if
/// necessary. Returns information about where it ended up on disk.
pub fn ensure_cached(spec: &str, cwd: &str, verbose: bool) -> Result<FetchOutcome> {
    if detect_input_type(spec) == "repo" {
        ensure_repo_cached(spec, verbose)
    } else {
        ensure_package_cached(spec, cwd, verbose)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::git::test_support::TestRepo;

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
        let target = repo.dir.join("clone");
        checkout_release(package, &repo.url(), &target, false)?;
        Ok(manifest_version(&target, package).unwrap())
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
        assert!(!repo.dir.join("clone").exists());
    }

    #[test]
    fn unknown_version_is_an_error_not_the_default_branch() {
        let repo = TestRepo::new("release-missing");
        release(&repo, "2.0.0");

        let error = fetched_version(&repo, &package("1.0.0", None)).unwrap_err();
        assert!(error.to_string().contains("@acme/widget@1.0.0"), "{error}");
        assert!(!repo.dir.join("clone").exists());
    }
}
