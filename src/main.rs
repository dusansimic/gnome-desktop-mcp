use std::process::ExitCode;

use clap::{Parser, Subcommand};
use gnome_desktop_mcp::{doctor, mcp};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the MCP server on stdin and stdout
    ///
    /// Logs go to stderr; set RUST_LOG to see more (for example
    /// RUST_LOG=gnome_desktop_mcp=debug). Desktops close when stdin closes or on
    /// SIGTERM and SIGINT.
    Serve,
    /// Check that this machine has everything the server needs
    Doctor {
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Serve => match mcp::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("gnome-desktop-mcp: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Doctor { json } => {
            let report = doctor::run(&doctor::SystemProbe);
            if json {
                println!("{}", report.to_json());
            } else {
                print!("{}", report.to_text());
            }
            if report.ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
