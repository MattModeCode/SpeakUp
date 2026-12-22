import { invoke } from "@tauri-apps/api/core";
import { attachPreview } from "./video";
import "./design-system/tokens.css";
import "./design-system/bundle.css";
import "./styles.css";

type Source = {
  id: string;
  name: string;
  kind: "network" | "wired";
  status?: "checking" | "connected";
  volume: number;
  muted: boolean;
  level: number;
  bufferMs: number;
  drops: number;
};
type Pending = { id: string; name: string; pairing: boolean };
type Peer = { id: string; name: string; rttMs: number; camera: boolean; audio: boolean };
type RouteKind = "speaker" | "microphone" | "camera";
type Route = Volume & {
  flowing: boolean; prompt: string | null; deviceId: string | null;
  id: string; peerId: string; kind: RouteKind; direction: "send" | "receive";
  status: "requested" | "approval" | "active"; level: number; drops: number; bufferMs: number;
};
type Webcam = {
  setup: "checking" | "missing" | "ready" | "approval" | "restart" | "move" | "unavailable" | "unsupported";
  live: boolean;
  error: string | null;
};
type Session = {
  webcam: Webcam;
  role: "idle" | "host" | "sender" | "peer";
  phase: string;
  message: string | null;
  invite: string | null;
  output: string | null;
  sources: Source[];
  pending: Pending[];
  peers: Peer[];
  routes: Route[];
};
type Devices = {
  mobile: boolean;
  cameras: {id: string; name: string}[];
  microphoneFeed: "speakup" | "cable" | null; windows: boolean; outputName: string | null;
  microphones: {id: string; name: string}[];
  interfaces: { id: string; address: string; addresses: string[]; name: string; isVirtual: boolean }[];
  inputs: { id: string; name: string; channels: number }[];
};

function element<T extends HTMLElement = HTMLElement>(id: string): T {
  const found = document.getElementById(id);
  if (!found) throw new Error(`Missing #${id}`);
  return found as T;
}

function within<T extends Element = HTMLElement>(parent: Element, selector: string): T {
  const found = parent.querySelector(selector);
  if (!found) throw new Error(`Missing ${selector}`);
  return found as T;
}

function writeText(target: HTMLElement, text: string) {
  if (target.textContent !== text) target.textContent = text;
}

const audioTitle = element("audio-title");
const mixerTitle = element("mixer-title");
const hostMode = element<HTMLButtonElement>("host-mode");
const sendMode = element<HTMLButtonElement>("send-mode");
const hostForm = element<HTMLFormElement>("host-form");
const sendForm = element<HTMLFormElement>("send-form");
const hostNetwork = element<HTMLSelectElement>("host-network");
const hostInterface = element<HTMLSelectElement>("host-interface");
const hostRouted = element<HTMLInputElement>("host-routed");
const hostHint = element("host-hint");
const startHost = element<HTMLButtonElement>("start-host");
const stop = element<HTMLButtonElement>("stop");
const hostInvite = element<HTMLInputElement>("host-invite");
const senderName = element<HTMLInputElement>("sender-name");
const senderInvite = element<HTMLInputElement>("sender-invite");
const wiredForm = element<HTMLFormElement>("wired-form");
const wiredDevice = element<HTMLSelectElement>("wired-device");
const wiredPair = element<HTMLSelectElement>("wired-pair");
const wiredName = element<HTMLInputElement>("wired-name");
const showWired = element<HTMLButtonElement>("show-wired");
const addInput = element<HTMLButtonElement>("add-input");
const notice = element("audio-notice");
const noticeMessage = element("audio-message");
const audioNav = element<HTMLButtonElement>("audio-nav");
const settingsNav = element<HTMLButtonElement>("settings-nav");
const sourceList = element("sources");
const requestList = element("requests");
const sourceTemplate = element<HTMLTemplateElement>("source-template");
const requestTemplate = element<HTMLTemplateElement>("request-template");

let devices: Devices = { mobile: false, cameras: [], interfaces: [], inputs: [], microphones: [], microphoneFeed: null, windows: false, outputName: null };
let state: Session = {
  webcam: { setup: "checking", live: false, error: null },
  role: "idle", phase: "idle", message: null, invite: null, output: null, sources: [], pending: [], peers: [], routes: [],
};
let noticeText: string | null = null;
let noticeError = false;
let dismissedBackendNotice: string | null = null;
let busy = false;
let sessionVersion = 0;

type Volume = Pick<Source, "volume" | "muted">;
type SourceRow = {
  item: HTMLLIElement;
  slider: HTMLInputElement;
  meter: HTMLMeterElement;
  mute: HTMLButtonElement;
  volume: HTMLOutputElement;
  name: HTMLElement;
  description: HTMLElement;
  icon: SVGUseElement;
  remove: HTMLButtonElement;
  active: boolean;
  wanted: Volume | null;
  sending: boolean;
};
const sourceRows = new Map<string, SourceRow>();
const requestRows = new Map<string, HTMLLIElement>();

function showNotice(message: string | null, isError = true) {
  noticeText = message;
  noticeError = isError;
  renderNotice();
}

function renderNotice() {
  const message = noticeText ?? (state.role !== "sender" && state.message !== dismissedBackendNotice ? state.message : null);
  notice.hidden = !message;
  notice.dataset.error = String(noticeText ? noticeError : state.role === "idle");
  writeText(noticeMessage, message ?? "");
}

function errorMessage(error: unknown) {
  return error instanceof Error ? error.message : typeof error === "string" ? error : "SpeakUp! encountered a problem.";
}

