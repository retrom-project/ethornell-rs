// Retrom additions: MPL-2.0. Compositor-paced worker frame loop with monotonic clock.
export const FRAME_MS = 1000 / 60;

export function createFrameLoop(onTick, env = globalThis) {
  const getNow = () => (typeof env.performance?.now === "function" ? env.performance.now() : Date.now());
  const useRaf = typeof env.requestAnimationFrame === "function";
  let handle = 0;
  let handleKind = 0; // 1 = rAF, 2 = timeout
  let stopped = false;
  let paused = false;
  let nextTick = 0;
  let lastNow = 0;

  function monotonicNow() {
    const current = getNow();
    if (Number.isFinite(current) && current > lastNow) lastNow = current;
    return lastNow;
  }

  function cancel() {
    if (!handle) return;
    if (handleKind === 1 && typeof env.cancelAnimationFrame === "function") env.cancelAnimationFrame(handle);
    else if (handleKind === 2) env.clearTimeout(handle);
    handle = 0;
    handleKind = 0;
  }

  function schedule() {
    if (stopped || paused || handle) return;
    if (useRaf) {
      handleKind = 1;
      handle = env.requestAnimationFrame(() => {
        handle = 0;
        handleKind = 0;
        run();
      });
    } else {
      const now = monotonicNow();
      if (!nextTick || now - nextTick > FRAME_MS * 4) nextTick = now + FRAME_MS;
      const delay = Math.max(0, nextTick - now);
      handleKind = 2;
      handle = env.setTimeout(() => {
        handle = 0;
        handleKind = 0;
        nextTick += FRAME_MS;
        run();
      }, delay);
    }
  }

  function run() {
    if (stopped || paused) return;
    const now = monotonicNow();
    if (onTick(now) === false) return;
    schedule();
  }

  return {
    monotonicNow,
    start() {
      if (stopped || paused) return;
      nextTick = monotonicNow() + FRAME_MS;
      schedule();
    },
    pause() {
      paused = true;
      nextTick = 0;
      cancel();
    },
    resume() {
      if (stopped || !paused) return;
      paused = false;
      nextTick = 0;
      run();
    },
    stop() {
      stopped = true;
      nextTick = 0;
      cancel();
    },
  };
}
