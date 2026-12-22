# SpeakUp!

SpeakUp! connects two Windows or Mac laptops directly over encrypted QUIC. Either device can send its system sound, receive sound on its speakers, share a physical microphone and receive a microphone in its apps. Cameras can also stream in both directions, independently of audio. An iPhone can join a desktop session for video. Each mixer accepts up to four incoming sources.

## Connect two devices

1. Install the updated app on both devices. On one laptop, choose **Host a session**, select the connection and network interface, then choose **Create session**. Copy the invite and share it privately. Anyone with the invite can request pairing until the session ends.
2. On the other device, choose **Join a session** if shown, enter a device name, paste the invite and choose **Request to join**. Approve the device on the host.
3. In the session mixer, select the paired device. Choose **Offer my camera** or **Request camera** for video. For audio, choose **Send audio**, **Receive audio**, **Send mic** or **Receive mic**. The other device must approve each request. To share in both directions, request each direction independently.
4. Adjust each incoming level or mute it locally. Either laptop can stop a route. **Stop session** ends all routes on that laptop.

### Share a camera

Update both devices before pairing. Choose the paired device in the session mixer and open **Cameras**. Each device can send one camera and receive one camera at the same time.

- To use the other device’s camera, choose **Request camera**. The owner selects a camera and chooses **Share my camera** or **Decline**.
- To offer your camera, select it and choose **Offer my camera**. The other person chooses **Accept camera** or **Decline**.
- Allow camera access on the sending device if prompted. Both devices show a preview. **Stop camera** on the sender or **Stop receiving** on the receiver ends that direction. Sharing also ends on disconnect. A new request needs fresh approval.

Pairing alone never starts video. SpeakUp! sends video over the existing encrypted connection at up to 720p and about 15 frames per second. Audio needs separate approval. If a camera is unplugged, choose **Refresh cameras** and request sharing again. On iPhone, keep SpeakUp! in the foreground.

### Use the received camera in Zoom, Teams or a recorder