function sessionTitle() {
  return state.role === "idle" ? element("welcome") : audioTitle;
}

function navigate(page: "audio" | "settings") {
  const audio = page === "audio";
  element("audio-page").hidden = !audio;
  element("settings-page").hidden = audio;
  audioNav.toggleAttribute("aria-current", audio);
  settingsNav.toggleAttribute("aria-current", !audio);
  (audio ? audioNav : settingsNav).setAttribute("aria-current", "page");
  (audio ? sessionTitle() : element("settings-title")).focus();
}

function setRole(role: "host" | "sender") {
  const hosting = role === "host";
  hostMode.setAttribute("aria-pressed", String(hosting));
  sendMode.setAttribute("aria-pressed", String(!hosting));
  hostForm.hidden = !hosting;
  sendForm.hidden = hosting;
  if (hosting) renderNetworkDetails();
  else writeText(element("intro-copy"), "Paste the invite from the other device. Once paired, you choose which devices to share.");
  showNotice(null);
}

function resetSelect(select: HTMLSelectElement, options: HTMLOptionElement[], placeholder: string) {
  const previous = select.value;
  if (options.length === 0) options.push(new Option(placeholder, ""));
  select.replaceChildren(...options);
  if (options.some((option) => option.value === previous)) select.value = previous;
}

function directRank(network: Devices["interfaces"][number]) {
  if (network.addresses.some((address) => address.startsWith("169.254."))) return 0;
  if (/ethernet|thunderbolt/i.test(network.name)) return 1;
  if (network.addresses.some((address) => /^fe[89ab][0-9a-f]:/i.test(address))) return 2;
  return 3;
}

function renderNetworkDetails() {
  const wired = hostNetwork.value === "wired";
  const direct = hostNetwork.value === "direct";
  const selected = devices.interfaces.find(({ id }) => id === hostInterface.value);
  const inviteAddresses = element("invite-addresses");
  inviteAddresses.hidden = wired || !selected || selected.addresses.length < 2;
  writeText(inviteAddresses, selected ? `Available addresses include ${selected.addresses.join(", ")}.` : "");
  element("network-options").hidden = wired;
  hostRouted.disabled = wired;
  startHost.disabled = !wired && !selected;
  writeText(element("network-summary"), hostRouted.checked ? "Routed fallback on" : "Local network only");
  const hint = wired
    ? "Connect a stereo line input to this laptop, then add it as a source in the mixer."
    : !devices.interfaces.length
      ? "No usable network interface found. Connect both laptops to the same Wi-Fi or try Ethernet, then refresh."
      : !selected
        ? "Select a network interface that the sending laptop can reach."
        : direct
          ? "Choose Ethernet for a direct cable. Without a router, look for an address starting with 169.254 or fe80."
          : "";
  writeText(hostHint, hint);
  hostHint.hidden = !hint;
  writeText(within(startHost, "span"), wired ? "Open wired mixer" : "Create session");
  if (!hostForm.hidden) writeText(element("intro-copy"), wired ? "Mix stereo inputs from a USB audio interface on this device." : "Share cameras, system audio and microphones in both directions over a private, peer-to-peer connection.");
}

function renderInterfaces(preferLinkLocal = false) {
  const wired = hostNetwork.value === "wired";
  const direct = hostNetwork.value === "direct";
  const networks = [...devices.interfaces];
  // The backend lists the likeliest shared network first and virtual adapters last.
  if (direct) networks.sort((a, b) => Number(a.isVirtual) - Number(b.isVirtual) || directRank(a) - directRank(b));
  const hadAddress = !!hostInterface.value;
  const onlyVirtual = networks.length > 0 && networks.every(({ isVirtual }) => isVirtual);
  const options = networks.map(({ id, address, name, isVirtual }) => new Option(`${name} · ${address}${isVirtual ? " · virtual" : ""}`, id));
  // Never preselect a virtual adapter: another laptop usually cannot reach it.
  if (onlyVirtual) options.unshift(new Option("Choose an address", ""));
  resetSelect(hostInterface, options, "No network addresses found");
  const ethernet = networks.find((network) => !network.isVirtual && directRank(network) <= 1);
  if (direct && ethernet && (preferLinkLocal || !hadAddress)) hostInterface.value = ethernet.id;
  hostInterface.hidden = wired;
  hostInterface.disabled = wired || networks.length === 0;
  element("interface-label").hidden = wired;
  element("refresh-network").hidden = wired;
  renderNetworkDetails();
}

function renderPairs() {
  const input = devices.inputs.find(({ id }) => id === wiredDevice.value);
  const count = Math.min(128, Math.floor((input?.channels ?? 0) / 2));
  resetSelect(wiredPair, Array.from({ length: count }, (_, index) => new Option(`${index * 2 + 1} and ${index * 2 + 2}`, String(index))), "No stereo channels");
  wiredPair.disabled = !count;
  addInput.disabled = !count || speakerInputs() >= 4;
}

function renderInputs() {
  const inputs = devices.inputs.filter(({ channels }) => channels >= 2);
  const options = inputs.length
    ? [new Option("Select a stereo input", ""), ...inputs.map(({ id, name }) => new Option(name, id))]
    : [];
  resetSelect(wiredDevice, options, "No stereo devices");
  wiredDevice.disabled = inputs.length === 0;
  element("wired-hint").hidden = !!inputs.length;
  renderPairs();
}

