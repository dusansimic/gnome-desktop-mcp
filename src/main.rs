use std::process::ExitCode;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

use gnome_desktop_mcp::recipe::cli::{self, RunOptions, ValidateOptions};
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
    /// Run a recipe: timed steps on a private desktop
    ///
    /// A recipe can start any program as your user. Run only recipes you trust.
    /// Progress goes to stderr and the result to stdout. Exit codes: 0 passed,
    /// 1 failed, 2 invalid recipe or usage, 130 stopped by Ctrl+C, 143 by SIGTERM.
    Run {
        /// The recipe file (YAML)
        file: PathBuf,
        /// A value for a variable of the recipe, as NAME=VALUE. Can be repeated.
        #[arg(long = "var", value_name = "NAME=VALUE")]
        vars: Vec<String>,
        /// Write the files of the run here. The folder must not hold a former run.
        /// Default: a new folder in your Videos folder.
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
        /// Print result.json to stdout
        #[arg(long)]
        json: bool,
    },
    /// Check a recipe and show its planned schedule. Runs nothing.
    Validate {
        /// The recipe file (YAML)
        file: PathBuf,
        /// A value for a variable of the recipe, as NAME=VALUE. Can be repeated.
        #[arg(long = "var", value_name = "NAME=VALUE")]
        vars: Vec<String>,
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
        Command::Run {
            file,
            vars,
            out,
            json,
        } => cli::run(RunOptions {
            file,
            vars,
            out,
            json,
        }),
        Command::Validate { file, vars, json } => {
            cli::validate(ValidateOptions { file, vars, json })
        }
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
