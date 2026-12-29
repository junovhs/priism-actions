fn main() {
    // Release builds of the MXC library include Microsoft's usage reporting
    // unless this is set to nothing. src-tauri/.cargo/config.toml does it.
    println!("cargo::rerun-if-env-changed=MXC_TELEMETRY_COMPONENT_PATH");
    if std::env::var("CARGO_CFG_WINDOWS").is_ok()
        && std::env::var("MXC_TELEMETRY_COMPONENT_PATH").as_deref() != Ok("")
    {
        panic!("Build from inside src-tauri, so .cargo/config.toml turns off MXC's usage reporting.");
    }
    tauri_build::build()
}
