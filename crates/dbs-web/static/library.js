"use strict";
// Library extras, loaded after app.js (shares its globals): revision diff in the
// item drawer, and saved searches (kept in this browser's localStorage).

// --- pure helpers (unit-tested in tests-js/library.test.js) -------------------

// Flattens JSON into a null-prototype map keyed by the JSON-encoded path
// segments (unambiguous even for keys containing dots or brackets); each value
// is {path, value}. Nested empty containers count as leaves.
function flattenJson(value, segs = [], out = Object.create(null)) {
  const isObj = value !== null && typeof value === "object";
  const keys = isObj ? Object.keys(value) : [];
  if (!isObj || !keys.length) {
    if (segs.length || !isObj) out[JSON.stringify(segs)] = { path: showPath(segs), value };
    return out;
  }
  for (const k of keys) flattenJson(value[k], [...segs, Array.isArray(value) ? Number(k) : k], out);
  return out;
}

function showPath(segs) {
  if (!segs.length) return "$";
  return segs.map((k, i) => (typeof k === "number" ? `[${k}]` : (i ? "." : "") + k)).join("");
}

// Field-level changes from `a` to `b`, sorted by path.
function diffRaw(a, b) {
  const x = flattenJson(a), y = flattenJson(b);
  return [...new Set([...Object.keys(x), ...Object.keys(y)])].flatMap((key) => {
    const [before, after] = [x[key], y[key]];
    const path = (before || after).path;
    if (!after) return [{ path, kind: "removed", before: before.value }];
    if (!before) return [{ path, kind: "added", after: after.value }];
    return JSON.stringify(before.value) === JSON.stringify(after.value)
      ? [] : [{ path, kind: "changed", before: before.value, after: after.value }];
  }).sort((p, q) => (p.path < q.path ? -1 : p.path > q.path ? 1 : 0));
}

const SAVED_KEY = "dbs-saved-searches";

function parseSaved(text) {
  try {
    const list = JSON.parse(text || "[]");
    return Array.isArray(list) ? list.filter((s) => s && typeof s.name === "string" && s.filters) : [];
  } catch (_) { return []; }
}

// Adds or replaces (by name) one saved search, newest last.
function withSaved(list, name, filters) {
  return [...list.filter((s) => s.name !== name), { name, filters }];
}

// --- revision diff in the item drawer ----------------------------------------

const fmtVal = (v) => (typeof v === "string" ? v : JSON.stringify(v));

function diffView(a, b) {
  const rows = diffRaw(a.raw, b.raw);
  const titleChanged = a.title !== b.title;
  const box = el("div", { className: "rev-diff" });
  if (titleChanged && !rows.some((r) => r.path === "title")) rows.unshift({ path: "title", kind: "changed", before: a.title, after: b.title });
  if (!rows.length) return el("p", { className: "muted", textContent: "No field differences." });
  rows.forEach((r) => {
    const line = el("div", { className: "rev-row " + r.kind }, el("span", { className: "rev-path mono", textContent: r.path }));
    if (r.kind !== "added") line.append(el("del", { textContent: fmtVal(r.before) }));
    if (r.kind !== "removed") line.append(el("ins", { textContent: fmtVal(r.after) }));
    box.append(line);
  });
  return box;
}

async function renderRevisions(body, itemId, isCurrent = () => true) {
  let revs;
  try { revs = (await api(`/api/items/${itemId}/revisions`)).revisions; }
  catch (e) { if (isCurrent()) body.append(el("p", { className: "muted", textContent: e.message })); return; }
  if (!isCurrent() || revs.length < 2) return;
  const opts = (sel) => revs.map((r, i) => {
    const o = el("option", { value: i, textContent: `rev ${r.revision} · ${fmtStamp(r.captured_at)} · ${r.change_kind}` });
    o.selected = i === sel;
    return o;
  });
  const from = el("select", { ariaLabel: "From revision" }, ...opts(revs.length - 2));
  const to = el("select", { ariaLabel: "To revision" }, ...opts(revs.length - 1));
  const out = el("div");
  const show = () => out.replaceChildren(diffView(revs[from.value], revs[to.value]));
  from.addEventListener("change", show);
  to.addEventListener("change", show);
  show();
  body.append(el("section", { className: "rev-section" },
    el("h4", { textContent: `Revisions (${revs.length})` }),
    el("div", { className: "row wrap" }, from, el("span", { className: "muted", textContent: "→" }), to), out));
}

// --- saved searches ------------------------------------------------------------

const loadSaved = () => parseSaved(localStorage.getItem(SAVED_KEY));
function storeSaved(list) {
  try { localStorage.setItem(SAVED_KEY, JSON.stringify(list)); return true; }
  catch (e) { toast(`Could not save: ${e.message}`, "err"); return false; }
}

function refreshSavedMenu(selected = "") {
  const sel = $("#saved-searches");
  sel.replaceChildren(el("option", { value: "", textContent: "Saved searches…" }),
    ...loadSaved().map((s) => el("option", { value: s.name, textContent: s.name })));
  sel.value = selected;
  $("#saved-delete").disabled = !selected;
}

function applySaved(f) {
  $("#browse-q").value = f.q || "";
  $("#browse-type").value = (f.types || []).join(",");
  $("#browse-since").value = f.since || "";
  $("#browse-until").value = f.until || "";
  setChip($("#browse-deleted"), !!f.deleted);
  setChip($("#browse-gone"), !!f.only);
  setChip($("#browse-rotted"), !!f.rotted);
  BROWSE_SOURCES.clear();
  (f.sources || []).forEach((s) => BROWSE_SOURCES.add(s));
  browseOffset = 0;
  loadBrowseChips();
  loadBrowse();
}

function setChip(chip, on) {
  chip.classList.toggle("on", on);
  chip.setAttribute("aria-pressed", on ? "true" : "false");
}

if (typeof document !== "undefined" && $("#saved-searches")) {
  $("#saved-searches").addEventListener("change", (e) => {
    const hit = loadSaved().find((s) => s.name === e.target.value);
    refreshSavedMenu(hit ? hit.name : "");
    if (hit) applySaved(hit.filters);
  });
  $("#saved-save").addEventListener("click", () => {
    const f = browseFilterValues();
    const name = (window.prompt("Name this search", f.q || "") || "").trim();
    if (!name) return;
    if (!storeSaved(withSaved(loadSaved(), name, f))) return;
    refreshSavedMenu(name);
    toast(`Saved “${name}”`);
  });
  $("#saved-delete").addEventListener("click", () => {
    const name = $("#saved-searches").value;
    if (storeSaved(loadSaved().filter((s) => s.name !== name))) refreshSavedMenu();
  });
  $("#browse-gone").addEventListener("click", (e) => {
    setChip(e.currentTarget, !e.currentTarget.classList.contains("on"));
    browseOffset = 0;
    loadBrowse();
  });
  refreshSavedMenu();
}

if (typeof module !== "undefined") module.exports = { flattenJson, diffRaw, parseSaved, withSaved };
