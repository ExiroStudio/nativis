use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_test_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "nativis_cli_trace_test_{tag}_{}_{}",
        std::process::id(),
        nanos
    ));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

#[test]
fn cli_client_commands_do_not_truncate_existing_frame_trace() {
    let dir = temp_test_dir("no_truncate");
    let runtime_dir = dir.join("runtime");
    let config_dir = dir.join("config");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let trace_path = dir.join("daemon-trace.csv");
    let sentinel = "SENTINEL_DAEMON_TRACE_DO_NOT_TRUNCATE\n";
    std::fs::write(&trace_path, sentinel).unwrap();

    let bin = env!("CARGO_BIN_EXE_nativis");

    for subcmd in ["--version", "--help", "status", "pause", "resume", "stop"] {
        let output = Command::new(bin)
            .arg(subcmd)
            .env("NATIVIS_FRAME_TRACE", &trace_path)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("XDG_CONFIG_HOME", &config_dir)
            .output()
            .expect("spawn nativis cli command");

        assert!(
            output.status.success(),
            "nativis {} failed with status {:?}: stderr={}",
            subcmd,
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );

        let after = std::fs::read_to_string(&trace_path).expect("read sentinel trace");
        assert_eq!(
            after, sentinel,
            "nativis {} truncated or overwrote NATIVIS_FRAME_TRACE!",
            subcmd
        );

        if subcmd == "--version" {
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("nativis ") && stdout.contains(env!("CARGO_PKG_VERSION")),
                "unexpected --version output: {}",
                stdout
            );
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}
