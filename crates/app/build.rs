use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=hlouis-sub-edit.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR")
    {
        let manifest_path = PathBuf::from(manifest_dir).join("hlouis-sub-edit.manifest");
        println!("cargo:rustc-link-arg-bin=hlouis-sub-edit=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=hlouis-sub-edit=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
        println!("cargo:rustc-link-arg-tests=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-tests=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
    }
}
