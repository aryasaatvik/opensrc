use crate::core::cache::{expires_at, Cache};
use crate::core::error::Result;
use crate::core::registries::Registry;

pub fn run(json: bool) -> Result<()> {
    let cache = Cache::open()?;
    let index = cache.index()?;

    if json {
        println!("{}", serde_json::to_string_pretty(&index)?);
        return Ok(());
    }

    if index.is_empty() {
        println!("No sources cached yet.");
        println!("\nUse `opensrc fetch <package>` to cache source code for a package.");
        println!("Use `opensrc fetch <owner>/<repo>` to cache a GitHub repository.");
        println!("\nSupported registries:");
        println!("  • npm:      opensrc fetch zod, opensrc fetch npm:react");
        println!("  • PyPI:     opensrc fetch pypi:requests");
        println!("  • crates:   opensrc fetch crates:serde");
        return Ok(());
    }

    let (packages, repos) = (index.packages, index.repos);
    let registries = [Registry::Npm, Registry::PyPI, Registry::Crates];
    let mut displayed_packages = false;

    for registry in &registries {
        let pkgs: Vec<_> = packages
            .iter()
            .filter(|p| p.registry == *registry)
            .collect();
        if pkgs.is_empty() {
            continue;
        }

        if displayed_packages {
            println!();
        }

        println!("{} Packages:\n", registry.label());
        displayed_packages = true;

        for pkg in &pkgs {
            let date = format_date(&pkg.fetched_at);
            println!("  {}@{}", pkg.name, pkg.version);
            println!("    Path: {}", cache.absolute(&pkg.path).display());
            println!("    Fetched: {date}");
            print_expiry(&pkg.fetched_at, pkg.last_used_at.as_deref());
            println!();
        }
    }

    if !repos.is_empty() {
        if displayed_packages {
            println!();
        }
        println!("Repositories:\n");

        for repo in &repos {
            let date = format_date(&repo.fetched_at);
            println!("  {}@{}", repo.name, repo.version);
            println!("    Path: {}", cache.absolute(&repo.path).display());
            println!("    Fetched: {date}");
            print_expiry(&repo.fetched_at, repo.last_used_at.as_deref());
            println!();
        }
    }

    // Summary
    let mut parts = Vec::new();
    let mut registry_parts = Vec::new();
    for registry in &registries {
        let count = packages.iter().filter(|p| p.registry == *registry).count();
        if count > 0 {
            registry_parts.push(format!("{count} {}", registry.label()));
        }
    }

    if !packages.is_empty() {
        if registry_parts.is_empty() {
            parts.push(format!("{} package(s)", packages.len()));
        } else {
            parts.push(format!(
                "{} package(s) ({})",
                packages.len(),
                registry_parts.join(", ")
            ));
        }
    }

    if !repos.is_empty() {
        parts.push(format!("{} repo(s)", repos.len()));
    }

    println!("Total: {}", parts.join(", "));

    Ok(())
}

fn print_expiry(fetched_at: &str, last_used_at: Option<&str>) {
    let Some(expires) = expires_at(fetched_at, last_used_at) else {
        return;
    };
    // Whatever is past its date and still here was left alone for a reason.
    if expires < chrono::Utc::now() {
        println!("    Expired: kept, because it may hold local changes");
    } else {
        println!("    Expires: {} if unused", expires.format("%b %d, %Y"));
    }
}

fn format_date(iso: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|dt| dt.format("%b %d, %Y").to_string())
        .unwrap_or_else(|_| iso.to_string())
}
