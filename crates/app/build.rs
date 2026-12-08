use std::path::PathBuf;

#[path = "src/ico_res.rs"]
mod ico_res;

fn main() {
    println!("cargo:rerun-if-changed=hlouis-sub-edit.manifest");
    println!("cargo:rerun-if-changed=../../assets/icons/hlouis-icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR")
    {
        let manifest_dir = PathBuf::from(manifest_dir);
        let manifest_path = manifest_dir.join("hlouis-sub-edit.manifest");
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

        let ico_path = manifest_dir
            .join("..")
            .join("..")
            .join("assets")
            .join("icons")
            .join("hlouis-icon.ico");
        if let Ok(out_dir) = std::env::var("OUT_DIR")
            && let Ok(ico_bytes) = std::fs::read(&ico_path)
            && let Ok(res_bytes) = ico_res::ico_to_res(&ico_bytes)
        {
            let res_path = PathBuf::from(out_dir).join("hlouis-icon.res");
            if std::fs::write(&res_path, res_bytes).is_ok() {
                println!(
                    "cargo:rustc-link-arg-bin=hlouis-sub-edit={}",
                    res_path.display()
                );
            }
        }
    }
}
