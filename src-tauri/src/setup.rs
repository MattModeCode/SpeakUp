use tauri::{AppHandle, Manager};

#[tauri::command]
pub async fn install_microphone(app: AppHandle) -> Result<(), String> {
    let resources = app.path().resource_dir().map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || launch_setup(&resources))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(target_os = "macos")]
fn launch_setup(resources: &std::path::Path) -> Result<(), String> {
    let installer = resources.join("macos-mic/SpeakUpMicrophone.pkg");
    if !installer.is_file() {
        return Err("This build is missing the microphone installer. Install a SpeakUp build that includes the microphone package.".into());
    }
    let status = std::process::Command::new("/usr/bin/open")
        .arg("-a")
        .arg("/System/Library/CoreServices/Installer.app")
        .arg(installer)
        .status()
        .map_err(|e| format!("Could not open the microphone installer: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("macOS could not open the microphone installer.".into())
    }
}

#[cfg(target_os = "windows")]
fn launch_setup(resources: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    let installer = resources.join("windows-mic/SpeakUpMicSetup.exe");
    if !installer.is_file() {
        return Err("This build is missing the microphone installer. Install a SpeakUp build that includes the microphone driver.".into());
    }
    let path: Vec<u16> = installer.as_os_str().encode_wide().chain(Some(0)).collect();
    // The package helper requests administration through its embedded manifest.
    // ShellExecute invokes the OS consent prompt without parsing a shell command.
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            window: *mut std::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> isize;
    }
    let operation: Vec<u16> = "runas\0".encode_utf16().collect();
    let arguments: Vec<u16> = "install\0".encode_utf16().collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            path.as_ptr(),
            arguments.as_ptr(),
            std::ptr::null(),
            1,
        )
    };
    if result > 32 {
        Ok(())
    } else {
        Err(format!(
            "Windows did not launch microphone setup (error {result})."
        ))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn launch_setup(_: &std::path::Path) -> Result<(), String> {
    Err("Microphone setup requires Windows or macOS.".into())
}
