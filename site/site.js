// Tabs, copy buttons, the held tool call in stage 3 and the tool filter.
(() => {
  // Tabs: arrow keys move between them, every panel shows without script.
  document.querySelectorAll("[data-switch]").forEach((box) => {
    const tabs = [...box.querySelectorAll('[role="tab"]')];
    const select = (tab, focus) => {
      tabs.forEach((t) => {
        const on = t === tab;
        t.setAttribute("aria-selected", String(on));
        t.tabIndex = on ? 0 : -1;
        document.getElementById(t.getAttribute("aria-controls")).hidden = !on;
      });
      if (focus) tab.focus();
    };
    tabs.forEach((tab, i) => {
      tab.addEventListener("click", () => select(tab, false));
      tab.addEventListener("keydown", (e) => {
        const step = e.key === "ArrowRight" ? 1 : e.key === "ArrowLeft" ? -1 : 0;
        if (!step) return;
        e.preventDefault();
        select(tabs[(i + step + tabs.length) % tabs.length], true);
      });
    });
  });

  // Copy the command next to the button.
  document.querySelectorAll("[data-copy]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const text = btn.parentElement.querySelector("code").textContent;
      try {
        await navigator.clipboard.writeText(text);
        btn.textContent = "Copied";
      } catch {
        btn.textContent = "Select and copy";
      }
      setTimeout(() => { btn.textContent = "Copy"; }, 1600);
    });
  });

  // Stage 3: the step in the middle of the screen decides which call is shown.
  const steps = [...document.querySelectorAll(".pinned__steps li")];
  const calls = [...document.querySelectorAll(".call")];
  if (steps.length && "IntersectionObserver" in window) {
    const show = (n) => {
      steps.forEach((s) => s.classList.toggle("is-active", s.dataset.step === n));
      calls.forEach((c) => c.classList.toggle("is-active", c.dataset.call === n));
    };
    const io = new IntersectionObserver((entries) => {
      entries.forEach((e) => { if (e.isIntersecting) show(e.target.dataset.step); });
    }, { rootMargin: "-45% 0px -45% 0px" });
    steps.forEach((s) => io.observe(s));
  }

  // Tool table: search, area filter and the first four rows until asked for more.
  const rows = [...document.querySelectorAll(".tools tbody tr")];
  const input = document.getElementById("tool-q");
  const count = document.querySelector("[data-count]");
  const more = document.querySelector("[data-more]");
  if (!rows.length || !input) return;
  let all = false;
  const apply = () => {
    const q = input.value.trim().toLowerCase();
    const area = document.querySelector('input[name="area"]:checked').value;
    const filtering = q !== "" || area !== "";
    let shown = 0, matched = 0;
    rows.forEach((r) => {
      const hit = (!area || r.dataset.area === area) && (!q || r.textContent.toLowerCase().includes(q));
      if (hit) matched += 1;
      const visible = hit && (all || filtering || shown < 4);
      if (visible) shown += 1;
      r.hidden = !visible;
    });
    count.textContent = matched === 0 ? "No tool matches that." : `Showing ${shown} of ${filtering ? matched : rows.length}.`;
    more.hidden = all || filtering;
  };
  input.addEventListener("input", apply);
  document.querySelectorAll('input[name="area"]').forEach((r) => r.addEventListener("change", apply));
  more.addEventListener("click", () => { all = true; apply(); });
})();
