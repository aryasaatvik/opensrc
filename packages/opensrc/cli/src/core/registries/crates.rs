use std::io::Write;
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::core::error::{Error, Result};

use super::{Registry, ResolvedPackage};

const CRATES_API: &str = "https://crates.io/api/v1";

#[derive(Deserialize)]
struct CrateInfo {
    max_version: String,
    repository: Option<String>,
    homepage: Option<String>,
}

#[derive(Deserialize)]
struct CrateResponse {
    #[serde(rename = "crate")]
    krate: CrateInfo,
}

// Only used to validate the version exists
#[derive(Deserialize)]
#[allow(dead_code)]
struct CrateVersionResponse {
    version: serde_json::Value,
}

/// What `cargo publish` records about the commit a crate was packaged from.
#[derive(Deserialize)]
struct CargoVcsInfo {
    git: CargoVcsGit,
    path_in_vcs: Option<String>,
}

#[derive(Deserialize)]
struct CargoVcsGit {
    sha1: String,
}

pub fn parse_crates_spec(spec: &str) -> (String, Option<String>) {
    if let Some(at_idx) = spec.rfind('@') {
        if at_idx > 0 {
            return (
                spec[..at_idx].trim().to_string(),
                Some(spec[at_idx + 1..].trim().to_string()),
            );
        }
    }
    (spec.trim().to_string(), None)
}

fn fetch_crate_info(name: &str) -> Result<CrateResponse> {
    let url = format!("{CRATES_API}/crates/{name}");

    let client = super::http_client();
    let resp = client
        .get(&url)
        .header("Accept", "application/json")
        .send()?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(Error::PackageNotFound {
            name: name.to_string(),
            registry: "crates.io".to_string(),
        });
    }
    if !resp.status().is_success() {
        return Err(Error::HttpStatus {
            context: "crate info".to_string(),
            status: resp.status().to_string(),
        });
    }

    Ok(resp.json()?)
}

fn verify_crate_version(name: &str, version: &str) -> Result<()> {
    let url = format!("{CRATES_API}/crates/{name}/{version}");

    let client = super::http_client();
    let resp = client
        .get(&url)
        .header("Accept", "application/json")
        .send()?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(Error::VersionNotFound(format!(
            "Version \"{version}\" not found for crate \"{name}\""
        )));
    }
    if !resp.status().is_success() {
        return Err(Error::HttpStatus {
            context: "crate version info".to_string(),
            status: resp.status().to_string(),
        });
    }

    let _: CrateVersionResponse = resp.json()?;
    Ok(())
}

/// Read `.cargo_vcs_info.json` out of the published crate. Crates packaged
/// outside git have none, and those are resolved by tag instead.
fn fetch_vcs_info(name: &str, version: &str) -> Option<CargoVcsInfo> {
    let url = format!("https://static.crates.io/crates/{name}/{name}-{version}.crate");
    let archive = super::http_client()
        .get(&url)
        .send()
        .ok()?
        .error_for_status()
        .ok()?
        .bytes()
        .ok()?;

    let mut tar = Command::new("tar")
        .args(["-xzOf", "-"])
        .arg(format!("{name}-{version}/.cargo_vcs_info.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // tar may stop reading once it has the file, so a broken pipe is expected.
    let _ = tar.stdin.take()?.write_all(&archive);
    let output = tar.wait_with_output().ok()?;
    serde_json::from_slice(&output.stdout).ok()
}

use super::{is_git_repo_url, normalize_repo_url};

fn extract_repo_url(krate: &CrateInfo) -> Option<String> {
    if let Some(ref repo) = krate.repository {
        if is_git_repo_url(repo) {
            return Some(normalize_repo_url(repo));
        }
    }
    if let Some(ref hp) = krate.homepage {
        if is_git_repo_url(hp) {
            return Some(normalize_repo_url(hp));
        }
    }
    None
}

pub fn resolve_crate(name: &str, version: Option<&str>) -> Result<ResolvedPackage> {
    let info = fetch_crate_info(name)?;

    let resolved_version = match version {
        Some(v) => {
            verify_crate_version(name, v)?;
            v.to_string()
        }
        None => info.krate.max_version.clone(),
    };

    let repo_url = extract_repo_url(&info.krate).ok_or_else(|| {
        Error::NoRepoUrl(format!(
            "No repository URL found for \"{name}@{resolved_version}\". \
             This crate may not have its source published."
        ))
    })?;

    let vcs = fetch_vcs_info(name, &resolved_version);

    Ok(ResolvedPackage {
        registry: Registry::Crates,
        name: name.to_string(),
        version: resolved_version,
        repo_url,
        repo_directory: vcs
            .as_ref()
            .and_then(|vcs| vcs.path_in_vcs.clone())
            .filter(|path| !path.is_empty()),
        commit: vcs
            .map(|vcs| vcs.git.sha1)
            .filter(|sha| super::is_commit_hash(sha)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_crates_spec_simple() {
        let (name, version) = parse_crates_spec("serde");
        assert_eq!(name, "serde");
        assert_eq!(version, None);
    }

    #[test]
    fn test_parse_crates_spec_with_version() {
        let (name, version) = parse_crates_spec("serde@1.0.200");
        assert_eq!(name, "serde");
        assert_eq!(version, Some("1.0.200".into()));
    }
}
