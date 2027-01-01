// Retrom additions: MPL-2.0. All game bytes arrive through the host's bounded reader.
import {attachInput} from "./input.mjs";
import {openAudio} from "./audio.mjs";
import {showDialog} from "./dialogs.mjs";
import {createInputGate} from "./io-guard.mjs";
export const abi = "ethornell-host-v1";
const SYNC_GROUP_MAX_FILES = 128;
const SYNC_MAX_GROUPS = 4;
const FONT_CHUNK_BYTES = 1024 * 1024;
function normalizeSafeRelativePath(value, code) {
  if (typeof value !== "string") throw new Error(code);
  const normalized = value.trim().replaceAll("\\", "/");
  if (!normalized || normalized.startsWith("/") || normalized.endsWith("/") || normalized.includes("\0") || normalized.includes(":")) {
    throw new Error(code);
  }
  for (const part of normalized.split("/")) {
    if (!part || part === "." || part === "..") throw new Error(code);
  }
  return normalized;
}
function normalizeOverlayRoots(raw) {
  if (raw == null) return [];
  if (!Array.isArray(raw)) throw new Error("BGI_OVERLAY_ROOTS_INVALID");
  const out = [];
  const seen = new Set();
  for (const entry of raw) {
    const normalized = normalizeSafeRelativePath(entry, "BGI_OVERLAY_ROOTS_INVALID");
    const lower = normalized.toLowerCase();
    if (!seen.has(lower)) {
      seen.add(lower);
      out.push(normalized);
    }
  }
  return out;
}
function isRuntimeMetadataPath(path) {
  const lower = path.replaceAll("\\", "/").toLowerCase();
  const first = lower.split("/").find(part => part && part !== ".");
  return first === ".retrom";
}
function activeOverlayTier(path, overlayPrefixes) {
  const lower = path.replaceAll("\\", "/").toLowerCase();
  for (let i = 0; i < overlayPrefixes.length; i++) {
    if (lower.startsWith(overlayPrefixes[i])) return i;
  }
  return -1;
}
function syncPriority(path, overlayPrefixes) {
  const lower = path.toLowerCase();
  const tier = activeOverlayTier(path, overlayPrefixes);
  if (tier >= 0) {
    if (lower.endsWith(".arc")) return 0;
    return 2;
  }
  if (lower.endsWith(".arc")) return 1;
  if (lower.endsWith(".exe") || lower.endsWith("bgi.gdb") || lower.endsWith(".hvl")) return 3;
  return 4;
}
async function openDirectSyncGroups(options, files, overlayRoots) {
  if (!options.syncClientURL || typeof options.openSyncGroup !== "function" || !Array.isArray(files) || !files.length) {
    return {syncClientURL: undefined, syncGroups: []};
  }
  const overlayPrefixes = overlayRoots.map(root => `${root.toLowerCase()}/`);
  const seen = new Set();
  const candidates = files
    .filter(file => {
      if (!file || !(file.sizeBytes > 0) || seen.has(file.path)) return false;
      if (isRuntimeMetadataPath(file.path) && activeOverlayTier(file.path, overlayPrefixes) < 0) return false;
      seen.add(file.path);
      return true;
    })
    .sort((a, b) => {
      const pa = syncPriority(a.path, overlayPrefixes);
      const pb = syncPriority(b.path, overlayPrefixes);
      if (pa !== pb) return pa - pb;
      return (b.sizeBytes || 0) - (a.sizeBytes || 0);
    });
  const syncGroups = [];
  let syncClientURL = options.syncClientURL;
  for (let offset = 0; offset < candidates.length && syncGroups.length < SYNC_MAX_GROUPS; offset += SYNC_GROUP_MAX_FILES) {
    const chunk = candidates.slice(offset, offset + SYNC_GROUP_MAX_FILES).map(file => file.path);
    const group = await options.openSyncGroup(chunk);
    if (group?.syncClientURL) syncClientURL = group.syncClientURL;
    syncGroups.push(group);
  }
  return {syncClientURL, syncGroups};
}
function normalizeTextHook(raw) {
  if (raw == null) return null;
  if (raw instanceof ArrayBuffer || Object.prototype.toString.call(raw) === "[object ArrayBuffer]") {
    if (raw.byteLength === 0) {
      throw new Error("BGI_TEXT_HOOK_INVALID: RTXTTHK1 payload size 0 is out of bounds");
    }
    return new Uint8Array(raw).slice().buffer;
  }
  if (ArrayBuffer.isView(raw)) {
    if (raw.byteLength === 0) {
      throw new Error("BGI_TEXT_HOOK_INVALID: RTXTTHK1 payload size 0 is out of bounds");
    }
    return new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength).slice().buffer;
  }
  throw new Error("BGI_TEXT_HOOK_INVALID: RTXTTHK1 textHook must be a Uint8Array, ArrayBufferView, or ArrayBuffer");
}
async function readOverlayFont(files, readFile, overlayFontPath) {
  if (overlayFontPath == null || overlayFontPath === "") return null;
  const normalized = normalizeSafeRelativePath(overlayFontPath, "BGI_OVERLAY_FONT_INVALID");
  const lower = normalized.toLowerCase();
  const file = files.find(entry => entry && entry.path.replaceAll("\\", "/").toLowerCase() === lower);
  if (!file || !(file.sizeBytes > 0)) throw new Error("BGI_OVERLAY_FONT_NOT_FOUND");
  const out = new Uint8Array(file.sizeBytes);
  for (let offset = 0; offset < file.sizeBytes;) {
    const length = Math.min(FONT_CHUNK_BYTES, file.sizeBytes - offset);
    const chunk = await readFile(file.path, offset, length);
    if (!chunk || chunk.length !== length) throw new Error("BGI_OVERLAY_FONT_READ_FAILED");
    out.set(chunk, offset);
    offset += length;
  }
  return out.buffer;
}
export async function create(options) {
  const {canvas, files, readFile, onFailure, onExit, onSize} = options;
  if (!globalThis.crossOriginIsolated || typeof SharedArrayBuffer !== "function") throw new Error("BGI_ISOLATION_REQUIRED");
  const shared = new SharedArrayBuffer(16 + 1024 * 1024), state = new Int32Array(shared, 0, 4), data = new Uint8Array(shared, 16);
  let worker, audio, disposeInput, stopped = false, readyState = false, nextId = 0, frames = 0, closing;
  let status = {progress: false, revision: "0", changed: false};
  let size = {width: canvas.width || 1280, height: canvas.height || 720};
  let untransferredPorts = [];
  const pending = new Map();
  const command = (type, values = {}) => new Promise((resolve, reject) => {
    if (stopped) {reject(new Error("BGI_STOPPED")); return;}
    const id = ++nextId; pending.set(id, {resolve, reject}); worker.postMessage({type, id, ...values});
  });
  const notify = (type, values = {}) => {if (!stopped && (type !== "input" || readyState)) worker.postMessage({type, ...values});};
  const close = () => closing ??= (async () => {
    stopped = true; disposeInput?.();
    for (const port of untransferredPorts) {try {port.close();} catch {}}
    untransferredPorts = [];
    Atomics.store(state, 0, -2); Atomics.notify(state, 0);
    worker?.terminate();
    for (const {reject} of pending.values()) reject(new Error("BGI_STOPPED"));
    pending.clear(); await audio?.close();
  })();
  const failure = error => {if (!stopped) {onFailure(error); void close().catch(onFailure);}};
  try {
    worker = new Worker(options.workerURL, {type: "module", name: "Retrom Ethornell"});
    worker.onerror = event => failure(new Error(event.message));
    const ready = new Promise((resolve, reject) => {
      pending.set(0, {resolve, reject});
      worker.onmessage = async event => {
        const message = event.data;
        if (stopped) return;
        if (message.type === "size") {
          size = {width: message.width, height: message.height};
          canvas.style.aspectRatio = `${message.width} / ${message.height}`;
          onSize?.(message.width, message.height);
        } else if (message.type === "read") {
          try {
            const file = files[message.file];
            if (!file || !Number.isSafeInteger(message.offset) || message.offset < 0 ||
                !Number.isSafeInteger(message.length) || message.length < 1 || message.length > data.length ||
                message.offset + message.length > file.sizeBytes) throw new Error("BGI_READ_INVALID");
            const bytes = await readFile(file.path, message.offset, message.length);
            if (stopped || Atomics.load(state, 0) !== 1) return;
            if (bytes.length !== message.length) throw new Error("BGI_READ_LENGTH_MISMATCH");
            data.set(bytes); Atomics.store(state, 1, bytes.length); Atomics.store(state, 0, 2); Atomics.notify(state, 0);
          } catch (error) {
            Atomics.store(state, 0, -1); Atomics.notify(state, 0); failure(error);
          }
        } else if (message.type === "started" || message.type === "status") {
          frames = message.frames; status = {progress: message.progress, revision: message.revision, changed: message.changed};
          if (message.type === "started") {pending.get(0)?.resolve(); pending.delete(0);}
        } else if (message.type === "result") {
          const call = pending.get(message.id); pending.delete(message.id);
          if (message.error) call?.reject(new Error(message.error)); else call?.resolve(message.value);
        } else if (message.type === "failure") {
          const error = new Error(message.error);
          const startCall = pending.get(0);
          if (startCall) {pending.delete(0); startCall.reject(error);}
          failure(error);
        }
        else if (message.type === "exit") onExit?.(message.reason);
        else if (message.type === "dialog") void showDialog(message, command).catch(failure);
      };
    });
    void ready.catch(() => {});
    const overlayRoots = normalizeOverlayRoots(options.overlayRoots);
    const textHook = normalizeTextHook(options.textHook);
    const [font, overlayFont, directSync] = await Promise.all([
      fetch(options.fontURL).then(response => {if (!response.ok) throw new Error("BGI_FONT_LOAD_FAILED"); return response.arrayBuffer();}),
      readOverlayFont(files, readFile, options.overlayFontPath),
      openDirectSyncGroups(options, files, overlayRoots),
    ]);
    untransferredPorts = directSync.syncGroups.map(group => group.port).filter(Boolean);
    audio = await openAudio(options.audioWorkletURL);
    const inputGate = createInputGate(state);
    disposeInput = attachInput(canvas, values => notify("input", {values, ioEpoch: inputGate.epoch()}), () => audio.resume().catch(failure), () => size, inputGate);
    const offscreen = canvas.transferControlToOffscreen();
    const transfer = [offscreen, font, ...(overlayFont ? [overlayFont] : []), ...(textHook ? [textHook] : []), audio.port, ...untransferredPorts];
    untransferredPorts = [];
    worker.postMessage({type: "start", files, canvas: offscreen, shared, wasmURL: options.wasmURL,
      identity: options.identity, restore: options.restore, textEncoding: options.textEncoding,
      overlayRoots, overlayFont, textHook,
      syncClientURL: directSync.syncClientURL, syncGroups: directSync.syncGroups,
      font, sampleRate: audio.sampleRate, audioPort: audio.port}, transfer);
    await ready; readyState = true;
    return {
      frames: () => frames, status: () => status, size: () => ({...size}),
      export: () => command("export"),
      acknowledge: revision => {
        if (status.revision === revision) status = {...status, changed: false};
        notify("acknowledge", {revision});
      },
      screenshot: () => command("screenshot"),
      pause: async () => {disposeInput.release(); await command("pause"); await audio.pause();},
      resume: async () => {await command("resume"); await audio.resume();},
      volume: value => audio.volume(value), close,
    };
  } catch (error) {await close(); throw error;}
}
globalThis.retromEthornell = Object.freeze({abi, create});