async function refreshDevices() {
  try {
    devices = await invoke<Devices>("get_devices");
    renderInterfaces();
    renderInputs();
    renderMicrophones();
    resetSelect(cameraDevice, devices.cameras.map(({ id, name }) => new Option(name, id)), "No camera available");
    if (devices.mobile) {
      hostMode.parentElement!.hidden = true;
      element("legacy-sender").closest("details")!.hidden = true;
      element("virtual-title").parentElement!.hidden = true;
      element("local-input").closest<HTMLElement>(".local")!.hidden = true;
      if (!hostForm.hidden) setRole("sender");
      writeText(element("intro-copy"), "Join a desktop session to share your camera or view the host’s camera. Keep SpeakUp! open while sharing.");
    }
    renderRoutes();
  } catch (error) {
    showNotice(errorMessage(error));
  }
}

function showWiredForm(open: boolean, focus = false) {
  wiredForm.hidden = !open;
  showWired.setAttribute("aria-expanded", String(open));
  if (open) {
    if (focus) element("wired-title").focus();
    void refreshDevices();
  } else if (focus) {
    showWired.focus();
  }
}

async function changeSession(command: string, args?: Record<string, unknown>) {
  if (busy) return false;
  busy = true;
  sessionVersion++;
  sessionTitle().focus();
  element("audio-page").setAttribute("aria-busy", "true");
  dismissedBackendNotice = state.message;
  showNotice(null);
  try {
    await invoke(command, args);
    await refreshState();
    return true;
  } catch (error) {
    showNotice(errorMessage(error));
    return false;
  } finally {
    busy = false;
    element("audio-page").removeAttribute("aria-busy");
  }
}

async function runAction(command: string, args?: Record<string, unknown>) {
  dismissedBackendNotice = state.message;
  showNotice(null);
  try {
    await invoke(command, args);
    await refreshState();
    return true;
  } catch (error) {
    showNotice(errorMessage(error));
    return false;
  }
}

function updateControls(row: SourceRow, value: Volume) {
  const volume = Math.round(value.volume);
  const muted = String(value.muted);
  if (row.slider.value !== String(volume)) row.slider.value = String(volume);
  if (row.slider.getAttribute("aria-valuetext") !== `${volume}%`) row.slider.setAttribute("aria-valuetext", `${volume}%`);
  writeText(row.volume, `${volume}%`);
  row.mute.setAttribute("aria-pressed", muted);
}

async function setVolume(id: string, row: SourceRow, value: Volume, route = false) {
  row.wanted = value;
  updateControls(row, value);
  if (row.sending) return;
  row.sending = true;
  try {
    while (row.active && row.wanted) {
      const sent: Volume = row.wanted;
      await invoke(route ? "set_route" : "set_source", { id, ...sent });
      if (row.wanted === sent) {
        await refreshState();
        if (row.wanted === sent) row.wanted = null;
      }
    }
  } catch (error) {
    row.wanted = null;
    if (row.active) showNotice(errorMessage(error));
  } finally {
    row.sending = false;
    const current = (route ? state.routes : state.sources).find((source) => source.id === id);
    if (row.active && current) updateControls(row, current);
  }
}

function makeSource(source: Pick<Source, "id">, list: HTMLElement = sourceList, route = false): SourceRow {
  const item = sourceTemplate.content.firstElementChild!.cloneNode(true) as HTMLLIElement;
  const row: SourceRow = {
    item, slider: within(item, "input"), meter: within(item, "meter"), mute: within(item, ".source-mute"),
    volume: within(item, "output"), name: within(item, "h3"), description: within(item, ".source-detail"),
    icon: within(item, "use"), remove: within(item, ".source-remove"), active: true, wanted: null, sending: false,
  };
  row.slider.addEventListener("input", () => {
    void setVolume(source.id, row, { volume: Number(row.slider.value), muted: row.mute.getAttribute("aria-pressed") === "true" }, route);
  });
  row.mute.addEventListener("click", () => {
    void setVolume(source.id, row, { volume: Number(row.slider.value), muted: row.mute.getAttribute("aria-pressed") !== "true" }, route);
  });
  row.remove.addEventListener("click", () => {
    if (row.remove.disabled) return;
    row.remove.disabled = true;
    void runAction(route ? "stop_route" : "remove_source", { id: source.id }).finally(() => { row.remove.disabled = false; });
  });
  list.append(item);
  return row;
}

function speakerInputs() {
  return state.sources.length + state.routes.filter(r => r.kind === "speaker" && r.direction === "receive").length;
}

function renderSources() {
  const present = new Set(state.sources.map(({ id }) => id));
  for (const [id, row] of sourceRows) {
    if (present.has(id)) continue;
    if (row.item.contains(document.activeElement)) (state.role === "host" ? mixerTitle : audioTitle).focus();
    row.active = false;
    row.item.remove();
    sourceRows.delete(id);
  }

  for (const source of state.sources) {
    let row = sourceRows.get(source.id);
    if (!row) {
      row = makeSource(source);
      sourceRows.set(source.id, row);
    }
    writeText(row.name, source.name);
    const isNetwork = source.kind === "network";
    row.icon.setAttribute("href", isNetwork ? "#link-icon" : "#cable-icon");
    const detail = source.status === "checking"
      ? isNetwork ? "Waiting for audio" : "Opening wired input"
      : isNetwork ? `Connected · ${Math.round(source.bufferMs)} ms buffer` : "Wired input · Connected";
    writeText(row.description, detail);
    row.description.title = isNetwork ? `${source.drops} dropped audio packets` : "";
    row.meter.value = source.status === "checking" ? 0 : Math.min(1, Math.max(0, source.level));
    row.meter.setAttribute("aria-label", `${source.name} audio level`);
    row.slider.setAttribute("aria-label", `${source.name} volume`);
    row.remove.setAttribute("aria-label", `Disconnect ${source.name}`);
    row.remove.title = `Disconnect ${source.name}`;
    if (!row.wanted) updateControls(row, source);
    row.mute.setAttribute("aria-label", `Mute ${source.name}`);
  }
  const count = speakerInputs();
  element("sources-empty").hidden = !!state.invite || count > 0;
  writeText(element("source-count"), String(state.sources.length));
  showWired.disabled = count >= 4 && wiredForm.hidden;
  addInput.disabled = !wiredPair.value || count >= 4;
}

