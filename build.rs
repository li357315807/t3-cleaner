fn main() {
    println!("cargo:rerun-if-changed=assets/t3-cleaner.rc");
    println!("cargo:rerun-if-changed=assets/t3-cleaner.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("assets/t3-cleaner.rc", embed_resource::NONE)
            .manifest_required()
            .expect("failed to embed the Windows application icon");
    }
}
