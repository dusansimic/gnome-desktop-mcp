//! The built binary, driven over stdio the way an agent client drives it. One test binary,
//! split by topic. Tests run the real server and real desktops; they never skip.

mod client;
mod doctor;
mod fixture;
mod lifecycle;
mod live;
#[path = "../common/live_guard.rs"]
mod live_guard;
mod recipe;
mod scenario;
mod text_editor;
mod ui;
