# SpeakUp!

Pair Windows and Mac laptops to share cameras, speakers and microphones over the same connection. An iPhone can join a desktop session for video. Each receiving laptop can mix up to four microphones into **SpeakUp Microphone**, the input selectable in calling and recording apps. The speaker mixer has its own four inputs.

## Connect two devices

1. On either laptop, choose **Host a session**. Select **Shared Wi-Fi or LAN** or **Direct Ethernet**, select the network interface, and start hosting. Copy the invite and share it privately with the other laptop.
2. On the other device, choose **Join a session** if shown, enter its name and paste the invite. Approve the pairing request on the host.
3. Under **Speakers** or **Microphones**, select the paired device and audio direction. Request sharing and approve it on the other laptop. Both laptops can stop a route. **Stop session** disconnects all routes on that laptop.

### Share a camera

Update both devices before pairing. In **Cameras**, choose the paired device. Each device can send one camera and receive one camera at the same time.

- To use the other device’s camera, choose **Use their camera here** and **Request camera**. The owner selects **Your camera** and chooses **Share my camera** or **Decline**.
- To offer your camera, select it under **Your camera**, choose **Share my camera with them** and select **Offer my camera**. The other person chooses **Accept camera** or **Decline**.
- Allow camera access on the sending device if prompted. Both devices show a preview. **Stop camera** on the sender or **Stop receiving** on the receiver ends that direction. Sharing also ends on disconnect. A new request needs fresh approval.

Pairing alone never starts video. SpeakUp! sends video over the existing encrypted connection at up to 720p and about 15 frames per second. Audio needs separate approval. If a camera is unplugged, choose **Refresh cameras** and request sharing again. On iPhone, keep SpeakUp! in the foreground.

### Use the received camera in Zoom, Teams or a recorder

