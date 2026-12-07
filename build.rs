fn main() {
    println!("cargo:rerun-if-changed=assets/storage_manager.rc");
    println!("cargo:rerun-if-changed=assets/storage_manager.ico");
    embed_resource::compile("assets/storage_manager.rc", embed_resource::NONE);
}
