fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    // The resource compiler comes with the Windows SDK, so a check from another system goes without.
    if cfg!(windows) {
        // The version comes from Cargo.toml.
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .set("ProductName", "Shellbeat")
            .set("FileDescription", "Shellbeat")
            .compile()
            .expect("cannot embed the icon and version");
    }
}
