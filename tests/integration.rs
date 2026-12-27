mod support;

use support::{Desktop, live_processes};

#[test]
fn headless_shell_starts_and_stops_cleanly() {
    let desktop = Desktop::start().unwrap_or_else(|e| panic!("could not start desktop: {e}"));
    assert!(desktop.has_bus_name("org.gnome.Mutter.RemoteDesktop"));

    let gone = desktop.stop();

    assert_eq!(
        live_processes(gone.pgid),
        Vec::<i32>::new(),
        "processes left"
    );
    assert!(!gone.dir.exists(), "{} was not removed", gone.dir.display());
}
