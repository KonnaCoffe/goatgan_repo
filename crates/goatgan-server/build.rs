//! Links the event log message table (windows/eventlog.mc) into goatgan.exe,
//! which `service install` registers as the event source's message file.

fn main() {
    println!("cargo:rerun-if-changed=windows/eventlog.rc");
    println!("cargo:rerun-if-changed=windows/MSG00001.bin");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile_for("windows/eventlog.rc", ["goatgan"], embed_resource::NONE)
            .manifest_optional()
            .expect("compile windows/eventlog.rc");
    }
}
