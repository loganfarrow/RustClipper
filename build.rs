fn main() -> std::io::Result<()> {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }
    println!("cargo:rerun-if-changed=assets");
    // Explorer shows the first icon. windows/ui.rs loads the others by number.
    winresource::WindowsResource::new()
        .set("ProductName", "RustClipper")
        .set("FileDescription", "RustClipper")
        .set("OriginalFilename", "RustClipper.exe")
        .set("InternalName", "RustClipper")
        .set_icon_with_id("assets/RustClipper.ico", "1")
        .set_icon_with_id("assets/tray-recording.ico", "2")
        .set_icon_with_id("assets/tray-paused.ico", "3")
        .set_icon_with_id("assets/tray-waiting.ico", "4")
        .compile()
}
