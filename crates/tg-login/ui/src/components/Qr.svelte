<script lang="ts">
  // A QR code drawn the way the Telegram apps draw theirs: round dots, rounded finder squares
  // and the mark in the middle.
  let { size, modules }: { size: number; modules: string } = $props();

  const at = (x: number, y: number) =>
    x >= 0 && y >= 0 && x < size && y < size && modules[y * size + x] === '1';

  const inFinder = (x: number, y: number) =>
    (x < 7 && y < 7) || (x >= size - 7 && y < 7) || (x < 7 && y >= size - 7);

  const hole = $derived(Math.max(5, Math.round(size * 0.24)) | 1);
  const holeStart = $derived((size - hole) / 2);

  const dots = $derived.by(() => {
    const out: { x: number; y: number }[] = [];
    for (let y = 0; y < size; y += 1) {
      for (let x = 0; x < size; x += 1) {
        if (!at(x, y) || inFinder(x, y)) continue;
        const inHole =
          x >= holeStart - 0.5 && x < holeStart + hole && y >= holeStart - 0.5 && y < holeStart + hole;
        if (!inHole) out.push({ x, y });
      }
    }
    return out;
  });

  const finders = $derived([
    [0, 0],
    [size - 7, 0],
    [0, size - 7],
  ]);
</script>

<svg class="qr" viewBox="-1 -1 {size + 2} {size + 2}" role="img" aria-label="QR code for logging in">
  <rect x="-1" y="-1" width={size + 2} height={size + 2} rx="2" class="paper" />
  {#each dots as d (d.y * size + d.x)}
    <circle cx={d.x + 0.5} cy={d.y + 0.5} r="0.46" />
  {/each}
  {#each finders as [fx, fy] (`${fx}-${fy}`)}
    <rect x={fx! + 0.5} y={fy! + 0.5} width="6" height="6" rx="1.9" class="ring" />
    <rect x={fx! + 2} y={fy! + 2} width="3" height="3" rx="0.9" />
  {/each}
  <g transform="translate({holeStart + hole / 2} {holeStart + hole / 2})">
    <circle r={hole / 2 - 0.4} class="mark-bg" />
    <path
      d="M-1.55 -1.05h3.1M0 -1.05v2.6"
      transform="scale({hole / 6})"
      class="mark"
    />
  </g>
</svg>

<style>
  .qr {
    display: block;
    width: 100%;
    height: 100%;
  }

  .paper {
    fill: #ffffff;
  }

  circle,
  rect:not(.paper):not(.ring) {
    fill: var(--color-qr-dot);
  }

  .ring {
    fill: none;
    stroke: var(--color-qr-dot);
    stroke-width: 1;
  }

  .mark-bg {
    fill: #3390ec;
  }

  .mark {
    fill: none;
    stroke: #ffffff;
    stroke-width: 0.75;
    stroke-linecap: round;
  }
</style>
