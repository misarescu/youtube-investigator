fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    // Building the full clap command tree in debug builds can exhaust the
    // MSVC default 1 MiB main stack before argument parsing even starts.
    // Reserve 8 MiB for the CLI only. Windows commits pages on demand.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo::rustc-link-arg-bin=yt-investigator=/STACK:8388608");
    }
}
