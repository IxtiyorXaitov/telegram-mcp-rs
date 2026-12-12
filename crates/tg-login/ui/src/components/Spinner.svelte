<script lang="ts">
  let { size = 2, light = false }: { size?: number; light?: boolean } = $props();
</script>

<svg
  class="spinner"
  class:light
  style:width="{size}rem"
  style:height="{size}rem"
  viewBox="0 0 50 50"
  role="progressbar"
  aria-label="Loading"
>
  <circle cx="25" cy="25" r="20" fill="none" stroke-width="4" />
</svg>

<style>
  .spinner {
    animation: rotate 1.2s linear infinite;
  }

  circle {
    stroke: var(--color-primary);
    stroke-linecap: round;
    stroke-dasharray: 90 150;
    stroke-dashoffset: 0;
    animation: dash 1.5s var(--ease) infinite;
  }

  .light circle {
    stroke: var(--color-white);
  }

  @keyframes rotate {
    to {
      transform: rotate(360deg);
    }
  }

  @keyframes dash {
    0% {
      stroke-dasharray: 1 150;
      stroke-dashoffset: 0;
    }
    50% {
      stroke-dasharray: 90 150;
      stroke-dashoffset: -35;
    }
    100% {
      stroke-dasharray: 90 150;
      stroke-dashoffset: -124;
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .spinner,
    circle {
      animation-duration: 2.4s !important;
      animation-iteration-count: infinite !important;
    }
  }
</style>
