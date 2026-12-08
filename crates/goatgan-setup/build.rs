//! A release build sets `GOATGAN_MSI` to the package to carry; that build also
//! asks for administrator rights. Without it the screens run but cannot install.

use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=GOATGAN_MSI");
    let icon = "../../docs/brand/face.ico";
    println!("cargo:rerun-if-changed={icon}");
    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        winresource::WindowsResource::new()
            .set_icon(icon)
            .compile()
            .expect("embed the icon");
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("goatgan.msi");
    let Some(msi) = env::var_os("GOATGAN_MSI").filter(|v| !v.is_empty()) else {
        fs::write(&out, b"").unwrap();
        return;
    };
    let msi = PathBuf::from(msi);
    println!("cargo:rerun-if-changed={}", msi.display());
    fs::copy(&msi, &out).expect("GOATGAN_MSI is not a readable file");
    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        use embed_manifest::{embed_manifest, manifest::ExecutionLevel, new_manifest};
        embed_manifest(
            new_manifest("Goatgan.Setup")
                .requested_execution_level(ExecutionLevel::RequireAdministrator),
        )
        .expect("embed the manifest");
    }
}
