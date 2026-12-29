fn main() {
    // The portable manifest registers WinUI classes from the bundled DLLs.
    let manifest = if cfg!(feature = "portable") {
        "target/ship/portable.manifest"
    } else {
        "app.manifest"
    };
    println!("cargo:rerun-if-changed={manifest}");
    println!("cargo:rerun-if-changed=app.ico");
    let mut res = winresource::WindowsResource::new();
    res.set("ProductName", "GigaRelay")
        .set("FileDescription", "GigaRelay")
        .set("InternalName", "GigaRelay")
        .set("OriginalFilename", "GigaRelay.exe")
        .set_icon("app.ico")
        .set_manifest_file(manifest)
        .compile()
        .expect("Windows SDK resource compiler required");
}
