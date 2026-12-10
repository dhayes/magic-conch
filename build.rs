use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux")
        || env::var_os("CARGO_FEATURE_DESKTOP").is_none()
    {
        return;
    }

    let manifest = "assets/desktop.gresource.xml";
    println!("cargo:rerun-if-changed={manifest}");
    println!("cargo:rerun-if-changed=assets/io.github.dhayes.LinuxDesktopMcp.svg");

    let target = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo did not set OUT_DIR"))
        .join("desktop.gresource");
    let status = Command::new("glib-compile-resources")
        .args(["--sourcedir=assets", "--target"])
        .arg(target)
        .arg(manifest)
        .status()
        .expect("Failed to run glib-compile-resources (provided by libglib2.0-dev-bin on Ubuntu)");
    assert!(status.success(), "glib-compile-resources failed ({status})");
}
