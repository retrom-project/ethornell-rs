// Retrom additions: MPL-2.0. The host owns persistence and user isolation.
export const maximum = 128 * 1024 * 1024;
const settingsBasename = /^(?:bgi\.gdb|(?:config|system|sys|option|options|setting|settings|global)(?:\.[^/]+)?)$/u;
const progressBasename = /^(?:bgi\d{3,}\.cad|(?:quick|qsave|asave|auto|save)[^/]*\.(?:cad|sud|qsd|sav|dat)|[^/]*\d+\.(?:sud|sad|sah|bud|qsd|sav)|[^/]+\.(?:sad|sah|bud|qsd))$/u;
export function isProgressSave(path, sizeBytes) {
  if (sizeBytes <= 64) return false;
  const base = path.slice(path.lastIndexOf("/") + 1);
  return !settingsBasename.test(base) && progressBasename.test(base);
}
export function savePath(path) {
  if (typeof path !== "string" || !path || path.length > 4096 || /[\\:\x00-\x1f]/.test(path) ||
      path.split("/").some(part => !part || part === "." || part === "..")) throw new Error("BGI_SAVE_PATH_INVALID");
  return path.toLowerCase();
}
function base64(bytes) {
  let value = "";
  for (let offset = 0; offset < bytes.length; offset += 8192) value += String.fromCharCode(...bytes.subarray(offset, offset + 8192));
  return btoa(value);
}
export class SaveStore {
  constructor(scope, snapshot = null) {
    this.scope = scope; this.files = new Map(); this.revision = 0; this.acknowledged = 0;
    this.slotRevision = 0; this.acknowledgedSlotRevision = snapshot ? 0 : null;
    this.exportedSlotRevisions = new Map();
    if (!snapshot) return;
    if (snapshot.format !== "bgi-save-files" || snapshot.version !== 1 || snapshot.scope !== scope ||
        !Array.isArray(snapshot.files) || JSON.stringify(snapshot).length > maximum) throw new Error("BGI_SAVE_INVALID");
    for (const entry of snapshot.files) {
      const path = savePath(entry.path);
      if (this.files.has(path) || typeof entry.data !== "string") throw new Error("BGI_SAVE_INVALID");
      const bytes = Uint8Array.from(atob(entry.data), char => char.charCodeAt(0));
      if (base64(bytes) !== entry.data) throw new Error("BGI_SAVE_INVALID");
      this.files.set(path, bytes);
    }
    this.check();
  }
  check() {
    let bytes = 0;
    for (const data of this.files.values()) bytes += data.length;
    if (this.files.size > 10000 || bytes > 64 * 1024 * 1024) throw new Error("BGI_SAVE_LIMIT");
  }
  write(path, bytes) {
    path = savePath(path);
    const previous = this.files.get(path), copy = bytes.slice();
    if (previous?.length === copy.length && previous.every((byte, index) => byte === copy[index])) return;
    this.files.set(path, copy);
    try {this.check();} catch (error) {
      if (previous) this.files.set(path, previous); else this.files.delete(path);
      throw error;
    }
    this.revision++;
    if (isProgressSave(path, copy.length) || (previous && isProgressSave(path, previous.length))) this.slotRevision++;
  }
  remove(path) {
    path = savePath(path);
    const previous = this.files.get(path);
    if (this.files.delete(path)) {
      this.revision++;
      if (previous && isProgressSave(path, previous.length)) this.slotRevision++;
    }
  }
  status() {
    return {progress: [...this.files].some(([path, bytes]) => isProgressSave(path, bytes.length)),
      revision: String(this.revision), changed: this.revision !== this.acknowledged};
  }
  acknowledge(revision) {
    if (String(this.revision) === revision) this.acknowledged = this.revision;
    if (this.exportedSlotRevisions.has(revision)) {
      this.acknowledgedSlotRevision = this.exportedSlotRevisions.get(revision);
      this.exportedSlotRevisions.delete(revision);
    }
  }
  export() {
    if (!this.status().progress) throw new Error("BGI_NO_SAVE");
    const snapshot = {format: "bgi-save-files", version: 1, scope: this.scope,
      files: [...this.files].sort(([a], [b]) => a < b ? -1 : 1).map(([path, bytes]) => ({path, data: base64(bytes)}))};
    if (JSON.stringify(snapshot).length > maximum) throw new Error("BGI_SAVE_LIMIT");
    const revision = String(this.revision);
    const screenshotUnchanged = this.acknowledgedSlotRevision !== null && this.slotRevision === this.acknowledgedSlotRevision;
    this.exportedSlotRevisions.set(revision, this.slotRevision);
    if (this.exportedSlotRevisions.size > 32) this.exportedSlotRevisions.delete(this.exportedSlotRevisions.keys().next().value);
    return {snapshot, revision, screenshotUnchanged};
  }
}
