//! Check a plugin manifest before installing the plugin.

use std::path::PathBuf;

use clap::Subcommand;
use roomia_plugin::manifest::{FILE_NAME, Manifest};

#[derive(Subcommand)]
pub enum Action {
    /// Validate DIR/manifest.toml.
    Check {
        #[arg(value_name = "DIR")]
        dir: PathBuf,
    },
}

pub fn run(action: Action) {
    let Action::Check { dir } = action;
    let path = dir.join(FILE_NAME);
    match Manifest::read(&path) {
        Ok(_) => println!("{}: ok", path.display()),
        Err(problems) => {
            for problem in problems {
                eprintln!("{problem}");
            }
            std::process::exit(1);
        }
    }
}
