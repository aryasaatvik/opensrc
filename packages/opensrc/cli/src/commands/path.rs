use crate::core::cache::Cache;
use crate::core::error::Result;
use crate::core::fetcher::ensure_cached;

pub fn run(specs: &[String], cwd: Option<&str>, verbose: bool) -> Result<()> {
    let cwd = cwd.unwrap_or(".");
    let cache = Cache::open()?;
    for spec in specs {
        let outcome = ensure_cached(&cache, spec, cwd, verbose)?;
        println!("{}", outcome.path.display());
    }
    Ok(())
}
