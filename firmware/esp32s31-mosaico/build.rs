fn main() {
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("riscv32") {
        println!(
            "cargo:rustc-link-search={}",
            std::env::var("CARGO_MANIFEST_DIR").unwrap()
        );
        println!("cargo:rerun-if-changed=rwtext_hook.x");
        println!("cargo:rustc-link-arg=-Tlinkall.x");
    }
}
