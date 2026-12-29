fn main() {
    // Release builds of the MXC library include Microsoft's usage reporting
    // unless this is set to nothing. The repository's .cargo/config.toml does it.
    println!("cargo::rerun-if-env-changed=MXC_TELEMETRY_COMPONENT_PATH");
    if std::env::var("CARGO_CFG_WINDOWS").is_ok()
        && std::env::var("MXC_TELEMETRY_COMPONENT_PATH").as_deref() != Ok("")
    {
        panic!("Build from inside the repository, so .cargo/config.toml turns off MXC's usage reporting.");
    }
    tauri_build::build()
}
