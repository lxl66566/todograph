//! Binary entry point: parses the command line, runs the command and maps failures to exit codes.

use std::{io, process::ExitCode};

use clap::Parser;
use todograph::cli::{self, Cli};

fn main() -> ExitCode {
    // Usage errors print their message and exit with code 2.
    let cli = Cli::parse();
    // `mcp` owns stdout for its whole run; taking the stdout lock below would deadlock its
    // protocol frames, so it is dispatched before any writer is created.
    if matches!(cli.command, cli::Command::Mcp) {
        return cli::run_mcp(cli.dir.as_deref(), cli.json);
    }
    let json = cli.json;
    let mut stdout = io::stdout().lock();
    match cli::run(&cli, &mut stdout) {
        Ok(code) => code,
        Err(error) => {
            let mut stderr = io::stderr().lock();
            // A closed stderr leaves no way to report the failure.
            let _ = cli::write_error(&error, json, &mut stderr);
            ExitCode::from(cli::FAILURE)
        },
    }
}
