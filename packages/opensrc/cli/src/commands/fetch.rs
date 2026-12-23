use crate::core::error::{Error, Result};
use crate::core::fetcher::{Fetcher, Origin};

pub fn run(specs: &[String], cwd: Option<&str>, quiet: bool) -> Result<()> {
    let cwd = cwd.unwrap_or(".");
    let fetcher = Fetcher::open(!quiet)?;

    let mut fetched = 0u32;
    let mut cached = 0u32;
    let mut local = 0u32;
    let mut had_errors = false;

    for spec in specs {
        match fetcher.ensure(spec, cwd) {
            Ok(outcome) => {
                let source = format!("{}@{}", outcome.name, outcome.version);
                let path = outcome.path.display();
                let line = match outcome.origin {
                    Origin::Fetched => {
                        fetched += 1;
                        format!("Fetched {source} from {} ({path})", outcome.source_label)
                    }
                    Origin::Cached => {
                        cached += 1;
                        format!("{source} already cached ({path})")
                    }
                    Origin::Local => {
                        local += 1;
                        format!("{source} already on this machine")
                    }
                };
                if !quiet {
                    println!("  ✓ {line}");
                    if let Some(note) = &outcome.note {
                        println!("    {note}");
                    }
                }
            }
            Err(e) => {
                had_errors = true;
                eprintln!("  ✗ {spec}: {e}");
            }
        }
    }

    if !quiet {
        let mut parts = Vec::new();
        if fetched > 0 {
            parts.push(format!("{fetched} fetched"));
        }
        if cached > 0 {
            parts.push(format!("{cached} already cached"));
        }
        if local > 0 {
            parts.push(format!("{local} already on this machine"));
        }
        if !parts.is_empty() {
            println!("\n{}", parts.join(", "));
        }
    }

    if had_errors {
        return Err(Error::Other(
            "Some sources could not be fetched".to_string(),
        ));
    }

    Ok(())
}
