fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let target = std::env::var("TARGET").unwrap();
    let vendor = format!("{dir}/vendor/{target}");
    println!("cargo:rustc-link-search=dependency={vendor}");
    println!("cargo:rerun-if-changed={vendor}/manifest.json");
    println!("cargo:rerun-if-changed={vendor}/libarb_core_impl.rlib");
}
