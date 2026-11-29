fn main() {
    println!("cargo:rerun-if-changed=tsremote.res");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some()
        && let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR")
    {
        let res = std::path::Path::new(&manifest_dir).join("tsremote.res");
        println!("cargo:rustc-link-arg-bin=tsremote={}", res.display());
    }
}
