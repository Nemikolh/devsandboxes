// Touch scrolling for the terminal: a one-finger drag, and the flick after it, become scroll
// distances in pixels (positive: further down, as a wheel's `deltaY`), which `Terminal` sends where
// a mouse wheel's would go. A tap stays a tap: nothing is taken until the finger moves past
// `DRAG_THRESHOLD_PX`.

export const DRAG_THRESHOLD_PX = 8;
const FRICTION_PER_FRAME = 0.95;
const FRAME_MS = 16;
const STOP_PX_PER_MS = 0.02;
const VELOCITY_SMOOTHING = 0.8;

export function decayed(velocity: number, dt: number): number {
  const v = velocity * FRICTION_PER_FRAME ** (dt / FRAME_MS);
  return Math.abs(v) < STOP_PX_PER_MS ? 0 : v;
}

export function smoothedVelocity(previous: number, dy: number, dt: number): number {
  if (dt <= 0) return previous;
  return VELOCITY_SMOOTHING * (dy / dt) + (1 - VELOCITY_SMOOTHING) * previous;
}

export interface ScrollAt {
  clientX: number;
  clientY: number;
}

export function attachTouchScroll(host: HTMLElement, scroll: (deltaY: number, at: ScrollAt) => void): () => void {
  let lastY = 0;
  let at: ScrollAt = { clientX: 0, clientY: 0 };
  let lastT = 0;
  let travelled = 0;
  let dragging = false;
  let velocity = 0;
  let frame = 0;

  const wheel = (deltaY: number) => {
    if (deltaY !== 0) scroll(deltaY, at);
  };
  const stopFlick = () => {
    cancelAnimationFrame(frame);
    frame = 0;
  };
  const flick = (t: number) => {
    const dt = t - lastT;
    lastT = t;
    velocity = decayed(velocity, dt);
    if (velocity === 0) return void (frame = 0);
    wheel(velocity * dt);
    frame = requestAnimationFrame(flick);
  };

  const start = (e: TouchEvent) => {
    stopFlick();
    if (e.touches.length !== 1) return void (dragging = false);
    lastY = e.touches[0].clientY;
    at = { clientX: e.touches[0].clientX, clientY: e.touches[0].clientY };
    lastT = e.timeStamp;
    travelled = 0;
    velocity = 0;
    dragging = false;
  };
  const move = (e: TouchEvent) => {
    if (e.touches.length !== 1) return;
    const y = e.touches[0].clientY;
    at = { clientX: e.touches[0].clientX, clientY: y };
    const dy = lastY - y;
    const dt = e.timeStamp - lastT;
    lastY = y;
    lastT = e.timeStamp;
    travelled += Math.abs(dy);
    if (!dragging && travelled < DRAG_THRESHOLD_PX) return;
    dragging = true;
    e.preventDefault();
    velocity = smoothedVelocity(velocity, dy, dt);
    wheel(dy);
  };
  const end = () => {
    if (!dragging) return;
    dragging = false;
    lastT = performance.now();
    if (velocity !== 0) frame = requestAnimationFrame(flick);
  };

  host.addEventListener('touchstart', start, { passive: true });
  host.addEventListener('touchmove', move, { passive: false });
  host.addEventListener('touchend', end);
  host.addEventListener('touchcancel', end);
  return () => {
    stopFlick();
    host.removeEventListener('touchstart', start);
    host.removeEventListener('touchmove', move);
    host.removeEventListener('touchend', end);
    host.removeEventListener('touchcancel', end);
  };
}
