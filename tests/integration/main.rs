//! The library against a real headless GNOME Shell. One test binary, split by topic.

mod cancel;
mod capture;
mod clipboard;
mod keyboard;
mod live;
#[path = "../common/live_guard.rs"]
mod live_guard;
mod live_monitors;
mod live_support;
mod monitors;
mod pointer;
mod recipe;
mod recording;
mod server_support;
mod session;
mod support;
mod ui;
