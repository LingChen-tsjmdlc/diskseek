fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(windows)]
    {
        println!("cargo:rustc-link-lib=advapi32");
        println!("cargo:rustc-link-lib=shell32");
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("diskseek.manifest");
        println!("cargo:rerun-if-changed=diskseek.manifest");
        println!("cargo:rustc-link-arg-bin=diskseek=/MANIFESTUAC:NO");
        println!("cargo:rustc-link-arg-bin=diskseek=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin=diskseek=/MANIFESTINPUT:{}",
            manifest.to_string_lossy());
    }
}
