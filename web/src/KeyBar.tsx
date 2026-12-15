import { BAR_KEYS, BAR_LABELS, type BarKey } from './keys.ts';

interface Props {
  ctrl: boolean;
  onKey: (key: BarKey) => void;
}

export function KeyBar({ ctrl, onKey }: Props) {
  return (
    <div class="key-bar" role="toolbar" aria-label="Terminal keys">
      {BAR_KEYS.map((key) => (
        <button
          key={key}
          class={key === 'ctrl' && ctrl ? 'armed' : undefined}
          aria-pressed={key === 'ctrl' ? ctrl : undefined}
          onPointerDown={(e) => {
            e.preventDefault();
            onKey(key);
          }}
          onKeyDown={(e) => {
            if (e.key === 'Enter' || e.key === ' ') {
              e.preventDefault();
              onKey(key);
            }
          }}
        >
          {BAR_LABELS[key]}
        </button>
      ))}
    </div>
  );
}
