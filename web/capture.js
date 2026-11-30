// phoneclip capture page. Plain JS, no dependencies, no network access
// except the same-origin upload endpoint.
(() => {
  "use strict";
  const $ = (id) => document.getElementById(id);
  const body = document.body;
  const PREVIEW = body.dataset.preview === "1";
  const MULTI = body.dataset.multi === "1";
  const MAX_BYTES = Number(body.dataset.maxBytes) || 25e6;
  // Types the desktop accepts as-is. Anything else (HEIC on Android, etc.)
  // is converted in the browser first, if the browser can decode it.
  const NATIVE = ["image/jpeg", "image/png", "image/webp"];

  const pick = $("pick"), preview = $("preview"), previewImg = $("preview-img");
  const confirmBox = $("confirm"), progress = $("progress"), bar = $("bar");
  const status = $("status"), retry = $("retry");
  let pending = null;   // Blob waiting to be sent (preview mode / retry)
  let objectUrl = null;
  let busy = false;

  const mb = (n) => (n / 1e6).toFixed(1) + " MB";

  function setStatus(text, kind) {
    status.textContent = text;
    status.className = kind || "";
  }

  function setBusy(on) {
    busy = on;
    for (const el of pick.querySelectorAll(".btn")) el.setAttribute("aria-disabled", String(on));
    for (const el of pick.querySelectorAll("input")) el.disabled = on;
  }

  function showPreview(blob) {
    if (objectUrl) URL.revokeObjectURL(objectUrl);
    objectUrl = URL.createObjectURL(blob);
    previewImg.src = objectUrl;
    preview.hidden = false;
  }

  function clearPreview() {
    preview.hidden = true;
    previewImg.removeAttribute("src");
    if (objectUrl) URL.revokeObjectURL(objectUrl);
    objectUrl = null;
  }

  // Re-encode via canvas. The browser applies EXIF orientation when drawing.
  async function convert(file) {
    let source;
    try {
      source = await createImageBitmap(file, { imageOrientation: "from-image" });
    } catch (_) {
      source = await new Promise((resolve, reject) => {
        const img = new Image();
        const url = URL.createObjectURL(file);
        img.onload = () => { URL.revokeObjectURL(url); resolve(img); };
        img.onerror = () => { URL.revokeObjectURL(url); reject(new Error("decode")); };
        img.src = url;
      });
    }
    const canvas = document.createElement("canvas");
    canvas.width = source.width;
    canvas.height = source.height;
    canvas.getContext("2d").drawImage(source, 0, 0);
    if (source.close) source.close();
    const toBlob = (type, q) => new Promise((r) => canvas.toBlob(r, type, q));
    let out = await toBlob("image/png");
    if (!out || out.size > MAX_BYTES) out = await toBlob("image/jpeg", 0.95); // lossless won't fit
    canvas.width = canvas.height = 0; // release canvas memory (iOS)
    if (!out) throw new Error("encode");
    return out;
  }

  async function prepare(file) {
    if (NATIVE.includes(file.type)) return file;
    setStatus("Converting image…");
    try {
      return await convert(file);
    } catch (_) {
      throw new Error("This image format can't be read here. Try a JPEG or PNG, or set the camera to \"Most Compatible\".");
    }
  }

  async function onPicked(input) {
    const file = input.files && input.files[0];
    input.value = ""; // allow picking the same file again
    if (!file || busy) return;
    retry.hidden = true;
    setStatus("");
    let blob;
    try {
      blob = await prepare(file);
    } catch (e) {
      return fail(e.message, true);
    }
    if (blob.size > MAX_BYTES) {
      return fail("Image is too large (" + mb(blob.size) + ", limit " + mb(MAX_BYTES) + ").", true);
    }
    pending = blob;
    showPreview(blob);
    if (PREVIEW) {
      pick.hidden = true;
      confirmBox.hidden = false;
      setStatus("Send this image?");
    } else {
      upload();
    }
  }

  function fail(message, canRetry) {
    setBusy(false);
    progress.hidden = true;
    confirmBox.hidden = true;
    pick.hidden = false;
    setStatus(message, "err");
    retry.hidden = !(canRetry && pending);
  }

  function upload() {
    if (!pending || busy) return;
    setBusy(true);
    confirmBox.hidden = true;
    pick.hidden = true;
    retry.hidden = true;
    progress.hidden = false;
    bar.value = 0;
    bar.removeAttribute("value"); // indeterminate until progress arrives
    setStatus("Sending " + mb(pending.size) + "…");

    const xhr = new XMLHttpRequest();
    xhr.open("POST", "upload");
    xhr.timeout = 180000;
    if (pending.type) xhr.setRequestHeader("Content-Type", pending.type);
    xhr.upload.onprogress = (e) => {
      if (!e.lengthComputable) return;
      bar.value = Math.round((e.loaded / e.total) * 100);
      if (e.loaded >= e.total) setStatus("Copying to clipboard…");
    };
    xhr.onload = () => {
      const msg = (xhr.responseText || "").slice(0, 300);
      if (xhr.status === 200) return done();
      if (xhr.status === 410) {
        pending = null;
        fail(msg || "This session has ended. Start a new one on your computer.", false);
        pick.hidden = true;
        return;
      }
      const retryable = xhr.status !== 413 && xhr.status !== 415;
      if (!retryable) pending = null;
      fail(msg || "Upload failed (HTTP " + xhr.status + ").", retryable);
    };
    xhr.onerror = () => fail("Connection lost. Is your phone on the same network as your computer?", true);
    xhr.ontimeout = () => fail("The upload timed out.", true);
    xhr.send(pending);
  }

  function done() {
    setBusy(false);
    progress.hidden = true;
    pending = null;
    if (MULTI) {
      clearPreview();
      pick.hidden = false;
      setStatus("Copied to your computer's clipboard ✓ Send another?", "ok");
    } else {
      pick.hidden = true;
      setStatus("Copied to your computer's clipboard ✓ You can close this tab.", "ok");
    }
  }

  $("camera").addEventListener("change", (e) => onPicked(e.target));
  $("library").addEventListener("change", (e) => onPicked(e.target));
  $("send").addEventListener("click", upload);
  $("discard").addEventListener("click", () => {
    pending = null;
    clearPreview();
    confirmBox.hidden = true;
    pick.hidden = false;
    setStatus("");
  });
  retry.addEventListener("click", upload);
})();
