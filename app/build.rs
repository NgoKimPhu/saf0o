use std::{env, path::PathBuf, process::Command};

fn main() {
    slint_build::compile("ui/app.slint").unwrap();
    // The icon that Explorer and the taskbar show. Windows builds use the mingw toolchain here.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let object = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("icon.o");
        let done = Command::new("x86_64-w64-mingw32-windres").arg("assets/icon.rc").arg("-o").arg(&object).status();
        assert!(done.expect("windres is part of mingw-w64").success());
        println!("cargo:rustc-link-arg-bins={}", object.display());
        println!("cargo:rerun-if-changed=assets/icon.ico");
    }
}
