fn main() {
    println!("cargo:rerun-if-changed=baro.rc");
    println!("cargo:rerun-if-changed=../../packaging/baro.ico");
    #[cfg(windows)]
    if let Err(error) = embed_resource::compile_for("baro.rc", ["baro-gui"], embed_resource::NONE)
        .manifest_required()
    {
        println!("cargo::error=Cannot embed the Baro icon: {error:?}");
    }
}
