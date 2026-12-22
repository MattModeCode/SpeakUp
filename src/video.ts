import { invoke } from "@tauri-apps/api/core";

export function attachPreview(item: HTMLElement, id: string, label: string, webcam: boolean) {
  const template = document.querySelector<HTMLTemplateElement>("#video-template")!;
  const panel = template.content.firstElementChild!.cloneNode(true) as HTMLElement;
  const canvas = panel.querySelector("canvas")!;
  canvas.setAttribute("aria-label", label);
  const context = canvas.getContext("2d")!;
  const waiting = panel.querySelector("p")!;
  const setup = panel.querySelector("details")!;
  setup.hidden = !webcam;
  const copy = setup.querySelector("button")!;
  const link = setup.querySelector("input")!;
  const result = setup.querySelector<HTMLElement>('[role="status"]')!;
  let closed = false;
  let timer: number;
  copy.addEventListener("click", async () => {
    copy.disabled = true;
    try {
      const url = await invoke<string>("camera_output", { id });
      if (closed) return;
      try {
        await navigator.clipboard.writeText(url);
        result.textContent = "Link copied. It expires when sharing stops.";
      } catch {
        link.value = url;
        link.hidden = false;
        link.select();
        result.textContent = "Copy the selected link. It expires when sharing stops.";
      }
    } catch (error) {
      result.textContent = String(error);
    } finally {
      copy.disabled = false;
    }
  });

  function clear() {
    canvas.width = 0;
    canvas.hidden = true;
    waiting.hidden = false;
  }
  async function update() {
    try {
      const data = await invoke<ArrayBuffer | number[]>("camera_frame", { id });
      const frame = Array.isArray(data) ? new Uint8Array(data) : data;
      if (!frame.byteLength || closed) return clear();
      const image = await createImageBitmap(new Blob([frame], { type: "image/jpeg" }));
      if (!closed) {
        if (canvas.width !== image.width) canvas.width = image.width;
        if (canvas.height !== image.height) canvas.height = image.height;
        context.drawImage(image, 0, 0);
        canvas.hidden = false;
        waiting.hidden = true;
      }
      image.close();
    } catch {
      clear();
    } finally {
      if (!closed) timer = window.setTimeout(update, 65);
    }
  }
  item.append(panel);
  clear();
  void update();
  return () => {
    closed = true;
    clearTimeout(timer);
    clear();
    link.value = "";
  };
}
