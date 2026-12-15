fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let source = "src/commands/peer.c";
        println!("cargo:rerun-if-changed={source}");
        cc::Build::new().file(source).compile("cognix_peer");
    }
}
