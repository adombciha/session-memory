use std::panic::{self, AssertUnwindSafe};
use std::process;

use clap::Parser;
use session_memory::cli::{self, Cli, Commands};

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::Hook { harness, phase } => {
            let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
                cli::run_hook(harness, phase);
            }));
            if let Err(payload) = outcome {
                cli::handle_hook_panic(harness, phase, payload);
            }
            process::exit(0);
        }
        other => {
            if let Err(err) = cli::run_command(other) {
                eprintln!("錯誤: {err}");
                process::exit(1);
            }
        }
    }
}
