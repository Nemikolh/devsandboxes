// The part of the window the user can see. A phone's on-screen keyboard shrinks it but not the
// layout viewport, so a panel pinned to the window would sit behind the keyboard.

import { useEffect, useState } from 'preact/hooks';

export interface Box {
  top: number;
  height: number;
}

export interface VisualViewportLike {
  offsetTop: number;
  height: number;
}

export function visibleBox(vv: VisualViewportLike | null | undefined): Box | null {
  return vv ? { top: Math.round(vv.offsetTop), height: Math.round(vv.height) } : null;
}

export function useMedia(query: string): boolean {
  const [matches, setMatches] = useState(() => matchMedia(query).matches);
  useEffect(() => {
    const list = matchMedia(query);
    const update = () => setMatches(list.matches);
    update();
    list.addEventListener('change', update);
    return () => list.removeEventListener('change', update);
  }, [query]);
  return matches;
}

export function useVisibleBox(): Box | null {
  const [box, setBox] = useState(() => visibleBox(window.visualViewport));
  useEffect(() => {
    const vv = window.visualViewport;
    if (!vv) return;
    const update = () => setBox(visibleBox(vv));
    vv.addEventListener('resize', update);
    vv.addEventListener('scroll', update);
    return () => {
      vv.removeEventListener('resize', update);
      vv.removeEventListener('scroll', update);
    };
  }, []);
  return box;
}
