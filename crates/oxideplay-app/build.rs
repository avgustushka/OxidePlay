use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/oxideplay.rc");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = match env::var_os("OUT_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => return,
    };
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_env == "gnu" {
        let out_obj = out_dir.join("oxideplay_res.o");
        let windres_candidates = ["windres", r"C:\mingw64\bin\windres.exe"];
        for bin in windres_candidates {
            let status = Command::new(bin)
                .args(["-I", "assets", "-i", "assets/oxideplay.rc", "-O", "coff", "-o"])
                .arg(&out_obj)
                .status();
            if let Ok(st) = status {
                if st.success() && out_obj.exists() {
                    println!("cargo:rustc-link-arg-bin=oxideplay={}", out_obj.display());
                    return;
                }
            }
        }
        println!(
            "cargo:warning=windres failed or not found; building oxideplay.exe without embedded manifest/versioninfo"
        );
    } else if target_env == "msvc" {
        let out_res = out_dir.join("oxideplay_res.res");
        let rc_bin = env::var("RC").unwrap_or_else(|_| "rc.exe".to_string());
        let status = Command::new(&rc_bin)
            .args(["/nologo", "/fo"])
            .arg(&out_res)
            .arg(Path::new("assets/oxideplay.rc"))
            .status();
        if let Ok(st) = status {
            if st.success() && out_res.exists() {
                println!("cargo:rustc-link-arg-bin=oxideplay={}", out_res.display());
                return;
            }
        }
        println!(
            "cargo:warning=rc.exe failed or not found; building oxideplay.exe without embedded manifest/versioninfo"
        );
    }
}
