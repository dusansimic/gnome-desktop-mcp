use std::process::Command;

const EXPECTED_CHECKS: [&str; 19] = [
    "gnome-shell",
    "dbus-daemon",
    "at-spi-bus-launcher",
    "at-spi2-registryd",
    "pipewire",
    "gst:pipewiresrc",
    "gst:videoconvert",
    "gst:videorate",
    "gst:vp8enc",
    "gst:vp8dec",
    "gst:webmmux",
    "gst:matroskademux",
    "gst:appsink",
    "logind",
    "extension",
    "live:session",
    "live:shell",
    "live:extension",
    "live:accessibility",
];

#[test]
fn doctor_json_is_well_formed() {
    let output = Command::new(env!("CARGO_BIN_EXE_gnome-desktop-mcp"))
        .args(["doctor", "--json"])
        // Doctor only reads, but a test must not reach the session of whoever runs it.
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .output()
        .expect("run the binary");

    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("stdout is JSON");
    let checks = report["checks"].as_array().expect("checks is a list");
    let names: Vec<&str> = checks.iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names, EXPECTED_CHECKS);
    for check in checks {
        assert!(["ok", "warn", "fail"].contains(&check["status"].as_str().unwrap()));
        assert!(check["message"].is_string());
    }

    // The exit code must agree with the report.
    let ok = report["ok"].as_bool().expect("ok is a bool");
    assert_eq!(output.status.success(), ok);
    assert_eq!(ok, checks.iter().all(|c| c["status"] != "fail"));
}
