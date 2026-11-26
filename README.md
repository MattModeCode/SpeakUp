# SpeakUp!

Send system audio from a Windows laptop or Mac to one speaker laptop. The speaker laptop can mix up to four sources and adjust their levels independently. Its system output and master volume stay in the operating system’s sound settings.

## Connect two laptops

1. Install SpeakUp! on both laptops. Open **Host audio** on the laptop connected to the speakers.
2. Choose **Shared Wi-Fi or LAN** or **Direct Ethernet**, select the host’s network interface, and start hosting. Copy the invite. Treat it as a password for the current session.
3. Open **Send audio** on the other laptop. Enter its name, paste the invite, and send the request. Approve the request on the speaker laptop.
4. On Windows, keep audio playing throughout the sender’s mute check. On macOS, allow system audio recording when prompted and play a sound to confirm capture. While sharing, the sender’s local playback is suppressed and the host’s mixer controls the incoming level.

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

Build installers on the corresponding platform with `npm run tauri -- build --bundles dmg -- --locked` on macOS or `npm run tauri -- build --bundles nsis -- --locked` on Windows. Desktop CI stages unsigned installer artifacts for testing. The hardware qualification record tracks readiness for distribution.

## Hardware qualification

The end-to-end acceptance targets are p95 ≤60 ms over clean Wi-Fi and p95 ≤40 ms over direct Ethernet. The mixer displays jitter-buffer duration and packet drops. These figures are separate from end-to-end latency.

| Test | Result |
| --- | --- |
| Windows → Mac, Wi-Fi and direct Ethernet | Pending physical laptops and measurement rig |
| Mac → Windows, Wi-Fi and direct Ethernet | Pending physical laptops and measurement rig |
| Host-only stereo input with no sender software | Pending USB line input and measurement rig |
| Four simultaneous sources for 30 minutes | Pending physical devices |

For each network direction, use a two-channel acquisition rig with one channel recording a calibrated reference pulse at source playback and the other recording the host’s wired output. Capture at least 100 pulses, subtract measured fixture delay, and record the median and p95. Check the sender separately with a microphone or electrical monitor to confirm it remains silent. With four sources, record drop counters, interruptions, and buffer drift. Record OS versions, audio devices, connection type, and result for each test. Repeat with sender exit and forced termination, cable removal, permission denial, and output route changes. Before releasing signed installers, complete the physical tests on both platforms and configure signing and notarization.
