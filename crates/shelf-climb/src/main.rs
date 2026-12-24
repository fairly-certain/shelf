//! Times one area of Shelf once and prints the numbers as JSON. `scripts/climb.py` calls it.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use serde_json::json;
use shelf_climb::Failure;
use shelf_climb::build::{build, kinds};
use shelf_climb::history::{CLIPS, HELD_OUT_SEED, Maker, TUNING_SEED};
use shelf_climb::sample::{AREAS, Place, run};

const USAGE: &str = "usage: shelf-climb build DIR SET
       shelf-climb sample AREA DIR SET SCRATCH
SET is tuning or held-out. SCRATCH is an empty folder on the same disk.";

fn main() -> ExitCode {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match answer(&words) {
        Ok(text) => {
            drop(writeln!(std::io::stdout().lock(), "{text}"));
            ExitCode::SUCCESS
        }
        Err(failure) => {
            drop(writeln!(std::io::stderr().lock(), "shelf-climb: {failure}"));
            ExitCode::FAILURE
        }
    }
}

fn answer(words: &[&str]) -> Result<String, Failure> {
    let seed = |set: &str| match set {
        "tuning" => Ok(TUNING_SEED),
        "held-out" => Ok(HELD_OUT_SEED),
        _ => Err(Failure::new(USAGE)),
    };
    match words {
        ["areas"] => Ok(AREAS.join(" ")),
        ["build", dir, set] => {
            let clips = Maker::new(seed(set)?).history(CLIPS);
            let items = build(&PathBuf::from(dir), &clips)?;
            let characters: usize = items.iter().map(|i| i.search_text.chars().count()).sum();
            let kinds: Vec<_> = kinds(&items)
                .into_iter()
                .map(|(kind, n)| json!([kind.as_str(), n]))
                .collect();
            Ok(json!({
                "clips": items.len(),
                "kinds": kinds,
                "average_characters": characters / items.len().max(1),
            })
            .to_string())
        }
        ["sample", area, dir, set, scratch] => {
            let own = std::env::current_exe()?;
            let round = run(
                area,
                &Place {
                    history: std::fs::canonicalize(dir)?,
                    scratch: std::fs::canonicalize(scratch)?,
                    shelf: own.with_file_name("shelf"),
                    seed: seed(set)?,
                },
            )?;
            Ok(serde_json::to_string(&round)?)
        }
        _ => Err(Failure::new(USAGE)),
    }
}
