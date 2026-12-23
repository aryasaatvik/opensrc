use crate::core::cache::Cache;
use crate::core::error::Result;
use crate::core::registries::Registry;

pub fn run(
    clean_packages_flag: bool,
    clean_repos_flag: bool,
    registry: Option<Registry>,
    force: bool,
) -> Result<()> {
    let clean_packages = clean_packages_flag || !clean_repos_flag;
    let clean_repos = clean_repos_flag || (!clean_packages_flag && registry.is_none());

    let removed = Cache::open()?.remove(
        |p| clean_packages && registry.is_none_or(|r| p.registry == r),
        |_| clean_repos,
        force,
    )?;
    let (packages, repos) = (removed.packages.len(), removed.repos.len());

    if clean_packages {
        if let Some(reg) = registry {
            println!("✓ Removed {packages} {} package(s)", reg.label());
        } else if packages > 0 {
            println!("✓ Removed {packages} package(s)");
        } else {
            println!("No packages to remove");
        }
    }

    if clean_repos {
        if repos > 0 {
            println!("✓ Removed {repos} repo(s)");
        } else {
            println!("No repos to remove");
        }
    }

    super::print_kept(&removed);
    println!("\nCleaned {} source(s)", packages + repos);
    Ok(())
}
