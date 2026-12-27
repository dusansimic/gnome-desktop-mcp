//! The MCP server (`gnome-desktop-mcp serve`): tools over stdio.
//!
//! Handlers stay thin. They convert arguments ([`args`]), call the library, and convert
//! the result ([`results`]). Failures become tool results with a code and a hint
//! ([`error`]).

pub mod args;
pub mod error;
mod handlers;
mod recipes;
pub mod results;
pub mod schema;
mod serve;
pub mod server;
pub mod tools;

pub use serve::{init_logging, run};
pub use server::Server;
