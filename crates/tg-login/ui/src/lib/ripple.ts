// The ink ripple that spreads from the pointer on buttons and list rows.

import type { Attachment } from 'svelte/attachments';

export function ripple(light = false): Attachment<HTMLElement> {
  return (node) => {
    node.classList.add('ripple-host');
    const down = (e: PointerEvent) => {
      if (e.button !== 0 || node.hasAttribute('disabled')) return;
      const rect = node.getBoundingClientRect();
      const size = Math.hypot(rect.width, rect.height) * 2;
      const wave = document.createElement('span');
      wave.className = 'ripple';
      wave.style.width = wave.style.height = `${size}px`;
      wave.style.left = `${e.clientX - rect.left - size / 2}px`;
      wave.style.top = `${e.clientY - rect.top - size / 2}px`;
      if (light) wave.style.setProperty('--ripple-color', 'var(--color-ripple-light)');
      node.appendChild(wave);
      wave.addEventListener('animationend', () => wave.remove(), { once: true });
    };
    node.addEventListener('pointerdown', down);
    return () => node.removeEventListener('pointerdown', down);
  };
}
