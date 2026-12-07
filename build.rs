fn main() {
    println!("cargo:rerun-if-changed=assets/Longa.ico");
    println!("cargo:rerun-if-changed=dist");
    #[cfg(windows)]
    winresource::WindowsResource::new()
        .set_icon("assets/Longa.ico")
        .compile()
        .expect("embed the Longa icon");
    #[cfg(not(windows))]
    if std::env::var("TARGET").unwrap().ends_with("windows-msvc") {
        compile_cross_icon();
    }
}

#[cfg(not(windows))]
fn compile_cross_icon() {
    use std::{env, fs, path::PathBuf, process::Command};

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let template = out.join("longa.rc");
    let resource = out.join("longa.res");
    let icon = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("assets/Longa.ico");
    fs::write(&template, format!("1 ICON \"{}\"\n", icon.display())).unwrap();
    let status = Command::new("llvm-rc")
        .current_dir(&out)
        .args(["/fo", "longa.res", "longa.rc"])
        .status()
        .expect("find llvm-rc in PATH");
    assert!(status.success(), "compile the Windows icon");
    println!("cargo:rustc-link-arg={}", resource.display());
}
