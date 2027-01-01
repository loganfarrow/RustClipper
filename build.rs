use std::{env, io, path::PathBuf, process::Command};

fn main() -> io::Result<()> {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }
    println!("cargo:rerun-if-changed=assets/RustClipper.ico");
    let mut resources = winresource::WindowsResource::new();
    resources
        .set("ProductName", "RustClipper")
        .set("FileDescription", "RustClipper")
        .set("OriginalFilename", "RustClipper.exe")
        .set("InternalName", "RustClipper")
        .set_icon("assets/RustClipper.ico");

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("gnu") {
        return resources.compile();
    }

    // No C headers are needed. Pass the resource file straight to windres
    // so the GNU build also works with just binutils and Rust's bundled linker.
    // Cargo may mix separators. more.com treats forward slashes as flags.
    let out: PathBuf = PathBuf::from(env::var_os("OUT_DIR").unwrap())
        .components()
        .collect();
    let rc = out.join("RustClipper.rc");
    let obj = out.join("RustClipper.o");
    resources.write_resource_file(&rc)?;
    let status = Command::new("windres")
        .args(["--preprocessor=more.com", "-O", "coff"])
        .arg(rc)
        .arg(&obj)
        .status()?;
    if !status.success() {
        return Err(io::Error::other("windres failed to embed Windows metadata"));
    }
    println!("cargo:rustc-link-arg={}", obj.display());
    Ok(())
}
