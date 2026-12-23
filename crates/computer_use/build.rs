use cfg_aliases::cfg_aliases;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");

    cfg_aliases! {
        macos: { target_os = "macos" },
        linux: { any(target_os = "linux", target_os = "freebsd") },
        noop: { not(any(macos, linux, windows)) },
    }
}
