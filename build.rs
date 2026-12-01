//! Gives louder.exe its icon and its name in Task Manager and the volume mixer.
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/louder.rc");
    println!("cargo:rerun-if-changed=assets/louder.ico");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("louder.o");
    // windres needs gcc beside it. W64 may name a folder that has both, without putting a second linker on the path.
    let path = std::env::var("PATH").unwrap_or_default();
    let path = std::env::var("W64").map_or(path.clone(), |w| format!("{w};{path}"));
    println!("cargo:rerun-if-env-changed=W64");
    let ok = Command::new("windres").env("PATH", path).args(["assets/louder.rc", "-O", "coff", "-o"]).arg(&out).status();
    if ok.is_ok_and(|s| s.success()) {
        println!("cargo:rustc-link-arg-bin=louder={}", out.display());
    } else {
        println!("cargo:warning=windres did not work: louder.exe is built without its icon");
    }
}