function renderRequests() {
  const present = new Set(state.pending.map(({ id }) => id));
  for (const [id, item] of requestRows) {
    if (present.has(id)) continue;
    if (item.contains(document.activeElement)) (state.role === "host" ? mixerTitle : audioTitle).focus();
    item.remove();
    requestRows.delete(id);
  }

  for (const request of state.pending) {
    if (requestRows.has(request.id)) continue;
    const item = requestTemplate.content.firstElementChild!.cloneNode(true) as HTMLLIElement;
    writeText(within(item, "strong"), request.pairing ? `Pair with ${request.name}` : `Play system audio from ${request.name}`);
    for (const [selector, allow] of [[".decline", false], [".allow", true]] as const) {
      const button = within<HTMLButtonElement>(item, selector);
      button.setAttribute("aria-label", `${allow ? "Allow" : "Decline"} ${request.name}`);
      button.addEventListener("click", () => {
        const buttons = item.querySelectorAll("button");
        buttons.forEach((control) => { control.disabled = true; });
        void runAction("decide_sender", { id: request.id, allow })
          .finally(() => { buttons.forEach((control) => { control.disabled = false; }); });
      });
    }
    requestList.append(item);
    requestRows.set(request.id, item);
  }
  element("pending-panel").hidden = !state.pending.length;
  const waiting = state.pending.length + state.routes.filter(r => r.status === "approval").length;
  element("rail-badge").hidden = !waiting;
  audioNav.setAttribute("aria-label", waiting ? `Session, ${waiting} request${waiting === 1 ? "" : "s"}` : "Session");
}

const senderPhases: Record<string, [string, string]> = {
  connecting: ["Connecting", "Connecting to the host."],
  waiting: ["Waiting for approval", "Ask the host to allow your join request."],
  checking: ["Checking audio", "Play a sound on this laptop to complete the audio check."],
  streaming: ["Sending audio", "This laptop’s audio is playing through the host. Local playback is suppressed."],
  stopping: ["Stopping", "Closing the connection and restoring local playback."],
};

function renderState(previousRole: Session["role"]) {
  const { role, phase, message, invite, output } = state;
  const hosting = role === "host";
  const sending = role === "sender";
  const paired = role === "peer";
  const active = hosting || sending || paired;
  const hostTitle = phase === "starting" ? "Starting host" : phase === "stopping" ? "Stopping" : "Hosting";
  const title = hosting ? hostTitle : paired && phase === "paired" ? "Paired" : sending || paired ? (senderPhases[phase]?.[0] ?? "Joining mixer") : "Idle";
  const openPage = !element("audio-page").hidden;
  const roleChange = role !== previousRole;
  const focusTitle = roleChange && openPage && element("audio-page").contains(document.activeElement);
  element("idle-panel").hidden = active;
  element("host-panel").hidden = !hosting;
  element("sender-panel").hidden = !sending && !(paired && phase !== "paired");
  element("session-head").hidden = !active;
  if (focusTitle) sessionTitle().focus();
  element("wired-panel").hidden = !hosting || phase !== "hosting";
  element("routes-panel").hidden = !state.peers.length;
  element("invite-tip").hidden = !!state.peers.length;
  if (roleChange && !hosting) showWiredForm(false);
  stop.disabled = phase === "stopping";
  writeText(audioTitle, hosting && !invite && phase === "hosting" ? "Wired mixer" : state.peers.length ? "Session mixer" : hosting ? "Host session" : "Join session");
  writeText(element("rail-status"), !active ? "Offline" : state.peers.length ? "Connected" : title);
  element("rail-status").classList.toggle("live", !!state.peers.length);
  writeText(element("sender-title"), title);
  writeText(element("sender-status"), message ?? senderPhases[phase]?.[1] ?? "Setting up the session.");
  element("invite-panel").hidden = !invite;
  if (hostInvite.value !== (invite ?? "")) hostInvite.value = invite ?? "";
  writeText(element("output-name"), output ? `Output: ${output}` : "System default output");
  writeText(element("speaker-output"), output ?? devices.outputName ?? "System default output");
  renderRequests();
  renderSources();
  renderRoutes();
  renderNotice();
}

const micDevice = element<HTMLSelectElement>("microphone-device");
const installMic = element<HTMLButtonElement>("install-microphone");

