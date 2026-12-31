//! Gives the Windows .exe its icon, version details and a manifest. Does
//! nothing on other build machines, so the project can still be type-checked
//! for Windows from anywhere.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/coalesce.ico");
    println!("cargo:rerun-if-changed=assets/coalesce.manifest");

    #[cfg(windows)]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("assets/coalesce.ico");
            res.set_manifest_file("assets/coalesce.manifest");
            res.set("ProductName", "Coalesce");
            res.set("FileDescription", "Coalesce");
            res.set("CompanyName", "Luke Stephens");
            res.set("LegalCopyright", "© 2026 Luke Stephens");
            if let Err(e) = res.compile() {
                // An .exe without an icon is better than no .exe.
                println!("cargo:warning=could not embed Windows resources: {e}");
            }
        }
    }
}
