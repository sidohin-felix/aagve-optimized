//! Prints the `agave-validator` command line described by `config.json`.
//!
//! Exists so the run script does not hand-maintain a flag list:
//!
//! ```bash
//! exec $(follower-args config.json)
//! ```
//!
//! Takes one optional positional argument, the config path. No flags: that is
//! the whole point.

use follower_config::Document;

fn main() -> std::process::ExitCode {
    let explicit = std::env::args().nth(1);
    match Document::load_default(explicit.as_deref()) {
        Ok(doc) => {
            let mut parts = vec![doc.validator.binary.clone()];
            parts.extend(doc.validator_args());
            // One per line, so a shell can read it with `mapfile`/`while read`
            // and a path containing spaces survives. `follower-tier1.sh` does
            // exactly that.
            for p in parts {
                println!("{p}");
            }
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
