// Fills the tool table in site/index.html from the published catalog
// (crates/tg-mcp/data/tools.json) and the module each tool's handler lives in.
//
//   node site/gen-tools.mjs          rewrite the rows between the tools:start and tools:end markers
//   node site/gen-tools.mjs --check  fail if the rows are out of date
import { readFileSync, readdirSync, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const catalog = JSON.parse(readFileSync(join(root, "crates/tg-mcp/data/tools.json"), "utf8")).tools;

const AREAS = {
  send: "Messages", read: "Messages", manage: "Messages", messages_more: "Messages", buttons: "Messages",
  insights: "Messages", saved: "Messages", outgoing: "Messages",
  chats: "Chats", communities: "Chats", folders: "Chats", chat_settings: "Chats",
  groups: "Groups", invites: "Groups",
  contacts: "Contacts", people: "Contacts",
  profile: "Profile", accounts: "Profile", stats: "Profile", sessions: "Profile",
  media: "Media", custom_emoji: "Media", video: "Media", transcription: "Media", stories: "Media",
  events: "Events",
};

function rustFiles(dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((e) =>
    e.isDirectory() ? rustFiles(join(dir, e.name)) : e.name.endsWith(".rs") ? [join(dir, e.name)] : [],
  );
}

const sources = rustFiles(join(root, "crates/tg-tools/src/tools"))
  .filter((f) => !f.endsWith(join("tools", "mod.rs")))
  .map((f) => ({
    module: basename(dirname(f)) === "media" ? "media" : basename(f) === "mod.rs" ? basename(dirname(f)) : basename(f, ".rs"),
    text: readFileSync(f, "utf8"),
  }));

function areaOf(name) {
  // The module that registers the tool; a name can also appear elsewhere (an admin right, say).
  const hit =
    sources.find((s) => s.text.includes(`reg.register("${name}"`)) ??
    sources.find((s) => s.text.includes(`"${name}"`));
  const area = hit && AREAS[hit.module];
  if (!area) throw new Error(`no area for ${name} (module ${hit ? hit.module : "not found"})`);
  return area;
}

function summary(description) {
  const line = description.split("\n").map((l) => l.trim()).find((l) => l.length > 0) ?? "";
  const end = line.search(/\.(\s|$)/);
  return end === -1 ? line : line.slice(0, end + 1);
}

const tools = catalog.map((t) => ({
  name: t.name,
  area: areaOf(t.name),
  reads: Boolean(t.annotations && t.annotations.readOnlyHint),
  summary: summary(t.description),
}));

const VISIBLE = 8;
const typo = (v) => v.replace(/(\w)'(\w)/g, "$1\u2019$2").replace(/"([^"]*)"/g, "\u201c$1\u201d").replace(/\.\.\./g, "\u2026");
const escape = (v) => typo(v).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
const rows = tools
  .map((t, i) =>
    `<tr data-area="${t.area}"${i < VISIBLE ? "" : " hidden"}><td><code>${t.name}</code></td><td>${escape(t.summary)}</td><td>${t.area}</td><td>${t.reads ? "reads" : "changes"}</td></tr>`,
  )
  .join("\n");

const page = join(root, "site/index.html");
const html = readFileSync(page, "utf8");
const start = "<!-- tools:start -->\n";
const end = "<!-- tools:end -->";
const from = html.indexOf(start);
const to = html.indexOf(end);
if (from === -1 || to === -1) throw new Error("tool markers not found in site/index.html");
const next = html.slice(0, from + start.length) + rows + "\n" + html.slice(to);

if (process.argv.includes("--check")) {
  if (next !== html) { console.error("site/index.html tool table is out of date: run node site/gen-tools.mjs"); process.exit(1); }
  console.log(`site/index.html tool table is up to date (${tools.length} tools)`);
} else {
  writeFileSync(page, next);
  console.log(`wrote ${tools.length} tool rows into site/index.html`);
}
