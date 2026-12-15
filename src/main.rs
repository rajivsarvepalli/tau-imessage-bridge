//! `bridge` — the command line. The behaviour lives in [`imessage_bridge::cli`]; this is the one
//! entry point that launchd, the app bundle, and a shell all call.

use std::process::ExitCode;

use clap::Parser;
use imessage_bridge::cli::{self, Cli};

fn main() -> ExitCode {
    let cli = Cli::parse();
    ExitCode::from(cli::run(cli).clamp(0, 255) as u8)
}