function renderMicrophones() {
  resetSelect(micDevice, devices.microphones.map(({ id, name }) => new Option(name, id)), "No microphone available");
  micDevice.disabled = !devices.microphones.length;
  const ready = devices.microphoneFeed === "speakup";
  const cable = devices.microphoneFeed === "cable";
  const hint = ready
    ? "Select SpeakUp Microphone as the input in your call or recording app."
    : cable ? "Received mics go to VB-CABLE. Choose CABLE Output in your call or recording app."
    : devices.windows
      ? "To receive, install VB-CABLE and refresh devices. The bundled test driver requires Windows test mode. Sending needs neither."
      : "To receive a mic in your apps, install SpeakUp Microphone and refresh devices.";
  writeText(element("mic-readiness"), hint);
  writeText(element("setup-hint"), hint);
  writeText(element("local-output"), devices.outputName ?? "No speaker detected");
  writeText(element("local-input"), devices.microphones[0]?.name ?? "No mic detected");
  writeText(element("mic-settings"), ready ? "Ready · Manage" : cable ? "VB-CABLE · Manage" : "Set up input");
  for (const button of [installMic, element("setup-mic")]) {
    writeText(button, ready ? "Repair input" : devices.windows ? "Install test driver" : "Set up input");
    button.hidden = cable;
  }
}

element("mic-settings").addEventListener("click", () => {
  navigate("settings");
  element("virtual-title").focus();
});
const setupMic = element<HTMLButtonElement>("setup-mic");
async function setupMicrophone() {
  setupMic.disabled = installMic.disabled = true;
  const report = (text: string, error: boolean) => {
    if (element("settings-page").hidden) showNotice(text, error);
    else writeText(element("setup-result"), text);
  };
  try {
    await invoke("install_microphone");
    report("Complete microphone setup, then refresh devices.", false);
  } catch (error) {
    report(errorMessage(error), true);
  } finally {
    setupMic.disabled = installMic.disabled = false;
  }
}
for (const button of [setupMic, installMic]) button.addEventListener("click", setupMicrophone);
for (const id of ["check-mic", "refresh-microphones"]) {
  element(id).addEventListener("click", () => {
    writeText(element("setup-result"), "");
    void refreshDevices();
  });
}

const setupWebcam = element<HTMLButtonElement>("setup-webcam");
const removeWebcam = element<HTMLButtonElement>("remove-webcam");
const checkWebcam = element<HTMLButtonElement>("check-webcam");
let webcamAction: "install" | "remove" | "check" | null = null;
let nextCameraCheck = 0;

function renderWebcam() {
  const { setup, live, error } = state.webcam;
  const hidden = devices.mobile || setup === "unsupported";
  element("local-camera").hidden = element("webcam-panel").hidden = element("webcam-line").hidden = hidden;
  if (hidden) return;

  const ready = setup === "ready";
  const sharingOnly = setup === "unavailable" && !devices.windows;
  element("webcam-help").hidden = sharingOnly;
  checkWebcam.hidden = sharingOnly;
  writeText(element("camera-settings"), sharingOnly ? "Share this Mac’s camera"
    : ready ? "Ready · Manage" : setup === "missing" ? "Set up input" : "Camera settings");
  const messages = {
    checking: "Checking for SpeakUp Camera…",
    missing: "Set up SpeakUp Camera to use received video in Zoom, Teams and other apps.",
    ready: live ? "Select SpeakUp Camera in Zoom, Teams or your recording app." : "SpeakUp Camera is ready. Receive a camera to send video to apps.",
    approval: "Approve the camera extension in System Settings if prompted. Waiting for macOS…",
    restart: "Restart your Mac to finish changing SpeakUp Camera.",
    move: "Move SpeakUp! to Applications and reopen it to set up the camera.",
    unavailable: devices.windows ? "Install a build with the Windows camera installer to use SpeakUp Camera."
      : "You can share this Mac’s camera and preview incoming video. Using received video in Mac apps requires a signed camera extension.",
    unsupported: "",
  };
  const status = webcamAction === "install" ? "Setting up SpeakUp Camera…"
    : webcamAction === "remove" ? "Removing SpeakUp Camera…" : error || messages[setup];
  writeText(element("webcam-status"), sharingOnly
    ? "No setup needed on this Mac. Set up SpeakUp Camera on the computer receiving your video."
    : status);
  const instructions = devices.windows ? "Set up the camera input once on this PC. Approve the administrator prompt, then request the other device’s camera."
    : "Allow the camera extension in System Settings when prompted.";
  writeText(element("webcam-result"), sharingOnly
    ? "Pair the devices, select your camera and choose Offer my camera. Allow camera access when prompted. On Windows, set up SpeakUp Camera and accept the offer. " + status
    : setup === "missing" && !webcamAction && !error ? instructions : status);
  writeText(element("manage-webcam"), setup === "missing" ? "Set up camera input" : "Camera settings");
  writeText(setupWebcam, ready ? "Repair camera input" : "Set up camera input");
  setupWebcam.hidden = !ready && setup !== "missing";
  removeWebcam.hidden = !ready;
  setupWebcam.disabled = removeWebcam.disabled = checkWebcam.disabled = !!webcamAction;
  if (setup === "approval" && Date.now() >= nextCameraCheck && !webcamAction) void manageCamera("check");
}

async function manageCamera(action: NonNullable<typeof webcamAction>) {
  if (webcamAction) return;
  webcamAction = action;
  renderWebcam();
  try {
    await invoke("manage_camera", { action });
  } catch (error) {
    showNotice(errorMessage(error));
  } finally {
    nextCameraCheck = Date.now() + 1500;
    webcamAction = null;
    renderWebcam();
  }
}

for (const id of ["manage-webcam", "camera-settings"]) {
  element(id).addEventListener("click", () => {
    navigate("settings");
    element("webcam-title").focus();
  });
}
setupWebcam.addEventListener("click", () => void manageCamera("install"));
removeWebcam.addEventListener("click", () => void manageCamera("remove"));
checkWebcam.addEventListener("click", () => void manageCamera("check"));

