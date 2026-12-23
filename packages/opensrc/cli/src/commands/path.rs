use crate::core::error::Result;
use crate::core::fetcher::Fetcher;

pub fn run(specs: &[String], cwd: Option<&str>, verbose: bool) -> Result<()> {
    let cwd = cwd.unwrap_or(".");
    let fetcher = Fetcher::open(verbose)?;
    for spec in specs {
        let outcome = fetcher.ensure(spec, cwd)?;
        if let Some(note) = &outcome.note {
            eprintln!("Note: {note}");
        }
        println!("{}", outcome.path.display());
    }
    Ok(())
}
