use crate::core::error::Result;
use crate::core::fetcher::Fetcher;

pub fn run(spec: &str, cwd: Option<&str>, name: Option<&str>) -> Result<()> {
    let kept = Fetcher::open(true)?.keep(spec, cwd.unwrap_or("."), name)?;
    if kept.was_kept {
        println!("✓ Already kept at {}", kept.path.display());
    } else {
        println!("✓ Moved to {}", kept.path.display());
    }
    Ok(())
}