const cameraDevice = element<HTMLSelectElement>("camera-device");
const cameraAction = element<HTMLButtonElement>("camera-action");
const cameraNav = element<HTMLButtonElement>("camera-nav");
cameraDevice.addEventListener("change", renderRoutes);
document.addEventListener("visibilitychange", () => {
  if (devices.mobile && document.hidden && state.role === "peer") {
    void changeSession("stop_session");
  }
});
element("refresh-cameras").addEventListener("click", () => {
  void refreshDevices();
  void manageCamera("check");
});

function goToCameras() {
  navigate("audio");
  element("camera-routes-title").focus();
  element("camera-routes").scrollIntoView({ block: "start" });
}
cameraNav.addEventListener("click", goToCameras);
cameraAction.addEventListener("click", () => {
  const id = cameraAction.dataset.stop;
  if (id) void runAction("stop_route", { id });
  else goToCameras();
});

function peerName(peer: Peer) {
  const duplicate = state.peers.some((p) => p.id !== peer.id && p.name === peer.name);
  return duplicate ? `${peer.name} (#${peer.id})` : peer.name;
}

function renderCameraStatus(selected?: Peer) {
  const cameras = state.routes.filter((route) => route.kind === "camera");
  const outgoing = cameras.find((route) => route.direction === "send");
  const sharing = outgoing?.status === "active" ? outgoing : null;
  const pending = cameras.find((route) => route.status === "approval");
  const busy = !!outgoing && outgoing.status !== "approval";
  cameraNav.hidden = element("routes-panel").hidden;
  cameraDevice.disabled = !devices.cameras.length || busy;
  if (busy && outgoing.deviceId && cameraDevice.value !== outgoing.deviceId) cameraDevice.value = outgoing.deviceId;
  element("camera-badge").hidden = !pending;
  cameraNav.setAttribute("aria-label", pending ? "Cameras, request awaiting approval" : "Cameras");
  element("camera-banner").hidden = !sharing && !pending;
  const peer = state.peers.find(({ id }) => id === (sharing ?? pending)?.peerId);
  const name = peer ? peerName(peer) : "paired device";
  writeText(element("camera-status"), sharing
    ? `Sharing your camera with ${name}${pending ? " · New camera request" : ""}`
    : pending ? `Camera request from ${name}` : "");
  cameraAction.dataset.stop = sharing?.id ?? "";
  writeText(cameraAction, sharing ? "Stop camera" : "Review request");
  element("audio-channels").hidden = devices.mobile || !state.peers.some((p) => p.audio);
  writeText(element("camera-hint"), !selected?.camera
    ? "Update SpeakUp! on the selected device to share cameras."
    : "Both devices must agree. The receiver can use the video in other apps. Microphones stay separate.");
}

function localDevice(kind: RouteKind, direction: string) {
  if (kind === "camera" && direction === "send") return cameraDevice.value;
  if (kind === "microphone") return direction === "send" ? micDevice.value : devices.microphoneFeed;
  return null;
}

const peerPicker = element<HTMLSelectElement>("route-peer");
const routeKinds: RouteKind[] = ["speaker", "microphone", "camera"];
function routeAvailable(kind: RouteKind, direction: string) {
  if (kind === "camera") return direction === "receive" || !!cameraDevice.value;
  if (kind === "microphone") return direction === "send" ? !!micDevice.value : !!devices.microphoneFeed;
  return direction === "receive" || (!state.sources.length && !state.routes.some(r => r.kind === "speaker" && r.direction === "send"));
}

const actions = routeKinds.flatMap(kind =>
  Array.from(element(kind + "-actions").querySelectorAll("button"), button =>
    ({kind, button, direction: button.dataset.direction!})));
for (const {kind, direction, button} of actions) {
  button.addEventListener("click", async () => {
    if (button.disabled) return;
    button.setAttribute("aria-busy", "true");
    button.disabled = true;
    try {
      await runAction("request_route", {
        peerId: peerPicker.value, kind, direction,
        deviceId: localDevice(kind, direction),
      });
    } finally {
      button.removeAttribute("aria-busy");
      renderRoutes();
    }
  });
}
peerPicker.addEventListener("change", renderRoutes);
micDevice.addEventListener("change", renderRoutes);

type RouteRow = {
  signal: HTMLMeterElement; item: HTMLLIElement; title: HTMLElement; status: HTMLElement; approve: HTMLButtonElement;
  stop: HTMLButtonElement; closePreview?: () => void; mixer?: SourceRow; mixerList: HTMLUListElement; busy: boolean;
};
const routeRows = new Map<string, RouteRow>();

