import {test} from "node:test";
import assert from "node:assert/strict";
import {
  IO_BUSY_INDEX,
  IO_EPOCH_INDEX,
  STALL_EPOCH_THRESHOLD_MS,
  createInputGate,
  createWorkerIoGuard,
} from "./io-guard.mjs";
import {attachInput} from "./input.mjs";
import {tryReadDirectChunked} from "./direct-read.mjs";

test("createWorkerIoGuard freezes virtual clock during blocking reads and bumps epoch after long stalls", () => {
  const shared = new SharedArrayBuffer(16);
  const state = new Int32Array(shared, 0, 4);
  let clock = 1000;
  const guard = createWorkerIoGuard(state, () => clock);

  assert.equal(guard.virtualNow(), 1000);
  clock = 1016;
  assert.equal(guard.virtualNow(), 1016);

  // Blocking read inside step keeps IO_BUSY high until leaveStep finishes presenting.
  guard.enterStep();
  guard.withBlockingRead(() => {
    assert.equal(Atomics.load(state, IO_BUSY_INDEX), 1);
    clock = 1916; // 900ms blocking network read
    assert.equal(guard.virtualNow(), 1016);
  });
  // Still inside step (decoding/rendering): IO_BUSY remains 1.
  assert.equal(Atomics.load(state, IO_BUSY_INDEX), 1);
  assert.equal(Atomics.load(state, IO_EPOCH_INDEX), 0);
  guard.leaveStep();

  assert.equal(Atomics.load(state, IO_BUSY_INDEX), 0);
  assert.equal(Atomics.load(state, IO_EPOCH_INDEX), 1);
  assert.equal(guard.totalStallMs(), 900);
  assert.equal(guard.isStaleEpoch(0), true);
  assert.equal(guard.isStaleEpoch(1), false);

  // Next frame 16ms later advances virtual time by exactly 16ms, not 916ms.
  clock = 1932;
  assert.equal(guard.virtualNow(), 1032);

  // Short read under threshold deducts clock cleanly without bumping epoch.
  guard.enterStep();
  guard.withBlockingRead(() => {
    clock += STALL_EPOCH_THRESHOLD_MS - 20;
  });
  guard.leaveStep();
  assert.equal(Atomics.load(state, IO_EPOCH_INDEX), 1);
  assert.equal(guard.virtualNow(), 1032);
});

test("createInputGate + attachInput isolate stale clicks/keys/wheel during IO stall without sticking pre-stall holds", () => {
  const shared = new SharedArrayBuffer(16);
  const state = new Int32Array(shared, 0, 4);
  const gate = createInputGate(state);
  const canvas = Object.assign(new EventTarget(), {
    width: 1280,
    height: 720,
    focus() {},
    setPointerCapture() {},
    getBoundingClientRect: () => ({left: 0, top: 0, width: 1280, height: 720}),
  });
  const win = new EventTarget();
  const prevWindow = globalThis.window;
  Object.defineProperty(globalThis, "window", {value: win, writable: true, configurable: true});
  try {
    const sent = [];
    const detach = attachInput(canvas, values => sent.push(values), () => {}, () => ({width: 1280, height: 720}), gate);

    // Pre-stall Ctrl hold (keyCode 17) is forwarded.
    const ctrlDown = Object.assign(new Event("keydown"), {keyCode: 17, isComposing: false, metaKey: false});
    win.dispatchEvent(ctrlDown);
    assert.deepEqual(sent, [[4, 0, 0, 17, 0]]);
    sent.length = 0;

    // Enter I/O stall.
    Atomics.store(state, IO_BUSY_INDEX, 1);

    // Stale click, wheel, move, and fresh Enter press during stall are all dropped.
    canvas.dispatchEvent(Object.assign(new Event("pointerdown"), {button: 0, clientX: 100, clientY: 100, pointerId: 1}));
    canvas.dispatchEvent(Object.assign(new Event("pointerup"), {button: 0, clientX: 100, clientY: 100, pointerId: 1}));
    canvas.dispatchEvent(Object.assign(new Event("wheel"), {clientX: 100, clientY: 100, deltaY: 120}));
    win.dispatchEvent(Object.assign(new Event("keydown"), {keyCode: 13, isComposing: false, metaKey: false}));
    // Press right-click during stall, release AFTER stall -> release must also be dropped.
    canvas.dispatchEvent(Object.assign(new Event("pointerdown"), {button: 2, clientX: 100, clientY: 100, pointerId: 2}));
    assert.deepEqual(sent, []);

    // Releasing pre-stall held Ctrl during stall passes through so skip never sticks.
    win.dispatchEvent(Object.assign(new Event("keyup"), {keyCode: 17, isComposing: false, metaKey: false}));
    assert.deepEqual(sent, [[5, 0, 0, 17, 0]]);
    sent.length = 0;

    // Leave I/O stall.
    Atomics.store(state, IO_BUSY_INDEX, 0);

    // Release of right-click and Enter that started during stall are still swallowed.
    canvas.dispatchEvent(Object.assign(new Event("pointerup"), {button: 2, clientX: 100, clientY: 100, pointerId: 2}));
    win.dispatchEvent(Object.assign(new Event("keyup"), {keyCode: 13, isComposing: false, metaKey: false}));
    assert.deepEqual(sent, []);

    // Fresh click after stall delivers cleanly.
    canvas.dispatchEvent(Object.assign(new Event("pointerdown"), {button: 0, clientX: 200, clientY: 200, pointerId: 3}));
    canvas.dispatchEvent(Object.assign(new Event("pointerup"), {button: 0, clientX: 200, clientY: 200, pointerId: 3}));
    assert.equal(sent.length, 4);
    assert.deepEqual(sent[1], [2, 200, 200, 1, 0]);
    assert.deepEqual(sent[3], [3, 200, 200, 1, 0]);
    detach();
  } finally {
    Object.defineProperty(globalThis, "window", {value: prevWindow, writable: true, configurable: true});
  }
});

test("tryReadDirectChunked hits hot L1 synchronously and returns null on cache miss", () => {
  const out = new Uint8Array(4);
  const hitReader = {tryReadInto: (_id, _off, dst) => {dst.set([1, 2, 3, 4]); return 4;}};
  assert.equal(tryReadDirectChunked(hitReader, "f0", 0, out), 4);
  assert.deepEqual([...out], [1, 2, 3, 4]);

  const missReader = {tryReadInto: () => null};
  assert.equal(tryReadDirectChunked(missReader, "f0", 0, out), null);
  assert.equal(tryReadDirectChunked({}, "f0", 0, out), null);
});
