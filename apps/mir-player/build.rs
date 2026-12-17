fn main() {
    println!("cargo:rerun-if-changed=build.rs");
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
