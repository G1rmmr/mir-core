fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = match std::env::var("TARGET").unwrap().as_str() {
        "aarch64-apple-darwin" => "macos-arm64",
        "x86_64-pc-windows-msvc" | "x86_64-pc-windows-gnu" => "windows-x64",
        "x86_64-unknown-linux-gnu" => "linux-x64",
        _ => "unsupported",
    };
    println!("cargo:rustc-env=MIR_PLAYER_TARGET={target}");
    let variant = if std::env::var_os("CARGO_FEATURE_POST_FX").is_some() {
        "effects"
    } else {
        "base"
    };
    println!("cargo:rustc-env=MIR_PLAYER_VARIANT={variant}");
    // Unoptimized window initialization with profiling can exceed the MSVC
    // default 1 MiB main stack before the first frame. Reserve address space
    // only, leaving the initial commit size and distribution builds alone.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && std::env::var("PROFILE").as_deref() == Ok("debug")
    {
        println!("cargo:rustc-link-arg-bin=mir-player=/STACK:8388608");
    }
    let limits = ["MIR_MAX_ENTITIES", "MIR_MAX_COMPONENTS", "MIR_MAX_SYSTEMS"].map(|name| {
        println!("cargo:rerun-if-env-changed={name}");
        std::env::var(name).ok().map_or(0, |value| {
            value
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .and_then(u64::checked_next_power_of_two)
                .unwrap_or_else(|| panic!("Invalid {name}"))
        })
    });
    let [entities, components, systems] = limits;
    println!(
        "cargo:rustc-env=MIR_TEMPLATE_LIMITS=MIR_CAPACITY_V1({entities},{components},{systems})"
    );
}
