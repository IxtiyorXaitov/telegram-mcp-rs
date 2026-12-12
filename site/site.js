// Tabs, copy buttons, the Windows install command, the nav rule and the tool filter.
// Without script every panel and the first command still show.
(() => {
  const isWindows = /Windows/i.test(navigator.userAgent);

  // Tabs: arrow keys move between them.
  const selectTab = (tab, focus) => {
    const tabs = [...tab.closest('[role="tablist"]').querySelectorAll('[role="tab"]')];
    tabs.forEach((t) => {
      const on = t === tab;
      t.setAttribute("aria-selected", String(on));
      t.tabIndex = on ? 0 : -1;
      document.getElementById(t.getAttribute("aria-controls")).hidden = !on;
    });
    if (focus) tab.focus();
  };
  document.querySelectorAll('[role="tablist"]').forEach((list) => {
    const tabs = [...list.querySelectorAll('[role="tab"]')];
    tabs.forEach((tab, i) => {
      tab.addEventListener("click", () => selectTab(tab, false));
      tab.addEventListener("keydown", (e) => {
        const step = e.key === "ArrowRight" ? 1 : e.key === "ArrowLeft" ? -1 : 0;
        if (!step) return;
        e.preventDefault();
        selectTab(tabs[(i + step + tabs.length) % tabs.length], true);
      });
    });
  });

  // On Windows, show the PowerShell command first.
  if (isWindows) {
    document.querySelectorAll("[data-cmd]").forEach((c) => { c.hidden = c.dataset.cmd !== "win"; });
    const win = document.getElementById("t-win");
    if (win) selectTab(win, false);
  }

  // Copy the visible command next to the button.
  document.querySelectorAll("[data-copy]").forEach((btn) => {
    const label = btn.textContent;
    btn.addEventListener("click", async () => {
      const code = [...btn.parentElement.querySelectorAll("code")].find((c) => !c.hidden);
      try {
        await navigator.clipboard.writeText(code.textContent.trim());
        btn.textContent = "Copied";
        btn.dataset.done = "";
      } catch {
        btn.textContent = "Select it";
      }
      setTimeout(() => { btn.textContent = label; delete btn.dataset.done; }, 1600);
    });
  });

  // A rule under the nav once the page has scrolled.
  const nav = document.querySelector(".nav");
  const onScroll = () => nav.toggleAttribute("data-scrolled", window.scrollY > 8);
  window.addEventListener("scroll", onScroll, { passive: true });
  onScroll();

  // Tool table: search, area filter, and the first rows until asked for more.
  const FIRST = 8;
  const rows = [...document.querySelectorAll(".tools tbody tr")];
  const input = document.getElementById("tool-q");
  const count = document.querySelector("[data-count]");
  const more = document.querySelector("[data-more]");
  if (!rows.length || !input) return;
  let all = false;
  const apply = () => {
    const q = input.value.trim().toLowerCase().replace(/\s+/g, "_");
    const area = document.querySelector('input[name="area"]:checked').value;
    const filtering = q !== "" || area !== "";
    let shown = 0, matched = 0;
    rows.forEach((r) => {
      const text = r.textContent.toLowerCase();
      const hit = (!area || r.dataset.area === area) && (!q || text.includes(q) || text.includes(q.replace(/_/g, " ")));
      if (hit) matched += 1;
      const visible = hit && (all || filtering || shown < FIRST);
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