Only the receiving computer needs [OBS Studio](https://obsproject.com/download). Skip these steps for the in-app preview.

1. Below the incoming preview, expand **Use as a webcam in other apps** and choose **Copy OBS link**.
2. In OBS, add a [Browser source](https://obsproject.com/kb/browser-source). Paste the link into **URL** and set the width to 1280 and height to 720.
3. Open [Virtual Camera settings](https://obsproject.com/kb/virtual-camera-guide) in OBS. Choose **Source** and select that Browser source so other scenes stay private. Choose **Start Virtual Camera**.
4. Select **OBS Virtual Camera** in your calling or recording app. Leave OBS and SpeakUp! running.

The link works only on the receiving computer. Keep it private. Any local app with the link can read the video until the route ends. Paste a new link into OBS each time you connect. Stop the virtual camera in OBS when finished.

### Speakers and microphones

On macOS, allow system audio recording and play a sound. SpeakUp silences the local apps it captures and excludes its own return audio. On Windows, play audio during the initial one-way mute check. If you also receive speaker audio, Windows keeps local playback available until you stop sending. This avoids silencing the return stream or repeating the mute check mid-share. Use headphones to avoid acoustic feedback.

Choose a physical microphone before sending or approving a mic request. To change the physical mic, stop its route and request it again. **Refresh devices** updates the list after a hardware change.

Only the laptop receiving a microphone needs a virtual input. Check the virtual microphone status on the home screen or open **Settings** before pairing.

- **Mac.** Choose **Set up input**, complete the bundled installer and restart if prompted. Refresh devices and select **SpeakUp Microphone** as the input in the calling or recording app.
- **Windows.** With the standard [VB-CABLE](https://vb-audio.com/Cable/) pair installed, refresh devices and select **CABLE Output** as the input in the calling or recording app. SpeakUp uses **CABLE Input** for the feed when its own virtual microphone is unavailable. Leave the Windows default output on your physical speakers or headphones. The cable is a separate download.
- **Windows test machines.** A working SpeakUp driver takes priority over VB-CABLE. Restart the session after changing virtual devices. The bundled test driver is described below.

### Receive a microphone on Windows (test driver)

The Windows virtual microphone is test-signed. Standard Windows 11 does not load it. Using it means turning on Windows test mode, which weakens the laptop's protection against untrusted drivers. Only do this on a laptop where you accept that risk, and turn it off when you finish testing. Some anti-cheat and protected-media software does not run in test mode. A build for everyday use needs Microsoft driver signing, which this project does not have yet. Sharing a Windows microphone to another laptop needs none of these steps.

The driver has not been run on physical hardware. A faulty driver can crash Windows, so save your work first.

1. Save your BitLocker or device encryption recovery key somewhere off the laptop. Changing firmware settings can make Windows ask for it.
2. If BitLocker is on, run `Suspend-BitLocker -MountPoint C: -RebootCount 2` in an administrator PowerShell. Without the BitLocker command, pause or check device encryption in Windows Settings.
3. Turn Secure Boot off in the laptop's firmware settings.
4. In an administrator PowerShell, run `bcdedit /set testsigning on`, then restart. The desktop shows a test mode watermark.
5. Install SpeakUp. In an administrator PowerShell, trust the build's test certificate:

   ```powershell
   $cer = "$env:LOCALAPPDATA\SpeakUp!\windows-mic\SpeakUpTest.cer"
   Import-Certificate -FilePath $cer -CertStoreLocation Cert:\LocalMachine\Root
   Import-Certificate -FilePath $cer -CertStoreLocation Cert:\LocalMachine\TrustedPublisher
   ```

   Before trusting it, compare `(New-Object System.Security.Cryptography.X509Certificates.X509Certificate2 $cer).Thumbprint` with the thumbprint in the release notes.

   Each build creates its own certificate and discards the private key, so a new build needs this step again.
6. In SpeakUp, open **Settings**, choose **Install test driver**, approve the Windows prompt and read the result message. Choose **Refresh devices**.
7. In the Windows calling or recording app, select **SpeakUp Microphone** as the input.

To undo everything, run these in an administrator PowerShell before uninstalling SpeakUp:

```powershell
$cer = "$env:LOCALAPPDATA\SpeakUp!\windows-mic\SpeakUpTest.cer"
$thumbprint = (New-Object System.Security.Cryptography.X509Certificates.X509Certificate2 $cer).Thumbprint
Start-Process "$env:LOCALAPPDATA\SpeakUp!\windows-mic\SpeakUpMicSetup.exe" -ArgumentList remove -Wait
Remove-Item "Cert:\LocalMachine\Root\$thumbprint", "Cert:\LocalMachine\TrustedPublisher\$thumbprint"
bcdedit /set testsigning off
```

If BitLocker is on, run `Suspend-BitLocker -MountPoint C: -RebootCount 2` again. Then turn Secure Boot back on in the firmware settings, restart, and confirm that BitLocker protection is on again.

### Share speakers with an older version

Older senders can use the host invite as before when the invite format is compatible. To join an older host from an updated laptop, expand **Older host** and enable **Send system audio on approval**. Microphone routing requires updated copies of SpeakUp on both laptops.

Windows support is scoped to system audio on one default shared-mode playback device. Apps routing audio elsewhere, exclusive audio sessions, and protected media can prevent reliable sharing. If the mute check fails, verify the output in Windows Sound settings or use a wired input.

### Choose a network

- **Wi-Fi or LAN.** Connect both laptops to the same local network. The invite includes usable IPv4 and IPv6 addresses on the selected host interface. The sender tries the compatible addresses automatically. Hotspots and guest networks may isolate devices from each other, even when both devices have addresses. Allow SpeakUp! on the trusted network and in the host’s firewall if prompted. SpeakUp! uses UDP port 53772.
- **Direct Ethernet.** Connect the laptops through Ethernet ports or USB Ethernet adapters, then select the host’s Ethernet interface. Without a router, wait for link-local addresses starting with `169.254.` or `fe80:` and refresh the network list. Use those addresses for pairing on the direct cable.
- **Routed fallback.** On by default. SpeakUp tries direct paths first. If there is no local path, routed attempts start immediately. Otherwise distinct routed paths start after 150 ms if needed. The host listens on the selected interface. To connect over the internet, use an address the other laptop can reach, such as a shared private VPN interface. SpeakUp has no public relay or automatic port forwarding. For a local-only invite, expand **Routed fallback on** and clear **Allow routed connections** before creating the session. Invite authentication and approval apply in both modes.

IPv4-only local-only invites also work with older versions of SpeakUp!. Update the sender for an IPv6 or routed invite. On macOS, allow audio and local network access again if pairing or capture stops working after installing a new build.

## Use a cable without sender software

Connect the sender’s headphone or line output to a class-compliant USB stereo line input on the speaker laptop. Select that output on the sender so its speakers stay silent. On the speaker laptop, start **Wired inputs only**, choose **Add wired input**, then select the device and stereo channel pair. On macOS, allow audio input access when prompted. Start with the sender’s hardware level low and raise it until the input is clear. Each sender needs its own stereo pair, and wired inputs can also be added to a network session.

## Build locally

Supported targets are Windows 11 x64 (including the Media Feature Pack on Windows N) and macOS 14.2 or later on Apple silicon or Intel. Install Node.js 22.12 or later, stable Rust, and the platform prerequisites for Tauri 2. On Windows, use the Visual Studio C++ tools and a recent Windows 11 SDK. On macOS, install Xcode. Windows uses WebView2 and the installer can fetch it if it is missing.

```sh
npm ci
npm run build
cargo test --locked --manifest-path src-tauri/Cargo.toml
npm run tauri -- dev
```

To include the virtual microphone in a local installer, build its package first. On macOS run `bash src-tauri/native/mac-microphone/package.sh`. On Windows use a Visual Studio 2026 x64 developer shell with the WDK component and NuGet, then run `./src-tauri/native/windows-mic/build.ps1 -OutputDirectory src-tauri/resources/windows-mic -TestSign`. The desktop CI workflow runs these steps before bundling.

Build installers on the corresponding platform with `npm run tauri -- build --bundles dmg -- --locked` on macOS or `npm run tauri -- build --bundles nsis -- --locked` on Windows. Desktop CI stages unsigned installer artifacts for testing. The hardware qualification record tracks readiness for distribution.

## Audio checks

System audio and microphone senders wake as soon as a 5 ms packet is ready. At 48 kHz with 240-frame callbacks, the initial playout target is 5 ms for direct Ethernet and 10 ms for Wi-Fi or LAN. Larger or uneven device callbacks require additional headroom. The player adjusts for clock drift, fades across short losses, refills after starvation and discards stale audio after a stall.

Run these checks after the frontend build. The first uses synthetic audio over four real loopback streams. The second opens the installed virtual microphone feed with silence.

```sh
SPEAKUP_SOAK_SECONDS=30 cargo test --locked --manifest-path src-tauri/Cargo.toml simultaneous_speakers -- --nocapture
cargo test --locked --manifest-path src-tauri/Cargo.toml installed_microphone -- --ignored
```

### Build the iPhone companion

Use a Mac with Xcode, the iOS platform and an Apple development team for device signing. After `npm ci`, run `npm run tauri -- ios init` once to generate the Xcode project. Set `APPLE_DEVELOPMENT_TEAM` to your team ID and run `npm run tauri -- ios build --open` to build for a connected iPhone with iOS 17 or later. The companion joins a desktop host and supports sending and viewing video. Virtual webcam output runs on desktops.

## Hardware qualification

The end-to-end acceptance targets are p95 ≤60 ms over clean Wi-Fi and p95 ≤40 ms over direct Ethernet. The mixer displays the connection round trip, target buffer duration and packet drops. These figures are separate from end-to-end latency.

| Test | Result |
| --- | --- |
| Windows → Mac, Wi-Fi and direct Ethernet | Pending physical laptops and measurement rig |
| Mac → Windows, Wi-Fi and direct Ethernet | Pending physical laptops and measurement rig |
| Host-only stereo input with no sender software | Pending USB line input and measurement rig |
| Mac full mix to Windows speakers while a Mac recorder captures the Windows mic, independently stop and restart each route | Pending physical laptops |
| Reverse speaker and microphone directions, four-mic recording, permission denial and unplug | Pending physical devices |
| Virtual microphone setup, repair, upgrade and removal on clean Windows and Mac systems | Pending signed installers and physical systems |
| Mac ↔ Windows simultaneous cameras, audio isolation, unplug and permission denial | Pending physical devices |
| iPhone camera to desktop and reverse preview, foreground exit and rejoin | Pending signed device build |
| OBS Virtual Camera in Zoom and Teams, source cleared after stop and disconnect | Pending physical devices and calling apps |
| Four simultaneous sources for 30 minutes | Pending physical devices |

For each network direction, use a two-channel acquisition rig with one channel recording a calibrated reference pulse at source playback and the other recording the host’s wired output. Capture at least 100 pulses, subtract measured fixture delay, and record the median and p95. For one-way speaker shares, check local suppression with a microphone or electrical monitor. For two-way shares, verify return audio is audible, never recaptured and uninterrupted when one direction stops. With four sources, record drop counters, interruptions, and buffer drift. Record OS versions, audio devices, connection type, and result for each test. Repeat with sender exit and forced termination, cable removal, permission denial, and output route changes. Before releasing signed installers, complete the physical tests on both platforms and configure signing and notarization.
