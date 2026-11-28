use cfg_aliases::cfg_aliases;

fn main() {
    cfg_aliases! {
        macos: { target_os = "macos" },
        linux: { any(target_os = "linux", target_os = "freebsd") },
        noop: { not(any(macos, linux, windows)) },
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/mac/window_recording.m");
        cc::Build::new()
            .file("src/mac/window_recording.m")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("computer_use_window_recording");
        for framework in ["AVFoundation", "CoreMedia", "CoreVideo", "CoreImage"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
}