function makeRouteRow(route: Route): RouteRow {
  const item = document.createElement("li");
  item.className = "route-card";
  const title = document.createElement("h3");
  const status = document.createElement("p");
  status.className = "muted body-small";
  status.setAttribute("role", "status");
  const actions = document.createElement("div");
  actions.className = "form-actions";
  const approve = document.createElement("button");
  approve.className = "ink-button small";
  approve.type = "button";
  const stopButton = document.createElement("button");
  stopButton.className = "chip-button small";
  stopButton.type = "button";
  const mixerList = document.createElement("ul");
  mixerList.className = "clean-list";
  actions.append(approve, stopButton);
  const signal = document.createElement("meter");
  signal.max = 1;
  signal.className = "transmit-meter";
  item.append(title, status, signal, actions, mixerList);
  element(route.kind + "-route-list").append(item);
  const row = { signal, item, title, status, approve, stop: stopButton, mixerList, busy: false };
  async function respond(allow: boolean) {
    const current = state.routes.find(({ id }) => id === route.id);
    if (!current || row.busy) return;
    row.busy = true;
    renderRoutes();
    try {
      if (current.status === "approval") {
        await runAction("decide_route", { id: route.id, allow,
          deviceId: allow ? localDevice(route.kind, route.direction) : null });
      } else {
        await runAction("stop_route", { id: route.id });
      }
    } finally {
      row.busy = false;
      renderRoutes();
    }
  }
  approve.addEventListener("click", () => void respond(true));
  stopButton.addEventListener("click", () => void respond(false));
  return row;
}

function renderRoutes() {
  const key = JSON.stringify(state.peers.map(({ id, name }) => [id, name]));
  if (peerPicker.dataset.options !== key) {
    resetSelect(peerPicker, state.peers.map((p) => new Option(peerName(p), p.id)), "No device paired");
    peerPicker.dataset.options = key;
  }
  const selected = state.peers.find(p => p.id === peerPicker.value);
  renderCameraStatus(selected);
  renderWebcam();
  writeText(element("network-time"), selected ? `${selected.rttMs || "<1"} ms round trip` : "");
  writeText(element("playback-note"), devices.windows
    ? "Once you receive audio while sending, Windows keeps local playback on until you stop sending."
    : "Sharing silences local apps. You can still hear incoming audio.");
  for (const {kind, direction, button} of actions) {
    button.disabled = button.hasAttribute("aria-busy") || !selected || !routeAvailable(kind, direction) ||
      !(kind === "camera" ? selected.camera : selected.audio) ||
      state.routes.some(r => r.kind === kind && r.direction === direction && (kind === "camera" || r.peerId === selected.id));
  }
  for (const [id, row] of routeRows) {
    if (state.routes.some((route) => route.id === id)) continue;
    if (row.item.contains(document.activeElement)) audioTitle.focus();
    row.closePreview?.();
    if (row.mixer) row.mixer.active = false;
    row.item.remove();
    routeRows.delete(id);
  }
  for (const route of state.routes) {
    let row = routeRows.get(route.id);
    if (!row) {
      row = makeRouteRow(route);
      routeRows.set(route.id, row);
    }
    const remote = state.peers.find(({ id }) => id === route.peerId);
    const peer = remote ? peerName(remote) : "Paired device";
    const sending = route.direction === "send";
    const mic = route.kind === "microphone";
    const microphone = devices.microphones.find(d => d.id === route.deviceId)?.name ?? "This microphone";
    const camera = route.kind === "camera";
    const selected = camera && sending ? devices.cameras.find((d) => d.id === (route.deviceId ?? cameraDevice.value)) : null;
    const title = camera
      ? sending ? `${selected?.name ?? "Your camera"} → ${peer}` : `${peer} camera → this device`
      : mic
      ? sending ? `${microphone} → ${peer}` : `${peer} microphone → this laptop’s apps`
      : sending ? `This laptop’s audio → ${peer} speakers` : `${peer} audio → this laptop’s speakers`;
    writeText(row.title, title);
    const pending = route.status === "approval";
    const active = route.status === "active";
    const canApprove = (!mic && !camera) || routeAvailable(route.kind, route.direction);
    row.item.dataset.status = route.status;
    row.signal.hidden = camera || !sending || !active;
    row.signal.value = route.flowing ? route.level : 0;
    row.signal.setAttribute("aria-label", title + " level");
    let details = "Waiting for the other device to approve";
    if (active) {
      details = sending ? "Sharing" : "Receiving";
      if (!camera) details = route.prompt ?? (route.flowing ? details : "Waiting for audio");
    } else if (pending && camera) {
      details = sending
        ? `${peer} wants to use your camera in SpeakUp! and other apps. Share until either device stops?`
        : `${peer} wants to share their camera with you.`;
      if (!canApprove) details = "Select a camera to share.";
    } else if (pending) {
      details = canApprove ? "Approval requested" : sending ? "Select a microphone to approve sharing." : "Set up the microphone input to approve this request.";
    }
    if (camera || !active || sending) writeText(row.status, details);
    row.approve.hidden = !pending;
    row.approve.disabled = row.busy || !canApprove;
    writeText(row.approve, camera ? sending ? "Share my camera" : "Accept camera" : sending ? "Allow sharing" : "Accept input");
    row.stop.hidden = active && !sending && !camera;
    row.stop.disabled = row.busy;
    writeText(row.stop, pending ? "Decline" : active ? (sending ? "Stop sharing" : "Stop receiving") : "Cancel request");
    row.stop.setAttribute("aria-label", row.stop.textContent + " · " + title);
    row.approve.setAttribute("aria-label", row.approve.textContent + " · " + title);
    if (active && camera) {
      row.closePreview ??= attachPreview(row.item, route.id, title);
    } else if (active && !sending) {
      const mixer = row.mixer ??= makeSource(route, row.mixerList, true);
      writeText(mixer.name, mic ? "Microphone level" : "Speaker level");
      const metrics = `${Math.round(route.bufferMs)} ms buffer · ${route.drops} drops`;
      writeText(row.status, `${details} · ${metrics}`);
      mixer.icon.setAttribute("href", "#link-icon");
      mixer.meter.value = route.flowing ? route.level : 0;
      mixer.meter.setAttribute("aria-label", title + " level");
      mixer.slider.setAttribute("aria-label", title + " volume");
      mixer.mute.setAttribute("aria-label", "Mute " + title);
      mixer.remove.setAttribute("aria-label", "Stop receiving " + title);
      if (!mixer.wanted) updateControls(mixer, route);
    }
  }
}

