fn main() {
    let target = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    if matches!(target.as_str(), "macos" | "ios") {
        println!("cargo:rerun-if-changed=native/apple-camera.m");
        cc::Build::new()
            .file("native/apple-camera.m")
            .flag(if target == "macos" {
                "-mmacosx-version-min=14.2"
            } else {
                "-mios-version-min=17.0"
            })
            .flag("-fobjc-arc")
            .compile("speakup_camera");
        for framework in [
            "AVFoundation",
            "CoreMedia",
            "CoreVideo",
            "CoreImage",
            "CoreGraphics",
            "ImageIO",
            "Foundation",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
    match target.as_str() {
        "macos" => {
            println!("cargo:rerun-if-changed=native/macos.m");
            println!("cargo:rerun-if-changed=native/mac-camera/publisher.m");
            println!("cargo:rerun-if-changed=native/mac-camera/activation.m");
            println!("cargo:rustc-link-lib=framework=CoreMediaIO");
            println!("cargo:rustc-link-lib=framework=SystemExtensions");
            println!("cargo:rustc-link-lib=framework=Security");
            cc::Build::new()
                .file("native/macos.m")
                .file("native/mac-camera/publisher.m")
                .file("native/mac-camera/activation.m")
                .flag("-fobjc-arc")
                .flag("-mmacosx-version-min=14.2")
                .compile("speakup_capture");
            println!("cargo:rustc-link-lib=framework=CoreAudio");
            println!("cargo:rustc-link-lib=framework=Foundation");
        }
        "windows" => {
            println!("cargo:rerun-if-changed=native/windows.cpp");
            println!("cargo:rerun-if-changed=native/windows-camera-output");
            println!("cargo:rerun-if-changed=native/windows-camera.cpp");
            cc::Build::new()
                .cpp(true)
                .file("native/windows.cpp")
                .file("native/windows-camera-output/publisher.cpp")
                .file("native/windows-camera.cpp")
                .flag_if_supported("/std:c++17")
                .flag_if_supported("/EHsc")
                .compile("speakup_capture");
            for library in [
                "Advapi32",
                "bcrypt",
                "Mmdevapi",
                "Ole32",
                "Shell32",
                "Avrt",
                "mfplat",
                "mfreadwrite",
                "mf",
                "mfuuid",
                "windowscodecs",
                "uuid",
            ] {
                println!("cargo:rustc-link-lib={library}");
            }
        }
        _ => {}
    }
    tauri_build::build();
}
