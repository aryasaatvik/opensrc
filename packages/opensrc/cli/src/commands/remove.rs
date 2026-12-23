use crate::core::cache::{Cache, Removed};
use crate::core::error::{Error, Result};
use crate::core::registries::repo::{is_repo_spec, parse_repo_spec};
use crate::core::registries::{parse_package_spec, PackageSpec, Registry};

pub fn run(items: &[String], force: bool) -> Result<()> {
    let cache = Cache::open()?;
    let mut count = 0usize;
    let mut not_found = 0usize;
    let mut had_errors = false;

    for item in items {
        match remove(&cache, item, force) {
            Ok(removed) if removed.names().is_empty() && removed.kept.is_empty() => {
                println!("  ⚠ {item} not found");
                not_found += 1;
            }
            Ok(removed) => {
                for p in &removed.packages {
                    println!("  ✓ Removed {}@{} ({})", p.name, p.version, p.registry);
                }
                for r in &removed.repos {
                    println!("  ✓ Removed {}@{}", r.name, r.version);
                }
                super::print_kept(&removed);
                if removed.checkouts.is_empty() && removed.kept.is_empty() {
                    println!("    → Source kept, because another entry uses it");
                }
                count += removed.packages.len() + removed.repos.len();
            }
            Err(e) => {
                println!("  ✗ Error removing {item}: {e}");
                had_errors = true;
            }
        }
    }

    let nf_msg = if not_found > 0 {
        format!(", {not_found} not found")
    } else {
        String::new()
    };
    println!("\nRemoved {count} source(s){nf_msg}");

    if had_errors {
        return Err(Error::Other("Some items could not be removed".to_string()));
    }
    Ok(())
}

/// Remove one version, or every version when the item names none.
fn remove(cache: &Cache, item: &str, force: bool) -> Result<Removed> {
    if is_repo_spec(item) {
        let spec = parse_repo_spec(item).ok_or_else(|| Error::InvalidRepoSpec(item.to_string()))?;
        let name = spec.display_name();
        return cache.remove(
            |_| false,
            |r| r.name == name && spec.git_ref.as_ref().is_none_or(|v| r.version == *v),
            force,
        );
    }

    let PackageSpec {
        registry,
        name,
        version,
    } = parse_package_spec(item);
    let index = cache.index()?;
    // An unprefixed name means npm, but falls back to wherever it is cached.
    let registry = [registry, Registry::Npm, Registry::PyPI, Registry::Crates]
        .into_iter()
        .find(|r| {
            index
                .packages
                .iter()
                .any(|p| p.registry == *r && p.name == name)
        })
        .unwrap_or(registry);
    cache.remove(
        |p| {
            p.registry == registry
                && p.name == name
                && version.as_ref().is_none_or(|v| p.version == *v)
        },
        |_| false,
        force,
    )
}