let stateRequest = 0;
let appliedRequest = 0;
async function refreshState() {
  const serial = ++stateRequest;
  const version = sessionVersion;
  try {
    const current = await invoke<Session>("get_state");
    if (version !== sessionVersion || serial < appliedRequest) return;
    appliedRequest = serial;
    const previousRole = state.role;
    if (state.message !== current.message) dismissedBackendNotice = null;
    state = current;
    renderState(previousRole);
  } catch (error) {
    if (version === sessionVersion && serial >= appliedRequest) showNotice(errorMessage(error));
  }
}

const theme = element<HTMLSelectElement>("theme");
const systemDark = window.matchMedia("(prefers-color-scheme: dark)");

function applyTheme() {
  document.documentElement.dataset.theme = theme.value === "system" ? (systemDark.matches ? "dark" : "light") : theme.value;
}

try {
  const saved = localStorage.getItem("theme");
  if (saved === "light" || saved === "dark" || saved === "system") theme.value = saved;
} catch {
  // The system theme works even if the webview does not allow local storage.
}
applyTheme();
theme.addEventListener("change", () => {
  applyTheme();
  try { localStorage.setItem("theme", theme.value); } catch { /* Appearance still applies for this run. */ }
});
systemDark.addEventListener("change", applyTheme);

audioNav.addEventListener("click", () => navigate("audio"));
settingsNav.addEventListener("click", () => navigate("settings"));
hostMode.addEventListener("click", () => setRole("host"));
sendMode.addEventListener("click", () => setRole("sender"));
hostRouted.addEventListener("change", renderNetworkDetails);
hostNetwork.addEventListener("change", () => renderInterfaces(true));
hostInterface.addEventListener("change", renderNetworkDetails);
element("refresh-network").addEventListener("click", () => void refreshDevices());
element("refresh-inputs").addEventListener("click", () => void refreshDevices());
wiredDevice.addEventListener("change", renderPairs);
showWired.addEventListener("click", () => showWiredForm(wiredForm.hidden, true));
element("dismiss-notice").addEventListener("click", () => {
  dismissedBackendNotice = state.message;
  showNotice(null);
  sessionTitle().focus();
});

hostForm.addEventListener("submit", (event) => {
  event.preventDefault();
  if (startHost.disabled) return;
  const wired = hostNetwork.value === "wired";
  void changeSession("start_host", {
    address: wired ? "" : hostInterface.value,
    direct: hostNetwork.value === "direct",
    routed: !wired && hostRouted.checked,
  })
    .then((ok) => { if (ok && wired && state.role === "host") showWiredForm(true, true); });
});
sendForm.addEventListener("submit", (event) => {
  event.preventDefault();
  const invite = senderInvite.value.trim();
  const name = senderName.value.trim();
  if (!invite || !name) {
    showNotice("Enter your device name and the invite from the host.");
    (!name ? senderName : senderInvite).focus();
    return;
  }
  void changeSession(element<HTMLInputElement>("legacy-sender").checked ? "start_sender" : "start_pair", { invite, name });
});
stop.addEventListener("click", () => void changeSession("stop_session"));
wiredForm.addEventListener("submit", (event) => {
  event.preventDefault();
  if (addInput.disabled) return;
  addInput.disabled = true;
  const selected = devices.inputs.find(({ id }) => id === wiredDevice.value);
  const name = wiredName.value.trim() || [...(selected?.name ?? "Wired input")].slice(0, 48).join("");
  void runAction("add_input", { deviceId: wiredDevice.value, pair: Number(wiredPair.value), name })
    .then((ok) => {
      if (!ok) return;
      wiredName.value = "";
      showWiredForm(false);
      (showWired.disabled ? mixerTitle : showWired).focus();
    })
    .finally(() => { addInput.disabled = !wiredPair.value || speakerInputs() >= 4; });
});
element("copy-invite").addEventListener("click", async () => {
  if (!hostInvite.value) return;
  try {
    await navigator.clipboard.writeText(hostInvite.value);
    showNotice("Invite copied.", false);
  } catch {
    hostInvite.focus();
    hostInvite.select();
    showNotice("The invite is selected. Copy it with your usual keyboard shortcut.", false);
  }
});

// Static signal illustration. Only the live mixer uses measured levels.
const signal = element("signal");
for (let i = 0; i < 31; i++) {
  const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
  const phase = i / 30;
  const points: string[] = [];
  for (let x = 0; x <= 400; x += 2) {
    const t = x / 400;
    const envelope = Math.sin(Math.PI * t) ** 1.4;
    const wave = Math.sin(17 * t + 3.8 * phase) + 0.42 * Math.sin(26 * t - 3 * phase);
    points.push(`${x} ${(88 + 57 * envelope * wave).toFixed(1)}`);
  }
  path.setAttribute("d", "M" + points.join(" L"));
  path.setAttribute("opacity", String(0.34 + phase * 0.66));
  signal.appendChild(path);
}

renderInterfaces();
renderInputs();
void refreshDevices();
void manageCamera("check");

async function poll() {
  if (!busy) await refreshState();
  window.setTimeout(() => void poll(), state.role === "idle" ? 700 : 200);
}
void poll();
