use std::process::ExitCode;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

use gnome_desktop_mcp::extension::{self, Command as ExtensionCommand};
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
    Serve {
        /// Let the agent act on your REAL desktop (the session this server runs in) with
        /// `desktop_open` mode "live". Everything on that desktop is then in reach of the
        /// agent: windows, documents, logged-in sessions and the clipboard. Add this flag
        /// only if you want that. Without it, only isolated desktops can be opened.
        #[arg(long)]
        allow_live: bool,
    },
    /// Install, remove or check the helper extension that live mode needs
    ///
    /// It only writes to the folder gnome-shell/extensions/<uuid> in your data folder.
    /// On Wayland the Shell loads a new extension after the next log out and log in.
    Extension {
        #[command(subcommand)]
        action: ExtensionAction,
        /// Print the result as JSON
        #[arg(long, global = true)]
        json: bool,
    },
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
        /// Accept `mode: live` in the recipe: the recipe then acts on your REAL desktop.
        /// Add this only for recipes you trust and want to run there.
        #[arg(long)]
        allow_live: bool,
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
        /// Accept `mode: live` in the recipe
        #[arg(long)]
        allow_live: bool,
    },
}

#[derive(Subcommand)]
enum ExtensionAction {
    /// Write the extension to your data folder and enable it if the Shell knows it
    Install,
    /// Disable the extension and remove its folder (nothing else)
    Uninstall,
    /// Compare the installed, the embedded and the running version
    Status,
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Serve { allow_live } => match mcp::run(allow_live) {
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
            allow_live,
        } => cli::run(RunOptions {
            file,
            vars,
            out,
            json,
            allow_live,
        }),
        Command::Validate {
            file,
            vars,
            json,
            allow_live,
        } => cli::validate(ValidateOptions {
            file,
            vars,
            json,
            allow_live,
        }),
        Command::Extension { action, json } => extension::run_command(
            match action {
                ExtensionAction::Install => ExtensionCommand::Install,
                ExtensionAction::Uninstall => ExtensionCommand::Uninstall,
                ExtensionAction::Status => ExtensionCommand::Status,
            },
            json,
        ),
        Command::Doctor { json } => {
            let report = doctor::run(&doctor::SystemProbe::new());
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
