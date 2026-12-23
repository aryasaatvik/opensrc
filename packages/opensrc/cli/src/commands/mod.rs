pub mod clean;
pub mod fetch;
pub mod keep;
pub mod list;
pub mod path;
pub mod remove;

use crate::core::cache::{Cache, Removed};

fn print_kept(removed: &Removed) {
    for path in &removed.kept {
        println!(
            "  ⚠ Not removed, because it may hold local changes: {}\n    \
             Use --force to delete it anyway.",
            path.display()
        );
    }
}

/// Remove clones nothing has asked for in 30 days. Runs along with other
/// commands, so a problem here must not fail them.
pub fn remove_expired() {
    match Cache::open().and_then(|cache| cache.remove_expired()) {
        Ok(removed) if !removed.names().is_empty() => {
            eprintln!(
                "Removed, unused for 30 days: {}",
                removed.names().join(", ")
            );
        }
        Ok(_) => {}
        Err(e) => eprintln!("Warning: could not remove unused clones: {e}"),
    }
}
