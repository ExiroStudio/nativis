use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=NATIVIS_GIT_COMMIT");
    println!("cargo:rerun-if-changed=../../.git/HEAD");

    if std::env::var_os("NATIVIS_GIT_COMMIT").is_some() {
        return;
    }

    if let Ok(output) = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
    {
        if output.status.success() {
            let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !sha.is_empty() {
                println!("cargo:rustc-env=NATIVIS_GIT_COMMIT={sha}");
            }
        }
    }
}