Only the receiving computer needs [OBS Studio](https://obsproject.com/download). Skip these steps for the in-app preview.

1. Below the incoming preview, expand **Use as a webcam in other apps** and choose **Copy OBS link**.
2. In OBS, add a [Browser source](https://obsproject.com/kb/browser-source). Paste the link into **URL** and set the width to 1280 and height to 720.
3. Open [Virtual Camera settings](https://obsproject.com/kb/virtual-camera-guide) in OBS. Choose **Source** and select that Browser source so other scenes stay private. Choose **Start Virtual Camera**.
4. Select **OBS Virtual Camera** in your calling or recording app. Leave OBS and SpeakUp! running.

The link works only on the receiving computer. Keep it private. Any local app with the link can read the video until the route ends. Paste a new link into OBS each time you connect. Stop the virtual camera in OBS when finished.

### Use Windows speakers and a Windows microphone from a Mac

On the Mac, request **This laptop’s audio to their speakers** with the Windows laptop selected. Approve on Windows. The Mac sends its full system mix and suppresses local playback while sharing.

On the Mac, open **Microphones** and choose **Set up microphone input**. Complete the bundled installer, restart if prompted, then choose **Refresh devices**. Select **Their microphone to this laptop’s apps** and request microphone sharing. On Windows, choose the physical mic and approve. In the Mac calling or recording app, select **SpeakUp Microphone** as the input. Stopping speaker sharing leaves the microphone available, and vice versa. Reverse the directions to use the Mac’s hardware from Windows.

Only the laptop receiving microphone audio needs the virtual device. Once installed, the device stays available and supplies silence when no audio arrives. The receiving laptop can mute and adjust each connected mic. If a physical mic is unplugged, refresh devices, choose another mic and request the route again. When the physical microphone picks up sound from nearby speakers, use headphones or move the mic farther away.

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
6. In SpeakUp, start hosting or join the other laptop's session, so the setup button appears. Open **Microphones**, choose **Set up microphone input**, approve the Windows prompt and read the result message. Choose **Refresh devices**.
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

- **Shared Wi-Fi or LAN.** Connect both laptops to the same local network. The invite includes usable IPv4 and IPv6 addresses on the selected host interface. The sender tries the compatible addresses automatically. Hotspots and guest networks may isolate devices from each other, even when both devices have addresses. Allow SpeakUp! on the trusted network and in the host’s firewall if prompted. SpeakUp! uses UDP port 53772.
- **Direct Ethernet.** Connect the laptops through Ethernet ports or USB Ethernet adapters, then select the host’s Ethernet interface. Without a router, wait for link-local addresses starting with `169.254.` or `fe80:` and refresh the network list. Use those addresses for pairing on the direct cable.
- **Routed networks.** If a trusted network routes traffic between the laptops, open **Advanced network settings** on the host and enable **Allow routed connections**. Select the host interface whose address the sender can reach. Interfaces marked **virtual** may belong to a VPN, a virtual machine, or Internet Sharing. Select one explicitly when that is the intended connection. This setting is off by default. Invite authentication and host approval still apply.

IPv4-only same-network invites also work with older versions of SpeakUp!. Update the sender for an IPv6 or routed invite. On macOS, allow audio and local network access again if pairing or capture stops working after installing a new build.

## Use a cable without sender software

Connect the sender’s headphone or line output to a class-compliant USB stereo line input on the speaker laptop. Select that output on the sender so its speakers stay silent. On the speaker laptop, start **Wired inputs only**, choose **Add wired input**, then select the device and stereo channel pair. On macOS, allow audio input access when prompted. Start with the sender’s hardware level low and raise it until the input is clear. Each sender needs its own stereo pair, and wired inputs can also be added to a network session.

## Build locally

Supported targets are Windows 11 x64 and macOS 14.2 or later on Apple silicon or Intel. Install Node.js 22.12 or later, stable Rust, and the platform prerequisites for Tauri 2. On Windows, use the Visual Studio C++ tools and a recent Windows 11 SDK. On macOS, install Xcode. Windows uses WebView2 and the installer can fetch it if it is missing.

```sh
npm ci
npm run build
cargo test --locked --manifest-path src-tauri/Cargo.toml
npm run tauri -- dev
```

To include the virtual microphone in a local installer, build its package first. On macOS run `bash src-tauri/native/mac-microphone/package.sh`. On Windows use a Visual Studio 2026 x64 developer shell with the WDK component and NuGet, then run `./src-tauri/native/windows-mic/build.ps1 -OutputDirectory src-tauri/resources/windows-mic -TestSign`. The desktop CI workflow runs these steps before bundling.

Build installers on the corresponding platform with `npm run tauri -- build --bundles dmg -- --locked` on macOS or `npm run tauri -- build --bundles nsis -- --locked` on Windows. Desktop CI stages unsigned installer artifacts for testing. The hardware qualification record tracks readiness for distribution.

### Build the iPhone companion

Use a Mac with Xcode, the iOS platform and an Apple development team for device signing. After `npm ci`, run `npm run tauri -- ios init` once to generate the Xcode project. Set `APPLE_DEVELOPMENT_TEAM` to your team ID and run `npm run tauri -- ios build --open` to build for a connected iPhone with iOS 17 or later. The companion joins a desktop host and supports sending and viewing video. Virtual webcam output runs on desktops.

## Hardware qualification

The end-to-end acceptance targets are p95 ≤60 ms over clean Wi-Fi and p95 ≤40 ms over direct Ethernet. The mixer displays jitter-buffer duration and packet drops. These figures are separate from end-to-end latency.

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

For each network direction, use a two-channel acquisition rig with one channel recording a calibrated reference pulse at source playback and the other recording the host’s wired output. Capture at least 100 pulses, subtract measured fixture delay, and record the median and p95. Check the sender separately with a microphone or electrical monitor to confirm it remains silent. With four sources, record drop counters, interruptions, and buffer drift. Record OS versions, audio devices, connection type, and result for each test. Repeat with sender exit and forced termination, cable removal, permission denial, and output route changes. Before releasing signed installers, complete the physical tests on both platforms and configure signing and notarization.
