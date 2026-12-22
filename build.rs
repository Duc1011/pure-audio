use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico_path = manifest_dir.join("assets").join("PureAudio.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());

    if !ico_path.exists() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_path = out_dir.join("pureaudio.rc");
    let res_path = out_dir.join("pureaudio.res");

    let ico_escaped = ico_path.to_string_lossy().replace('\\', "/");
    let rc_content = format!("1 ICON \"{ico_escaped}\"\n");
    if let Err(e) = fs::write(&rc_path, rc_content) {
        println!("cargo:warning=Failed to write resource script: {e}");
        return;
    }

    let status = Command::new("rc.exe")
        .args([
            "/nologo",
            &format!("/fo{}", res_path.display()),
            &rc_path.to_string_lossy(),
        ])
        .status();

    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
        }
        Ok(s) => {
            println!("cargo:warning=rc.exe exited with status {s}; exe icon not embedded");
        }
        Err(e) => {
            println!("cargo:warning=Could not invoke rc.exe ({e}); exe icon not embedded");
        }
    }
}
