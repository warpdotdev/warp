use cfg_aliases::cfg_aliases;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");

    cfg_aliases! {
        macos: { target_os = "macos" },
        noop: { not(any(macos, windows)) },
    }
}
