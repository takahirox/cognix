fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let source = "src/commands/peer.c";
        println!("cargo:rerun-if-changed={source}");
        cc::Build::new().file(source).compile("cognix_peer");
        let addon = "src/commands/local_dev/claim.c";
        println!("cargo:rerun-if-changed={addon}");
        let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        let status = cc::Build::new()
            .get_compiler()
            .to_command()
            .args(["-bundle", "-undefined", "dynamic_lookup", addon, "-o"])
            .arg(output.join("claim.node"))
            .status()
            .expect("build loopback socket addon");
        assert!(status.success(), "cannot build loopback socket addon");
    }
}
