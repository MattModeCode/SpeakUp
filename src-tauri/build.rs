fn main() {
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => {
            println!("cargo:rerun-if-changed=native/macos.m");
            cc::Build::new()
                .file("native/macos.m")
                .flag("-fobjc-arc")
                .flag("-mmacosx-version-min=14.2")
                .compile("speakup_capture");
            println!("cargo:rustc-link-lib=framework=CoreAudio");
            println!("cargo:rustc-link-lib=framework=Foundation");
        }
        Ok("windows") => {
            println!("cargo:rerun-if-changed=native/windows.cpp");
            cc::Build::new()
                .cpp(true)
                .file("native/windows.cpp")
                .flag_if_supported("/std:c++17")
                .flag_if_supported("/EHsc")
                .compile("speakup_capture");
            for library in ["Mmdevapi", "Ole32", "Shell32", "Avrt"] {
                println!("cargo:rustc-link-lib={library}");
            }
        }
        _ => {}
    }
    tauri_build::build();
}
