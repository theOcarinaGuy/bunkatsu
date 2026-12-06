// Bunkatsu front end. Talks to the Rust side through window.__TAURI__ (withGlobalTauri).
"use strict";

const T = window.__TAURI__;
const invoke = T.core.invoke;
const listen = T.event.listen;
const $ = (id) => document.getElementById(id);

const store = {
  get(k) { try { return localStorage.getItem("bunkatsu." + k); } catch (e) { return null; } },
  set(k, v) { try { localStorage.setItem("bunkatsu." + k, v); } catch (e) {} },
};

const state = { file: null, dest: null, drives: [], running: false, outDir: null, startedAt: 0, speed: 0, lastDone: 0, lastT: 0,
  queue: [], queueRun: false, stopQueue: false, waiter: null,
  arcs: [], arc: null, unpacking: false, unpacked: [],
  dump: null, dumping: false };

/* ---------- formatting ---------- */
function size(bytes) {
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0, n = bytes;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return (i === 0 ? n : n.toFixed(n < 10 ? 2 : 1)) + " " + u[i];
}
function duration(s) {
  if (!isFinite(s) || s < 0) return "";
  if (s < 60) return "under a minute";
  const m = Math.round(s / 60);
  return m < 60 ? `about ${m} min` : `about ${Math.floor(m / 60)} h ${m % 60} min`;
}
function sep() { return navigator.userAgent.includes("Windows") ? "\\" : "/"; }
function join(dir, name) { return dir.endsWith("/") || dir.endsWith("\\") ? dir + name : dir + sep() + name; }
function icon(name) { return `<svg class="ic" aria-hidden="true"><use href="#i-${name}"/></svg>`; }
function esc(s) { return String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c])); }

let toastTimer;
function toast(msg, bad) {
  document.querySelectorAll(".toast").forEach((t) => t.remove());
  const t = document.createElement("div");
  t.className = "toast" + (bad ? " bad" : "");
  t.setAttribute("role", "status");
  t.textContent = msg;
  document.body.append(t);
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => t.remove(), bad ? 5000 : 2600);
}

/* ---------- step 1: the file ---------- */
async function chooseFile(add) {
  const picked = await T.dialog.open({
    title: add === true ? "Add files" : "Choose the files to split or copy",
    multiple: true,
    directory: false,
    defaultPath: store.get("srcDir") || undefined,
    filters: [
      state.mode === "archive" && add !== true
        ? { name: "Archives", extensions: ["rar", "zip", "7z", "001", "RAR", "ZIP", "7Z"] }
        : { name: "Switch files and archives", extensions: ["nsp", "xci", "nsz", "xcz", "rar", "zip", "7z", "001", "NSP", "XCI", "NSZ", "XCZ", "RAR", "ZIP", "7Z"] },
      { name: "All files", extensions: ["*"] },
    ],
  });
  if (!picked) return;
  const paths = Array.isArray(picked) ? picked : [picked];
  if (add !== true) state.queue = [];
  await addFiles(paths);
}

async function chooseSplitFolder() {
  const picked = await T.dialog.open({
    title: "Choose a game folder that's already split",
    directory: true,
    multiple: false,
    defaultPath: state.dest?.path || store.get("srcDir") || undefined,
  });
  if (!picked) return;
  if (await invoke("is_dump", { path: picked })) return showDump(picked);
  setMode("split");
  state.queue = []; renderQueue(); await setFile(picked);
}

/* ---------- what the person came to do: only its steps are shown ---------- */
const MODES = {
  home: { name: "" },
  split: { name: "Put games on the card", src: "Games to put on the card", dest: "Save to",
    drop: ["Drop a .nsp, .xci or .nsz here", "or pick them from any folder on this computer. Several at once (a game, its update, its DLC) are done one after another.", "Choose files…"],
    steps: { stepSrc: 1, stepDest: 2, stepGo: 3 } },
  archive: { name: "Unpack an archive", src: "Archive to unpack", dest: "Save to",
    drop: ["Drop a .rar, .zip or .7z here", "or pick it from any folder on this computer. It's unpacked on this computer first, then its games are put on the card. An archive in parts (.part1.rar, .001) is read whole.", "Choose an archive…"],
    steps: { stepSrc: 1, stepDest: 2, stepGo: 3 } },
  dump: { name: "Write my own dump", src: "Your dump", dest: "Save to: the card's nx2-flow/games folder",
    drop: ["Drop your dump's folder here", "the folder with exefs and romfs in it, or any folder above it: Bunkatsu finds the game inside.", "Choose the folder…"],
    steps: { stepSrc: 1, stepDest: 2, stepDumpGo: 3 } },
  covers: { name: "Add covers", dest: "Your card", steps: { stepDest: 1, stepCard: 2 } },
};

function setMode(m) {
  if (state.mode === m) return;
  state.mode = m;
  const M = MODES[m];
  $("app").dataset.mode = m;
  $("startOver").hidden = m === "home";
  $("modeName").textContent = M.name;
  for (const [id, n] of Object.entries(M.steps || {})) $(id).querySelector(".num").textContent = n;
  if (M.src) $("h-src").textContent = M.src;
  if (M.dest) $("h-dest").textContent = M.dest;
  if (M.drop) $("dropIcon").setAttribute("href", m === "dump" ? "#i-folder" : m === "archive" ? "#i-archive" : "#i-file");
  if (M.drop) { $("dropTitle").textContent = M.drop[0]; $("dropText").textContent = M.drop[1]; $("pickLabel").textContent = M.drop[2]; }
  if (m === "covers") { $("stepCard").hidden = false; if (state.dest && !state.cardGames) scanCard(); }
  update();
  window.scrollTo({ top: 0 });
}

/** Back to the start, forgetting the files (the card stays chosen). */
function startOver() {
  if (state.running || state.unpacking || state.dumping) return toast("Stop what's running first.", true);
  clearAll(true);
  setMode("home");
}

async function chooseDumpFolder() {
  const picked = await T.dialog.open({ title: "Choose your dump's folder", directory: true, multiple: false, defaultPath: store.get("srcDir") || undefined });
  if (!picked) return;
  const path = Array.isArray(picked) ? picked[0] : picked;
  if (await invoke("is_dump", { path })) return showDump(path);
  toast("No dumped game was found in that folder: it needs exefs (with main and main.npdm) and romfs, up to 4 folders down.", true);
}

/* ---------- a dumped game: exefs/ + romfs/, written as an nx2-flow game folder ---------- */

async function showDump(path) {
  if (state.dumping) return toast("A game is being written already.", true);
  const d = { path, info: null, name: null, error: null, result: null };
  setMode("dump");
  state.dump = d;
  $("drop").hidden = true; $("altPick").hidden = true;
  $("dumpBox").hidden = false; $("stepDumpGo").hidden = false;
  $("dName").textContent = "Reading the dump…";
  $("dFacts").innerHTML = "<span>counting its files (a big game has hundreds of thousands)</span>";
  $("dPath").textContent = path;
  $("dIcon").hidden = true; $("dIconFb").style.display = "";
  $("dNote").hidden = true; $("dProg").hidden = true; $("dGo").disabled = true;
  $("dChoices").hidden = true; $("dIntoRow").hidden = true; $("dKeepRow").hidden = true;
  $("dKeep").checked = store.get("dKeep") === "1";
  let info;
  let roots = [];
  try { roots = await invoke("find_dumps", { path }); } catch (e) {}
  if (state.dump !== d) return;
  if (roots.length > 1) {
    // several games in that folder: the person picks one
    $("dName").textContent = `${roots.length} dumped games in this folder`;
    $("dFacts").innerHTML = "<span>choose the one to write</span>";
    $("dNote").hidden = false; $("dNote").className = "warn";
    $("dNote").innerHTML = `${icon("folder")}<span class="dpick">${roots.map((r, k) => `<button class="linkbtn" data-k="${k}">${esc(r.replace(path, "").replace(/^[\\/]/, "") || r)}</button>`).join("<br>")}</span>`;
    $("dNote").querySelectorAll("button[data-k]").forEach((b) => b.addEventListener("click", () => showDump(roots[+b.dataset.k])));
    return;
  }
  if (roots.length === 1) path = roots[0];
  try { info = await invoke("inspect_dump", { path }); } catch (e) { d.error = String(e); }
  if (state.dump !== d) return;
  if (!info && !d.error) d.error = "That folder isn't a dumped game (exefs/ with main and main.npdm, and romfs/).";
  d.info = info;
  if (info) {
    try {
      const t = await invoke("lookup_title", { id: info.base });
      d.name = t.name || null;
      if (t.icon) { $("dIcon").src = t.icon; $("dIcon").hidden = false; $("dIconFb").style.display = "none"; }
      d.iconUrl = t.icon_url || null;
    } catch (e) {}
    const name = d.name || info.folder_name || "Game";
    $("dFolder").value = `${name.replace(/[<>:"/\\|?*]/g, " ").replace(/\s+/g, " ").trim()} [${info.title_id}]`;
  }
  renderDump();
}

function dumpMode() { return document.querySelector("input[name=dmode]:checked")?.value || "pack"; }

function renderDump() {
  const d = state.dump;
  if (!d) return;
  const i = d.info;
  $("addLine").hidden = true;
  if (!i) {
    $("dName").textContent = "Not a dumped game";
    $("dFacts").innerHTML = "";
    $("dNote").hidden = false; $("dNote").className = "warn bad";
    $("dNote").innerHTML = `${icon("alert")}<span>${esc(d.error || "")}</span>`;
    $("dGo").disabled = true;
    return;
  }
  const fat = !!state.dest?.drive?.fat;
  const parts = Math.max(1, Math.ceil(i.image_size / 0xFFFF0000));
  $("dName").textContent = d.name || i.folder_name;
  $("dFacts").innerHTML = [`<code class="code">${esc(i.title_id)}</code>`, i.version != null ? `<span>v${i.version}</span>` : "",
    `<span>${i.romfs_files.toLocaleString()} files</span>`, `<span>${size(i.romfs_bytes + i.exefs_bytes)}</span>`,
    d.name ? "" : `<span>not in the game list: name from the folder</span>`].join("");
  const image = i.romfs === "image";
  $("dChoices").hidden = image;
  const tooBig = fat && i.biggest >= 0xFFFFFFFF;
  $("dFolderChoice").classList.toggle("off", tooBig);
  document.querySelector("input[name=dmode][value=folder]").disabled = tooBig || state.dumping;
  document.querySelector("input[name=dmode][value=pack]").disabled = state.dumping;
  if (tooBig && dumpMode() === "folder") document.querySelector("input[name=dmode][value=pack]").checked = true;
  $("dPackText").textContent = `One ${size(i.image_size)} image${parts > 1 ? `, written in ${parts} parts of 4 GB` : ""}, each checked. nx2-flow serves it whole, which a game of ${i.romfs_files.toLocaleString()} files needs to start with all of them. It's built on this computer first. nx2-flow hasn't tried parts on a FAT32 card yet.`;
  $("dFolderText").textContent = tooBig
    ? `Not on this card: ${i.biggest_name} is ${size(i.biggest)}, and FAT32 takes no file of 4 GB or more.`
    : `${i.romfs_files.toLocaleString()} files written one by one, each checked: much slower for this many. nx2-flow lays them over the title's files one by one, which a game this big may not start with.`;
  const pack = !image && dumpMode() === "pack";
  $("dIntoRow").hidden = !pack; $("dKeepRow").hidden = !pack;
  const into = store.get("arcInto");
  $("dInto").textContent = into || (i.root.replace(/[\\/][^\\/]*$/, "") || i.root);
  $("dIntoReset").hidden = !into;
  $("dIntoPick").disabled = state.dumping;

  let msg = d.result, tone = d.resultTone || "ok";
  if (!msg) {
    const dest = state.dest;
    const need = i.exefs_bytes + (pack || image ? i.image_size : i.romfs_bytes);
    if (!dest) { msg = "Choose the card in step 2: its nx2-flow/games folder."; tone = "bad"; }
    else if (dest.drive?.free != null && dest.drive.free < need) { msg = `Not enough space on the card: it needs ${size(need)}, there are ${size(dest.drive.free)} free.`; tone = "bad"; }
    else if (!$("dFolder").value.trim()) { msg = "Give its folder on the card a name."; tone = "bad"; }
    else {
      const inGames = lastSegment(dest.path).toLowerCase() === "games";
      msg = `Goes to ${join(dest.path, $("dFolder").value.trim())}: exefs/ and ${pack || image ? `romfs.bin${parts > 1 ? ` (${parts} parts)` : ""}` : "romfs/"}.` +
        (inGames ? "" : " nx2-flow only lists games in nx2-flow/games, so that is usually the folder to choose.");
      tone = inGames ? "ok" : "";
    }
  }
  $("dNote").hidden = false;
  $("dNote").className = `warn ${tone}`;
  $("dNote").innerHTML = `${icon(tone === "ok" ? "check" : "alert")}<span>${esc(msg)}</span>`;
  $("dGo").disabled = state.dumping || state.running || state.unpacking || !state.dest || (tone === "bad" && !d.result);
  $("dGo").querySelector("span").textContent = d.result && d.resultTone === "ok" ? "Write it again" : "Write it to the card";
  $("dWhy").textContent = state.running ? "After the file being written now." : "";
}

async function goDump() {
  const d = state.dump;
  if (!d?.info || state.dumping || !state.dest) return;
  store.set("dKeep", $("dKeep").checked ? "1" : "0");
  d.result = null;
  state.dumping = true; d.startedAt = performance.now(); d.lastStage = null;
  $("dProg").hidden = false; $("dGo").disabled = true; $("dDrop").disabled = true; $("dFolder").disabled = true;
  $("dSkip").hidden = !$("verify").checked; $("dSkip").disabled = false;
  $("dFill").style.width = "0%"; $("dPct").textContent = "0%"; $("dStats").textContent = "Starting…";
  $("dStage").textContent = dumpMode() === "pack" && d.info.romfs === "folder" ? "Packing romfs.bin" : "Writing to the card";
  update();
  try {
    await invoke("start_dump", { root: d.info.root, dest: state.dest.path, name: $("dFolder").value.trim(),
      mode: d.info.romfs === "image" ? "pack" : dumpMode(), into: store.get("arcInto") || null, keep: $("dKeep").checked, verify: $("verify").checked });
  } catch (e) { dumpEnded(); d.result = String(e); d.resultTone = "bad"; renderDump(); }
}

function dumpEnded() {
  state.dumping = false;
  $("dProg").hidden = true; $("dDrop").disabled = false; $("dFolder").disabled = false;
  update();
}

listen("dump://progress", ({ payload: p }) => {
  const d = state.dump;
  if (!d) return;
  if (d.lastStage !== p.stage + p.step) { d.lastStage = p.stage + p.step; d.stageAt = performance.now(); d.stageFrom = p.done; }
  const pct = p.total ? Math.floor((p.done / p.total) * 100) : 0;
  $("dFill").style.width = pct + "%"; $("dPct").textContent = pct + "%";
  $("dProg").classList.toggle("verify", p.stage === "check");
  const step = p.steps > 1 ? ` · step ${p.step} of ${p.steps}` : "";
  $("dStage").textContent = (p.stage === "pack" ? "Packing romfs.bin on this computer" : p.stage === "write" ? "Writing to the card" : "Checking the card") + step;
  const secs = (performance.now() - d.stageAt) / 1000;
  const speed = secs > 2 ? (p.done - d.stageFrom) / secs : 0;
  const what = p.name ? ` · ${p.name.split("/").pop()}` : "";
  $("dStats").textContent = `${size(p.done)} of ${size(p.total)}` + (speed > 0 ? ` · ${duration((p.total - p.done) / speed)} left in this step` : "") + what;
});

listen("dump://done", async ({ payload: o }) => {
  const d = state.dump;
  dumpEnded();
  if (!d) return;
  const files = o.mode === "pack" ? `exefs/ and romfs.bin${o.parts > 1 ? ` in ${o.parts} parts` : ""}` : `exefs/ and romfs/ (${o.files.toLocaleString()} files)`;
  let msg = `Done. “${lastSegment(o.game_dir)}” is on the card: ${files}` + (o.verified ? ", every byte read back and matching." : ".");
  if (o.reused_image) msg += " The romfs.bin packed last time was used again.";
  if (o.kept_image) msg += ` The packed romfs.bin is kept at ${o.kept_image}.`;
  if (o.archive?.state === "failed") msg += ` ${o.archive.message}`;
  // its cover, for nx2-flow's shelf
  try {
    const c = await invoke("cover_target", { dest: state.dest.path, titleId: d.info.base });
    if (c.nx2flow && !c.existing) {
      let url = null;
      const typed = lastSegment(o.game_dir).replace(/\s*\[[0-9A-Fa-f]{16}\]\s*$/, "").trim();
      try { const art = await invoke("find_art", { name: d.name || typed || d.info.folder_name }); url = (art.choices || []).find((a) => a.kind === "front")?.url || null; } catch (e) {}
      url = url || d.iconUrl;
      if (url) { await invoke("save_cover", { dest: state.dest.path, titleId: d.info.base, url, kind: "front" }); msg += " Its cover was added to nx2-flow."; }
      else msg += " No cover was found under that name: try the card's cover list in step 3, where you can type its name.";
    } else if (c.existing) msg += " nx2-flow already had its cover.";
  } catch (e) { msg += ` The cover wasn't added: ${e}`; }
  d.result = msg; d.resultTone = "ok";
  renderDump();
  toast(`${lastSegment(o.game_dir)} is on the card.`);
  refreshDrives(false);
});

listen("dump://failed", ({ payload: f }) => {
  const d = state.dump;
  dumpEnded();
  if (!d) return;
  d.result = f.state === "cancelled" ? "Stopped. What's already on the card is checked and kept when you write it again." : f.message;
  d.resultTone = f.state === "cancelled" ? "" : "bad";
  renderDump();
});

/* ---------- the queue: several files, done one after another ---------- */
const KIND_ORDER = { base: 0, update: 1, dlc: 2 };
const isNsp = (name) => /\.(nsp|nsz)$/i.test(name);

/** Add files to the queue (a game, its update, its DLC…). The first becomes the one shown. */
async function addFiles(paths) {
  // archives are listed and unpacked first; their game files join the queue afterwards
  const plain = [];
  for (const path of paths) {
    let dumped = false;
    try { dumped = await invoke("is_dump", { path }); } catch (e) {}
    if (dumped) { showDump(path); continue; }
    let arc = false;
    try { arc = await invoke("is_archive", { path }); } catch (e) {}
    if (arc) state.arcs.push(path); else plain.push(path);
  }
  if (state.arcs.length && plain.length < paths.length) setMode("archive");
  else if (plain.length && state.mode !== "split" && state.mode !== "archive") setMode("split");
  if (plain.length < paths.length) nextArchive();
  paths = plain;
  if (!paths.length) return;
  for (const path of paths) {
    if (state.queue.some((q) => q.path === path)) continue;
    let info;
    try { info = await invoke("inspect_file", { path }); } catch (e) { toast(String(e), true); continue; }
    if (info.already_split) {
      if (paths.length === 1 && !state.queue.length) { renderQueue(); return setFile(path); }
      toast(`${info.name} is already split, so it was left out.`, true);
      continue;
    }
    const item = { path, info, title: null, name: null, status: "waiting", msg: "", ub: null };
    state.queue.push(item);
    invoke("identify_game", { path }).then((g) => {
      item.title = g.title || null;
      item.name = g.name || nameFromFile(info.name);
      sortQueue(); renderQueue(); refreshQueueBases();
    }).catch(() => {});
  }
  if (state.queue.length && !state.queue.some((q) => q.path === state.file?.path)) await setFile(state.queue[0].path);
  renderQueue(); update();
}

/** A game before its update, its update before its DLC. */
function sortQueue() {
  const key = (q) => (q.title?.base || q.info.name.toLowerCase());
  state.queue.sort((a, b) => key(a) < key(b) ? -1 : key(a) > key(b) ? 1
    : (KIND_ORDER[a.title?.kind] ?? 0) - (KIND_ORDER[b.title?.kind] ?? 0));
}

/** The game's NSP waiting in the queue, for an update. */
function baseInQueue(base) {
  return state.queue.find((q) => q.title?.base === base && q.title.kind === "base" && isNsp(q.info.name) && q.status !== "failed" && q.status !== "skipped");
}

/** For every update in the queue: is its game's NSP on the card already? */
async function refreshQueueBases() {
  const d = state.dest;
  if (!d || !state.cover?.nx2flow) return;
  for (const q of state.queue) {
    if (q.title?.kind !== "update" || q.ub?.dest === d.path) continue;
    try { q.ub = { ...(await invoke("update_base", { dest: d.path, base: q.title.base })), dest: d.path }; } catch (e) {}
  }
  renderQueue();
}

/** What a queued file's row says: its result, or what will happen to it. */
function queueNote(q) {
  if (q.status === "done") return { tone: "ok", text: q.msg || "Done" };
  if (q.status === "failed" || q.status === "skipped") return { tone: "bad", text: q.msg };
  if (q.status === "running") return { tone: "", text: q.info.needs_split ? "Splitting" : "Copying" };
  const n = state.cover?.nx2flow, kind = q.title?.kind;
  if (n && kind === "dlc") return { tone: "bad", text: "DLC alone: nx2-flow can't use it, so it's skipped" };
  if (n && kind === "update") {
    if (q.ub?.dest === state.dest?.path && q.ub.nsp) return { tone: "ok", text: `Goes with ${q.ub.nsp}` };
    if (baseInQueue(q.title.base)) return { tone: "ok", text: "Goes with its game's NSP, done first" };
    if (q.ub?.dest === state.dest?.path) return { tone: "warn", text: q.ub.other ? "Its game is a .nup or folder: won't be used" : "Its game's NSP isn't on the card" };
  }
  return { tone: "warn", text: q.info.needs_split ? `Waiting · ${q.info.parts} parts` : "Waiting · one piece" };
}

function renderQueue() {
  const q = state.queue, box = $("queue");
  $("addLine").hidden = !((state.file && !state.file.already_split) || state.arc) || state.running;
  box.hidden = q.length < 2;
  if (box.hidden) return;
  const left = q.filter((x) => x.status !== "done").length;
  $("qTitle").textContent = `${q.length} files, done one after another` + (left < q.length ? ` · ${q.length - left} done` : "");
  $("qList").innerHTML = q.map((it, i) => {
    const kind = it.title?.kind, st = queueNote(it);
    return `<li class="qitem ${it.path === state.file?.path ? "cur" : ""} ${it.status}">
      <button class="qpick press" data-i="${i}" ${state.running ? "disabled" : ""} title="${esc(it.path)}">
        <span class="qname"><b>${esc(it.name || it.info.name)}</b>
          <span class="facts-inline">${kind ? `<span class="pill kind ${kind}">${KIND[kind]}</span>` : ""}<span>${size(it.info.size)}</span></span></span>
        <span class="qstate ${st.tone}">${esc(st.text)}</span>
      </button>
      <button class="iconbtn press small qdel" data-del="${i}" aria-label="Take it out of the queue" ${state.running ? "disabled" : ""}>${icon("x")}</button>
    </li>`;
  }).join("");
}

/** Resolve the queue's wait for the file being done (called by done / error / cancelled). */
function settle(r) {
  const w = state.waiter;
  state.waiter = null;
  if (w) return w(r);
  // a file of the queue done by itself, with the main button: its row says how it went too
  const q = state.queue.find((x) => x.path === state.file?.path);
  if (q) { q.status = r.status; q.msg = r.msg; renderQueue(); update(); }
  tidyUnpacked();
}

/* ---------- archives: list, unpack beside them, then into the queue ---------- */

/** Show the next archive waiting, if none is being looked at. */
async function nextArchive() {
  if (state.arc || state.unpacking) return;
  const path = state.arcs.shift();
  if (!path) { $("arcBox").hidden = true; showDropIfEmpty(); return; }
  state.arc = { path, info: null, error: null, pw: null, needPw: false };
  $("arcPw").value = "";
  $("arcKeep").checked = store.get("arcKeep") === "1";
  $("drop").hidden = true; $("altPick").hidden = true;
  $("arcBox").hidden = false;
  $("arcName").textContent = lastSegment(path);
  $("arcFacts").innerHTML = "<span>Reading it…</span>";
  $("arcPath").textContent = path;
  $("arcList").innerHTML = ""; $("arcNote").hidden = true; $("arcProg").hidden = true;
  $("arcGo").disabled = true;
  await listArchive();
}

async function listArchive() {
  const a = state.arc;
  if (!a) return;
  const r = await invoke("list_archive", { path: a.path, password: a.pw, into: store.get("arcInto") || null });
  if (state.arc !== a) return;
  a.info = null; a.error = null;
  if (r.state === "ok") {
    a.info = r;
    // the same archive again (another of its parts was chosen too): once is enough
    if (state.unpacked.some((u) => u.from === r.path) || state.arcs.some((p) => p === r.path)) {
      state.arc = null; return nextArchive();
    }
    state.arcs = state.arcs.filter((p) => !(r.parts > 1 && sameArchive(p, r.path)));
  } else if (r.state === "need_password" || r.state === "bad_password") {
    a.needPw = true;
    a.error = r.state === "bad_password" ? "That password isn't the right one." : "This archive is locked with a password, even its list of files.";
  } else {
    a.error = r.message;
  }
  renderArchive();
}

/** "Game.part2.rar" and "Game.part1.rar" are one archive. */
function sameArchive(a, b) {
  const stem = (p) => lastSegment(p).toLowerCase().replace(/\.part\d+\.rar$|\.r\d\d$|\.rar$|\.(7z|zip)\.\d{3}$/, "");
  return stem(a) === stem(b) && normalise(a).slice(0, -lastSegment(a).length) === normalise(b).slice(0, -lastSegment(b).length);
}

function renderArchive() {
  const a = state.arc;
  if (!a) return;
  $("addLine").hidden = state.running;
  const i = a.info;
  $("arcPwRow").hidden = !a.needPw;
  const into = store.get("arcInto");
  $("arcInto").textContent = into || (i ? i.out_dir.slice(0, -lastSegment(i.out_dir).length).replace(/[\\/]$/, "") : "") || "next to the archive";
  $("arcIntoReset").hidden = !into;
  $("arcIntoPick").disabled = state.unpacking;
  $("arcKeepText").textContent = $("arcKeep").checked
    ? `They stay in “${i ? lastSegment(i.out_dir) : "a folder named after the archive"}” there, so you can use them again.`
    : "Otherwise Bunkatsu deletes them once they're safely on the card. The archive itself is never touched.";
  if (i) {
    const games = i.entries.filter((e) => e.game);
    $("arcName").textContent = lastSegment(i.path);
    $("arcFacts").innerHTML = [i.kind.toUpperCase() + (i.parts > 1 ? ` in ${i.parts} parts` : ""),
      `${games.length} game file${games.length === 1 ? "" : "s"}`, size(i.game_bytes)].map((t) => `<span>${esc(t)}</span>`).join("");
    const kindOf = (n) => { const m = /\[(0[0-9a-f]{15})\]/i.exec(n); if (!m) return null; const end = m[1].slice(-3).toLowerCase(); return end === "000" ? "base" : end === "800" ? "update" : "dlc"; };
    $("arcList").innerHTML = i.entries.map((e) => e.game
      ? `<li class="game"><span><b>${esc(e.name.split(/[\\/]/).pop())}</b>${kindOf(e.name) ? `<span class="pill kind ${kindOf(e.name)}">${KIND[kindOf(e.name)]}</span>` : ""}</span><span class="sz">${size(e.size)}</span></li>`
      : `<li class="rest"><span>${esc(e.name)}</span><span class="sz">stays in the archive</span></li>`).join("");
  }
  let warn = a.error, tone = "bad";
  if (!warn && i) {
    if (!i.game_bytes) warn = "There's no game file (.nsp, .xci, .nsz, .xcz, .nup) in this archive.";
    else if (i.free != null && i.free < i.game_bytes) warn = `Not enough space to unpack it there: it needs ${size(i.game_bytes)}, there are ${size(i.free)} free.`;
    else { tone = "ok"; warn = `Unpacks ${size(i.game_bytes)} into its own folder, “${lastSegment(i.out_dir)}”${i.out_exists ? " (the one from last time)" : ""}. Then the files join the queue.`; }
  }
  $("arcNote").hidden = !warn;
  $("arcNote").className = `warn ${tone}`;
  $("arcNote").innerHTML = warn ? `${icon(tone === "ok" ? "check" : "alert")}<span>${esc(warn)}</span>` : "";
  const blocked = !i ? !a.needPw : tone !== "ok";
  $("arcGo").disabled = blocked || state.running || state.unpacking || state.dumping || (a.needPw && !$("arcPw").value);
  $("arcWhy").textContent = state.running ? "After the file being written now." : state.arcs.length ? `${state.arcs.length} more archive${state.arcs.length === 1 ? "" : "s"} after this one.` : "";
  $("arcGo").querySelector("span").textContent = !i && a.needPw ? "Open it" : "Unpack";
}

async function unpackArchive() {
  const a = state.arc;
  if (!a || state.unpacking) return;
  if (a.needPw) a.pw = $("arcPw").value || null;
  if (!a.info) return listArchive();
  store.set("arcKeep", $("arcKeep").checked ? "1" : "0");
  a.keep = $("arcKeep").checked;
  state.unpacking = true; a.startedAt = performance.now();
  $("arcProg").hidden = false; $("arcGo").disabled = true; $("arcDrop").disabled = true;
  $("arcFill").style.width = "0%"; $("arcPct").textContent = "0%"; $("arcStats").textContent = "Starting…";
  $("arcStage").textContent = "Unpacking";
  try { await invoke("start_unpack", { path: a.info.path, password: a.pw, into: store.get("arcInto") || null }); }
  catch (e) { unpackEnded(); a.error = String(e); renderArchive(); }
}

function unpackEnded() {
  state.unpacking = false;
  $("arcProg").hidden = true; $("arcDrop").disabled = false;
  update();
}

listen("unpack://progress", ({ payload: p }) => {
  const a = state.arc;
  const pct = p.total ? Math.floor((p.done / p.total) * 100) : 0;
  $("arcFill").style.width = pct + "%"; $("arcPct").textContent = pct + "%";
  const secs = a ? (performance.now() - a.startedAt) / 1000 : 0;
  const speed = secs > 1 ? p.done / secs : 0;
  $("arcStage").textContent = `Unpacking ${p.name.split(/[\\/]/).pop()}`;
  $("arcStats").textContent = `${size(p.done)} of ${size(p.total)}` + (speed ? ` · ${size(speed)}/s · ${duration((p.total - p.done) / speed)} left` : "");
});
listen("unpack://done", async ({ payload: r }) => {
  const a = state.arc;
  unpackEnded();
  state.unpacked.push({ dir: r.dir, files: r.files, keep: !!a?.keep, from: a?.info?.path });
  state.arc = null;
  $("arcBox").hidden = true;
  toast(`Unpacked ${r.files.length} file${r.files.length === 1 ? "" : "s"}.`);
  await addFiles(r.files);
  nextArchive();
});
listen("unpack://failed", ({ payload: f }) => {
  const a = state.arc;
  unpackEnded();
  if (!a) return;
  if (f.state === "need_password" || f.state === "bad_password") {
    a.needPw = true;
    a.error = f.state === "bad_password" ? "That password isn't the right one." : "The files in this archive are locked with a password.";
    setTimeout(() => $("arcPw").focus(), 0);
  } else if (f.state === "cancelled") {
    a.error = "Stopped. What had been unpacked was deleted.";
  } else {
    a.error = f.message;
  }
  renderArchive();
  if (a.error && f.state === "cancelled") { $("arcNote").className = "warn"; }
});

/** Delete an archive's unpacked copies once every one of its files is on the card. */
async function tidyUnpacked() {
  for (const u of [...state.unpacked]) {
    if (u.keep) continue;
    const mine = state.queue.filter((q) => u.files.includes(q.path));
    if (!mine.length || mine.some((q) => q.status === "waiting" || q.status === "running" || q.status === "failed")) continue;
    if (state.running) continue;
    try {
      await invoke("remove_unpacked", { dir: u.dir });
      state.unpacked = state.unpacked.filter((x) => x !== u);
      toast(`Deleted the unpacked copies of ${lastSegment(u.from || u.dir)}. The archive is still there.`);
    } catch (e) { toast(String(e), true); }
  }
}

function showDropIfEmpty() {
  if (state.file || state.arc || state.dump) return;
  $("drop").hidden = false; $("altPick").hidden = false;
}

/** Do every file in the queue, one after another, each as if it had been chosen alone. */
async function goAll() {
  if (state.running || state.queueRun) return;
  state.queueRun = true; state.stopQueue = false;
  for (const q of state.queue) if (q.status !== "done") { q.status = "waiting"; q.msg = ""; }
  let done = 0, bad = 0;
  for (const q of state.queue) {
    if (state.stopQueue) break;
    if (q.status === "done") continue;
    await setFile(q.path, true);
    await artSettled();
    drawCover();
    await checkUpdateBase();
    const p = problems();
    if (p.block) { q.status = "skipped"; q.msg = p.block; bad++; renderQueue(); continue; }
    q.status = "running"; renderQueue();
    const r = await new Promise((res) => { state.waiter = res; go(); });
    q.status = r.status; q.msg = r.msg;
    r.status === "done" ? done++ : bad++;
    renderQueue();
    await tidyUnpacked();
  }
  state.queueRun = false;
  renderQueue(); update();
  await tidyUnpacked();
  toast(state.stopQueue ? `Stopped. ${done} done before that.` : `Queue finished: ${done} done${bad ? `, ${bad} not` : ""}.`, bad > 0 || state.stopQueue);
}

async function setFile(path, waitForGame) {
  try {
    const info = await invoke("inspect_file", { path });
    state.file = info;
    if (info.dir) store.set("srcDir", info.dir);
    $("drop").hidden = true;
    $("altPick").hidden = true;
    $("srcCard").hidden = false;
    $("srcName").textContent = info.name;
    $("srcFacts").innerHTML = `<span>${size(info.size)}</span>` +
      (info.already_split ? `<span class="pill">already split · ${info.parts} parts</span>`
        : info.needs_split ? `<span class="pill fat">${info.parts} parts</span>` : `<span class="pill">fits in one piece</span>`);
    $("srcPath").textContent = info.path;
    const note = $("srcNote");
    if (info.already_split) {
      note.hidden = false;
      note.textContent = "This game is already split, so there's nothing to cut. You can still save its cover in step 3.";
    } else if (!info.needs_split) {
      note.hidden = false;
      note.textContent = "This file is under 4 GB, so it goes on the card as it is, in one piece. Bunkatsu copies it and checks the copy.";
    } else {
      note.hidden = true;
    }
    resetResult();
    update();
    renderQueue();
    const id = identifyGame(info.path);
    if (waitForGame) await id;
  } catch (e) {
    toast(String(e), true);
  }
}

/* ---------- which game it is (titledb) ---------- */
let lookupToken = 0;
const KIND = { base: "Base game", update: "Update", dlc: "DLC" };

// "Kirby Air Riders [040077201BE50000][v1.3.3].nup" -> "Kirby Air Riders"
function nameFromFile(file) {
  const n = file.replace(/\.[^.]+$/, "").split(/[\[(]/)[0].replace(/[_.]+/g, " ").replace(/\s+/g, " ").trim();
  return n.length >= 2 ? n : null;
}

async function identifyGame(path) {
  const token = ++lookupToken;
  state.game = null; state.gameName = null;
  state.art = null; state.artFor = null; state.pick = null; artToken++;
  const box = $("gameId");
  box.hidden = false;
  box.classList.add("loading");
  $("gIconBox").classList.add("empty");
  $("gIconBox").classList.remove("plain", "tall");
  $("gIcon").removeAttribute("src");
  $("gName").textContent = "Looking up the game…";
  $("gFacts").textContent = "";
  renderCover();
  let g;
  try { g = await invoke("identify_game", { path }); } catch (e) { g = { title: null, note: String(e) }; }
  if (token !== lookupToken) return; // another file was chosen meanwhile
  state.game = g;
  box.classList.remove("loading");
  const t = g.title;
  if (!t) {
    $("gName").textContent = "Unknown game";
    $("gFacts").textContent = g.note || "";
  } else {
    // not in titledb (new games often aren't yet): the file name usually says what it is
    const guess = g.name ? null : nameFromFile(state.file?.name || "");
    state.gameName = g.name || guess || null;
    $("gName").textContent = state.gameName || "Unknown game";
    $("gFacts").innerHTML = `<code class="code">${esc(t.id)}</code><span class="pill kind ${t.kind}">${KIND[t.kind]}</span>` +
      (g.publisher ? `<span>${esc(g.publisher)}</span>` : "") +
      (!g.name ? `<span>${guess ? "name from the file; " : ""}not in the game list yet</span>` : "");
  }
  showGamePicture();
  await refreshCover();
  ensureArt();
  refreshListLine();
}

/** Look for box art once per game, as soon as it's known, wherever the parts will go. */
function ensureArt() {
  const t = state.game?.title;
  if (t && state.gameName && state.artFor !== t.base) state.artWait = findArt(t.base, state.gameName);
}

/** Wait for this file's box-art lookup (the queue must not start writing before the cover is picked). */
async function artSettled(maxMs = 30000) {
  const t0 = performance.now();
  while (state.art?.loading && performance.now() - t0 < maxMs) {
    await Promise.race([state.artWait, new Promise((r) => setTimeout(r, 250))]);
  }
}

listen("titledb://progress", (e) => {
  const [done, total] = e.payload;
  if ($("gameId").classList.contains("loading"))
    $("gName").textContent = `Getting the game list, just this once: ${size(done)}${total ? " of " + size(total) : ""}`;
  $("listLine").textContent = `Downloading: ${size(done)}${total ? " of " + size(total) : ""}`;
});
listen("titledb://ready", () => refreshListLine());

/* ---------- nx2-flow cover ---------- */
const SOURCE = { eshop: "eShop icon", igdb: "IGDB", sgdb: "SteamGridDB", screenscraper: "ScreenScraper" };
let artToken = 0;

async function refreshCover() {
  state.cover = null;
  // asked even before the game is known: whether the card has nx2-flow matters on its own
  const t = state.game?.title;
  if (state.dest) {
    try { state.cover = await invoke("cover_target", { dest: state.dest.path, titleId: t ? t.base : null }); } catch (e) {}
  }
  renderCover();
  renderQueue();
  refreshQueueBases();
}

async function findArt(base, name) {
  const token = ++artToken;
  state.artFor = base;
  state.art = { loading: true, choices: [], problems: [] };
  renderCover();
  let r;
  try { r = await invoke("find_art", { name }); } catch (e) { r = { choices: [], problems: [String(e)], any_source: true }; }
  if (token !== artToken) return;
  state.art = r;
  state.pick = null; // choose the default again
  renderCover();
  showGamePicture();
}

/** The game card shows the best box art found, else the eShop icon, else a plain tile. */
function showGamePicture() {
  const g = state.game, boxEl = $("gIconBox"), img = $("gIcon");
  if (!g) return;
  const art = (state.art?.choices || []).find((a) => a.kind === "front" && a.preview);
  const src = art ? art.preview : g.icon;
  boxEl.classList.toggle("tall", !!art);
  boxEl.classList.remove("empty");
  boxEl.classList.toggle("plain", !src);
  if (src) img.src = src; else img.removeAttribute("src");
  boxEl.title = art ? `Box art from ${SOURCE[art.source]}` : g.icon ? "eShop icon" : "";
}

function renderCover() {
  drawCover();
  if (!state.running) update(); // whether the card has nx2-flow changes which warnings apply
}

/** The fronts to choose from: real box art first, the eShop icon last. */
function coverOptions() {
  const g = state.game, opts = [];
  for (const a of state.art?.choices || []) if (a.kind === "front") opts.push(a);
  if (g?.icon_url) opts.push({ source: "eshop", kind: "front", url: g.icon_url, preview: g.icon, title: state.gameName || "" });
  return opts;
}

function drawCover() {
  const boxEl = $("coverBox"), row = $("coverRow"), c = state.cover, g = state.game;
  $("stepCard").hidden = !c?.nx2flow && state.mode !== "covers";
  if (state.mode === "covers" && c?.nx2flow && !state.cardGames) scanCard();
  const canSave = () => !c?.existing && !$("addCover").disabled && $("addCover").checked && !!state.pick;
  if (!c?.root || !g?.title || !state.file) { boxEl.hidden = true; $("saveOnly").hidden = true; return; }
  const onCard = !!c.nx2flow;
  const where = onCard ? `covers/${g.title.base}` : `${lastSegment(c.root)}/covers/${g.title.base}`;
  boxEl.hidden = false;
  const add = $("addCover"), pick = $("artPick"), art = state.art;
  const opts = coverOptions();
  const wrap = (art?.choices || []).find((a) => a.kind === "wrap");
  const info = !!c.existing || (!opts.length && !art?.loading);
  row.classList.toggle("info", info); // a message, not a choice
  $("wrapRow").hidden = true;
  pick.innerHTML = "";
  let note = "";
  if (c.existing) {
    add.checked = false; add.disabled = true;
    $("coverTitle").textContent = onCard ? "nx2-flow already has a cover for this game" : "There's already a cover for this game here";
    $("coverText").textContent = `${lastSegment(c.existing)} stays as it is.`;
  } else if (!opts.length && !art?.loading) {
    add.checked = false; add.disabled = true;
    $("coverTitle").textContent = "No cover found for this game";
    $("coverText").textContent = `You can add your own: put a picture on the card as /nx2-flow/covers/${g.title.base}.jpg.`;
    note = art && !art.any_source ? "Tip: add an IGDB or SteamGridDB key in Settings to look for box art." : "";
  } else {
    add.disabled = state.running;
    add.checked = store.get("cover") !== "0";
    $("coverTitle").textContent = onCard ? "Add its cover to nx2-flow" : "Save its cover here, for nx2-flow";
    if (state.pick == null || !opts.some((o) => o.url === state.pick)) state.pick = opts[0]?.url || null;
    const chosen = opts.find((o) => o.url === state.pick);
    const what = chosen ? (chosen.source === "eshop" ? "eShop icon" : "box art from " + SOURCE[chosen.source]) : "";
    $("coverText").textContent = !chosen ? ""
      : onCard ? `Saves the ${what} as ${where} on the card.`
      : `This folder isn't on a card with nx2-flow, so the ${what} is saved as ${where}. Copy that covers folder into /nx2-flow/ on the card later.`;
    pick.innerHTML = opts.map((o, i) => `
      <label class="art${o.source === "eshop" ? " square" : ""}" title="${esc(o.title)}">
        <input type="radio" name="art" value="${i}"${o.url === state.pick ? " checked" : ""}${state.running ? " disabled" : ""}>
        <span class="pic"><img alt="" src="${esc(o.preview || "")}"></span>
        <span class="src">${esc(SOURCE[o.source])}</span>
      </label>`).join("") + (art?.loading ? `<span class="art ghost"><span class="pic"></span><span class="src">Looking…</span></span>` : "");
    pick.querySelectorAll("input[name=art]").forEach((r) =>
      r.addEventListener("change", () => { state.pick = opts[+r.value].url; drawCover(); }));
    if (wrap) {
      $("wrapRow").hidden = false;
      $("addWrap").disabled = state.running;
    }
    if (art?.loading) note = "Looking for box art…";
    else if (art && !art.any_source) note = "Only the eShop icon so far. Add an IGDB, SteamGridDB or ScreenScraper key in Settings for real box art.";
  }
  if (art?.problems?.length) note = (note ? note + " " : "") + art.problems.join(" · ");
  $("artNote").textContent = note;
  boxEl.classList.toggle("off", !add.checked && !add.disabled);
  $("saveOnly").hidden = state.running || !canSave() || !$("result").hidden;
  $("saveOnly").querySelector("span").textContent = state.file.already_split ? "Save cover" : "Save cover only";
}

/** Save the chosen cover (and the full wrap, when there is one). Returns checklist lines. */
async function saveCovers() {
  const g = state.game, out = [];
  const save = async (url, kind, what) => {
    try { out.push(["ok", "check", `${what} saved: ${await invoke("save_cover", { dest: state.dest.path, titleId: g.title.base, url, kind })}`]); }
    catch (e) { out.push(["no", "alert", `The ${what.toLowerCase()} wasn't saved: ${e}`]); }
  };
  await save(state.pick, "front", "Cover");
  const wrap = (state.art?.choices || []).find((a) => a.kind === "wrap");
  if (wrap && !$("wrapRow").hidden && $("addWrap").checked) await save(wrap.url, "wrap", "Full box wrap");
  return out;
}

/* ---------- step 2: the destination ---------- */
async function chooseDest() {
  const picked = await T.dialog.open({
    title: "Choose where the parts go",
    directory: true,
    multiple: false,
    defaultPath: state.dest?.path || store.get("dest") || undefined,
  });
  if (picked) await setDest(picked);
}

async function setDest(path, quiet) {
  try {
    const info = await invoke("dest_info", { path });
    if (state.dest?.path !== info.path) { state.cardGames = null; state.cardToken = (state.cardToken || 0) + 1; $("cardList").innerHTML = ""; $("cardWhy").textContent = ""; $("cardSaveLine").hidden = true; }
    state.dest = info;
    store.set("dest", info.path);
    renderDest();
    renderDrives();
    update();
    refreshCover();
  } catch (e) {
    if (!quiet) toast(String(e), true);
  }
}

function driveIcon(d) {
  if (!d) return "folder";
  if (d.fat || d.fs === "exFAT") return d.removable ? "sd" : "sd";
  return d.removable ? "usb" : "hdd";
}

function renderDest() {
  const d = state.dest;
  if (!d) return;
  const drv = d.drive;
  const isRoot = drv && normalise(drv.mount) === normalise(d.path);
  $("destName").textContent = isRoot ? drv.label : lastSegment(d.path);
  $("destIco").innerHTML = icon(isRoot ? driveIcon(drv) : "folder");
  $("destFacts").innerHTML = drv
    ? `<span class="pill ${drv.fat ? "fat" : "other"}">${esc(drv.fs || "unknown")}</span><span>${size(drv.free)} free</span>` +
      (!isRoot ? `<span>on ${esc(drv.label)}</span>` : "")
    : "";
  $("destPath").textContent = d.path;
}

function normalise(p) { return String(p).replace(/[\\/]+$/, "").toLowerCase(); }
function lastSegment(p) { const s = String(p).replace(/[\\/]+$/, "").split(/[\\/]/); return s[s.length - 1] || p; }

let drivesBusy = false;
async function refreshDrives(announce) {
  // a slow disk must not pile up a new look every 3 seconds behind the one still waiting
  if (drivesBusy) return;
  drivesBusy = true;
  try { await refreshDrivesNow(announce); } finally { drivesBusy = false; }
}

async function refreshDrivesNow(announce) {
  const before = new Set(state.drives.map((d) => d.mount));
  try {
    state.drives = await invoke("list_drives");
  } catch (e) {
    state.drives = [];
  }
  renderDrives();
  const fresh = state.drives.filter((d) => !before.has(d.mount));
  if (announce && fresh.length) {
    toast(`Found ${fresh[0].label}`);
    // A card appeared and nothing is chosen yet: it is almost certainly where they want it.
    if (!state.dest && !state.running) setDest(fresh[0].mount, true);
  }
  // keep free space on the chosen destination current
  if (state.dest && !state.running) {
    try { state.dest = await invoke("dest_info", { path: state.dest.path }); renderDest(); update(); }
    catch (e) { state.dest = null; resetDestCard(); update(); }
  }
}

function resetDestCard() {
  $("destName").textContent = "No folder chosen yet";
  $("destFacts").textContent = "Pick your SD card below, or any folder.";
  $("destPath").textContent = "";
  $("destIco").innerHTML = icon("folder");
}

function renderDrives() {
  const box = $("drives");
  if (!state.drives.length) {
    box.innerHTML = `<p class="nodrives">No SD card or USB drive found. Plug one in (Bunkatsu keeps looking), or choose any folder above.</p>`;
    return;
  }
  const cur = state.dest ? normalise(state.dest.path) : null;
  box.innerHTML = state.drives.map((d, i) => `
    <button class="drive press" role="listitem" data-i="${i}" aria-pressed="${cur === normalise(d.mount)}">
      <span class="pico ${d.fat ? "t1" : "t6"}">${icon(driveIcon(d))}</span>
      <span class="dm"><b>${esc(d.label)}</b>
        <span><span class="pill ${d.fat ? "fat" : "other"}">${esc(d.fs)}</span>${size(d.free)} free of ${size(d.total)}</span></span>
    </button>`).join("");
}

/* ---------- step 3: plan, checks, go ---------- */
function problems() {
  const f = state.file, d = state.dest;
  if (!f) return { block: "Choose a file first." };
  if (f.already_split) return { block: "Already split. Nothing to cut." };
  const whole = !f.needs_split; // fits in one piece: copied as it is
  if (!d) return { block: whole ? "Choose where it goes." : "Choose where the parts go." };
  const warns = [];
  const out = join(d.path, f.name);
  const ex = state.existing?.key === f.path + "\n" + d.path ? state.existing : null;
  if (ex?.exists && !ex.resumable)
    return { block: "Pick a different folder.", warns: [["bad", `There's already something called “${f.name}” there that isn't a copy of this file. Move it away or pick another folder.`]] };
  if (ex?.exists) {
    const all = ex.complete === ex.parts;
    warns.push(["", whole
      ? (all ? `This file is already here. “Check it” reads it back and copies it again only if it doesn't match the original.`
             : `An unfinished copy of this file is here. Bunkatsu copies it again, whole.`)
      : all
      ? `This file is already here, split. “Check it” reads every part back and rewrites any that don't match the original.`
      : `An unfinished copy is already here: ${ex.complete} of ${ex.parts} parts${ex.checked ? `, ${ex.checked} of them already checked` : ""}. Bunkatsu checks what's there and writes only what's missing or wrong.`]);
  }
  if (d.drive) {
    if (!ex?.exists && d.drive.free < f.size)
      return { block: "Not enough space there.", warns: [["bad", `${d.drive.label} has ${size(d.drive.free)} free and this needs ${size(f.size)}. Free some space or pick another drive.`]] };
    if (!whole && !d.drive.fat && !(state.cover?.nx2flow && d.drive.fs !== "exFAT"))
      warns.push(["", d.drive.fs === "exFAT"
        ? "This drive is exFAT. exFAT takes big files as they are, so splitting is only needed for FAT32. You can still split if you want."
        : `This drive is ${d.drive.fs}, not FAT32. The archive bit can only be set on FAT32, so after you copy the folder to the SD card, set it there (Hekate: Tools → Arch bit → Fix Archive bit).`]);
  }
  const n = state.cover?.nx2flow;
  const kind = state.game?.title?.kind;
  if (n && kind === "dlc")
    return { block: "nx2-flow can't use this DLC.", warns: [["bad",
      "This is DLC on its own. nx2-flow only gives DLC to a game from inside a .nup file (started with the game loader), " +
      "and a game started through LayeredFS gets no DLC at all, so this file would only show up as a broken game. " +
      "To play with DLC, use a .nup dump that has it. (On a Switch 1 card for DBI or Tinfoil, DLC is fine.)"]] };
  const games = n ? join(n, "games") : null;
  if (n && !normalise(d.path).startsWith(normalise(games)))
    warns.push(["", kind === "update"
      ? "nx2-flow only finds an update in its games folder, beside its game's NSP."
      : `nx2-flow only looks for games in its games folder, so ${whole ? "the file" : "the parts"} won't show up on the shelf from here.`,
      { label: "Save in nx2-flow/games", go: games }]);
  if (n && kind === "update") {
    const ub = state.updBase?.key === d.path + "\n" + state.game.title.base ? state.updBase : null;
    const queued = !ub?.nsp && baseInQueue(state.game.title.base);
    if (queued && queued.path !== f.path)
      warns.push(["ok", `Goes with “${queued.info.name}”, which is in the queue and goes on the card first.`]);
    else if (ub && !ub.nsp)
      warns.push(["", ub.other
        ? `nx2-flow lays an update only over its game's NSP. This game is on the card as “${ub.other}”, which isn't an NSP, so the update won't be used. A .nup usually has its update inside already.`
        : "nx2-flow lays an update over its game's NSP when both are in its games folder. The game's NSP isn't there yet: put it there too, or the update shows up as an error on the shelf."]);
    else if (ub?.nsp)
      warns.push(["ok", `Goes with “${ub.nsp}”: nx2-flow lays it over the game when it unpacks it for LayeredFS.`]);
  }
  if (f.dir && normalise(f.dir) === normalise(d.path))
    return { block: "Pick a different folder.", warns: [["bad", whole
      ? "That's the folder the file is already in. Choose another folder, such as the SD card."
      : "The parts folder would have the same name as the file, in the same place. Choose another folder, such as the SD card."]] };
  return { block: null, warns, out, ex, whole };
}

/** Ask once per file + folder pair whether a copy (finished or not) is already there. */
async function checkExisting() {
  const f = state.file, d = state.dest;
  if (!f || f.already_split || !d) return;
  const key = f.path + "\n" + d.path;
  if (state.existing?.key === key) return;
  try {
    const ex = await invoke("existing_split", { src: f.path, dest: d.path, whole: !f.needs_split });
    if (state.file?.path + "\n" + state.dest?.path !== key) return;
    state.existing = { ...ex, key };
    update();
  } catch (e) { /* nothing to say: treat as a fresh split */ }
}

/** For an update on an nx2-flow card: is its game's NSP there to be laid over? */
async function checkUpdateBase() {
  const t = state.game?.title, d = state.dest;
  if (t?.kind !== "update" || !d || !state.cover?.nx2flow) return;
  const key = d.path + "\n" + t.base;
  if (state.updBase?.key === key) return;
  state.updBase = { key, pending: true };
  try {
    const r = await invoke("update_base", { dest: d.path, base: t.base });
    if (state.updBase?.key !== key) return;
    state.updBase = { ...r, key };
    update();
  } catch (e) { state.updBase = null; }
}

function update() {
  const p = problems();
  $("stepSrc").classList.toggle("ready", !!state.file && !state.file.already_split);
  $("stepDest").classList.toggle("ready", !!state.dest);
  $("destWarns").innerHTML = (p.warns || []).map(([k, m, act]) =>
    `<p class="warn ${k}">${icon(k === "ok" ? "check" : "alert")}<span>${esc(m)}` +
    (act ? `<br><button class="btn press small fix" data-go="${esc(act.go)}">${icon("folderopen")}<span>${esc(act.label)}</span></button>` : "") +
    `</span></p>`).join("");
  $("go").disabled = !!p.block || state.running || state.unpacking || state.dumping;
  if (state.dump && !state.dumping) renderDump();
  if (state.arc && !state.unpacking) renderArchive();
  const whole = !!state.file && !state.file.needs_split;
  $("go").querySelector("span").textContent = !p.ex?.exists ? (whole ? "Copy it" : "Split it")
    : p.ex.complete === p.ex.parts ? "Check it" : whole ? "Copy it" : "Carry on";
  checkExisting();
  checkUpdateBase();
  const many = state.queue.length >= 2;
  $("goAll").hidden = !many || state.running;
  $("goAll").disabled = !state.dest || state.running || state.unpacking || state.dumping;
  $("goAll").querySelector("span").textContent = `Do all ${state.queue.filter((q) => q.status !== "done").length}`;
  const busy = state.running || state.unpacking || state.dumping;
  $("startOver").disabled = busy;
  $("startOver").title = busy ? "Stop what's running first" : "Back to the start: choose something else to do";
  $("why").textContent = p.block || (state.unpacking ? "After the archive is unpacked." : "Ready when you are.");
  $("verifyRow").hidden = !!state.file?.already_split;
  if (state.file && !state.file.already_split) {
    $("plan").hidden = false;
    $("planPath").textContent = whole ? (p.out || state.file.name) : p.out ? join(p.out, "") : state.file.name + sep();
    // keep the filled/checked tiles while a split runs or after it has finished
    if (!state.running && !state.outDir) renderParts();
  } else {
    $("plan").hidden = true;
  }
}

function renderParts() {
  const f = state.file;
  const box = $("parts");
  const html = [];
  for (let i = 0; i < f.parts; i++) {
    const bytes = i < f.parts - 1 ? f.part_size : f.size - f.part_size * (f.parts - 1);
    const label = f.needs_split ? String(i).padStart(2, "0") : "file";
    html.push(`<div class="part t${i % 8}" id="part${i}"><b>${label}</b><span>${size(bytes)}</span></div>`);
  }
  box.innerHTML = html.join("");
}

/** One part's tile: fill = how much of the current step is done. */
function paintPart(i, { fill, full, checked, redo } = {}) {
  const el = $("part" + i);
  if (!el) return;
  if (fill !== undefined) el.style.setProperty("--fill", (fill * 100).toFixed(1) + "%");
  if (full !== undefined) el.classList.toggle("full", full);
  if (checked !== undefined) el.classList.toggle("checked", checked);
  if (redo !== undefined) el.classList.toggle("redo", redo);
}

function paintParts(stage, done) {
  const f = state.file;
  for (let i = 0; i < f.parts; i++) {
    const start = i * f.part_size;
    const len = i < f.parts - 1 ? f.part_size : f.size - start;
    const frac = Math.max(0, Math.min(1, (done - start) / len));
    const el = $("part" + i);
    if (!el) continue;
    if (stage === "split") {
      el.style.setProperty("--fill", (frac * 100).toFixed(1) + "%");
      el.classList.toggle("full", frac >= 1);
    } else {
      el.style.setProperty("--fill", "100%");
      el.classList.add("full");
      el.classList.toggle("checked", frac >= 1);
    }
  }
}

async function go() {
  const p = problems();
  if (p.block) return;
  state.running = true;
  state.startedAt = state.lastT = performance.now();
  state.lastDone = 0; state.speed = 0; state.stage = "split";
  $("pNote").hidden = true;
  $("skipCheck").hidden = !$("verify").checked; $("skipCheck").disabled = false;
  resetResult();
  renderParts();
  state.running = true;
  $("goline").hidden = true;
  $("progress").hidden = false;
  $("progress").classList.remove("verify");
  setLocked(true);
  try {
    await invoke("start_split", { src: state.file.path, dest: state.dest.path, verify: $("verify").checked, whole: !state.file.needs_split });
  } catch (e) {
    finish();
    toast(String(e), true);
    settle({ status: "failed", msg: String(e) });
  }
}

function setLocked(on) {
  for (const id of ["changeFile", "pickDest", "pickFile", "pickSplit", "refreshDrives", "verify", "scanCard", "saveCard", "addMore", "goAll"]) $(id).disabled = on;
  renderQueue();
  if (!on) renderCover(); else drawCover();
  document.querySelectorAll(".drive").forEach((b) => (b.disabled = on));
}

function onProgress({ stage, done, total, part, part_done, part_len }) {
  const now = performance.now();
  if (stage !== state.stage) {
    state.stage = stage; state.lastDone = done; state.lastT = now; state.speed = 0;
    $("progress").classList.toggle("verify", stage === "verify");
  }
  const dt = (now - state.lastT) / 1000;
  if (dt > 0.25) {
    const inst = (done - state.lastDone) / dt;
    // reading the original for parts already on the card is far faster than the card: don't count it
    if (stage !== "source") state.speed = state.speed ? state.speed * 0.7 + inst * 0.3 : inst;
    state.lastDone = done; state.lastT = now;
  }
  const pct = total ? (done / total) * 100 : 0;
  if (!state.file.needs_split)
    $("pStage").textContent = stage === "split" ? "Copying" : stage === "verify" ? "Checking the copy" : "Reading the original";
  else {
    const n = `part ${part + 1} of ${state.file.parts}`;
    $("pStage").textContent = stage === "split" ? `Writing ${n}` : stage === "verify" ? `Checking ${n}` : `Reading the original for ${n}`;
  }
  $("pPct").textContent = Math.floor(pct) + "%";
  $("pFill").style.width = pct.toFixed(2) + "%";
  const left = state.speed > 0 ? (total - done) / state.speed : NaN;
  $("pStats").textContent = `${size(Math.min(done, total))} of ${size(total)} to do` +
    (state.speed > 0 && stage !== "source" ? ` · ${size(state.speed)}/s · ${duration(left)} left` : "");
  const frac = part_len ? part_done / part_len : 1;
  if (stage === "split") paintPart(part, { fill: frac, full: frac >= 1 });
  else if (stage === "verify") paintPart(part, { fill: 1, full: true });
}

function onPart({ part, status }) {
  const name = String(part).padStart(2, "0");
  if (status === "rewriting") {
    paintPart(part, { fill: 0, full: false, checked: false, redo: true });
    note(state.file.needs_split ? `Part ${name} came back different from the original, so it's being written again.`
      : "The copy came back different from the original, so it's being written again.");
  } else {
    paintPart(part, { fill: 1, full: true, checked: status !== "written", redo: false });
    if (status === "kept") $("part" + part)?.setAttribute("title", "Already on the card, and it matches");
  }
}

function note(msg) {
  $("pNote").textContent = msg;
  $("pNote").hidden = false;
}

function finish() {
  state.running = false;
  $("progress").hidden = true;
  $("goline").hidden = false;
  setLocked(false);
  update();
}

async function onDone(o) {
  // save the cover before showing the result, so the checklist can say how it went
  const covers = [];
  const g = state.game, c = state.cover;
  // the tick is what counts: the box is greyed out while writing, which isn't "no"
  // (when there's no cover to add, drawCover unticks it as well as greying it out)
  const wantCover = o.verified !== false && !$("coverBox").hidden && $("addCover").checked && !c?.existing && coverOptions().length > 0;
  if (wantCover && state.pick) {
    $("pStage").textContent = "Adding the cover…";
    covers.push(...(await saveCovers()));
  }
  finish();
  state.outDir = o.out_dir;
  const verifiedOk = o.verified !== false;
  $("goline").hidden = true;
  $("result").hidden = false;
  const banner = $("result").querySelector(".banner");
  banner.classList.toggle("bad", !verifiedOk);
  banner.querySelector(".bico").innerHTML = icon(verifiedOk ? "check" : "alert");
  const whole = !state.file.needs_split;
  $("rTitle").textContent = !verifiedOk ? (whole ? "The copy doesn't match the original" : "The parts don't match the original")
    : whole ? (o.kept ? "Done. It was already there, and it matches." : "Done. Copied.") : `Done. ${o.parts} parts written.`;
  $("rSub").textContent = verifiedOk ? o.out_dir : "Something changed between writing and reading back. The card may be failing. Try again, or try another card.";
  const checks = [];
  if (o.verified === true) checks.push(["ok", "check", whole ? "The copy was read back from the card and matches the original (SHA-256)."
    : "Every part was read back right after writing and matches the original (SHA-256)."]);
  if (o.kept && !whole) checks.push(["ok", "check", `${o.kept} ${o.kept === 1 ? "part was" : "parts were"} already on the card and still good, so ${o.kept === 1 ? "it was" : "they were"} kept.`]);
  if (o.rewritten.length) checks.push(["no", "alert", `Part ${o.rewritten.map((i) => String(i).padStart(2, "0")).join(", ")} came back different once and was written again. It matches now, but if this keeps happening, the reader or the card is unreliable.`]);
  if (o.verified === null && o.check_stopped) checks.push(["no", "clock", "You skipped the checks part way. Every part was written; the later ones just weren't compared with the original."]);
  else if (o.verified === null) checks.push(["no", "clock", whole ? "Read-back check was off, so the copy wasn't compared with the original."
    : "Read-back check was off, so the parts weren't compared with the original."]);
  // nx2-flow reads split folders itself and doesn't use the archive bit
  const forNx2 = !!state.cover?.nx2flow;
  if (o.archive.state === "not_needed") { /* one file: nothing to say */ }
  else if (o.archive.state === "set") checks.push(["ok", "check", o.archive.message]);
  else if (forNx2) checks.push(["ok", "check", "nx2-flow reads the parts as one game; it doesn't need the archive bit."]);
  else checks.push(["no", "alert", o.archive.message]);
  checks.push(...covers);
  $("rChecks").innerHTML = checks.map(([c, i, m]) => `<li class="${c}">${icon(i)}<span>${esc(m)}</span></li>`).join("");
  $("rSha").textContent = o.sha256;
  paintParts("verify", o.verified ? o.size : 0);
  state.existing = null;
  state.updBase = null;
  for (const q of state.queue) q.ub = null;
  refreshDrives(false);
  refreshCover();
  refreshQueueBases();
  settle(verifiedOk ? { status: "done", msg: whole ? (o.kept ? "Already there, checked" : "Copied") : `${o.parts} parts written` }
    : { status: "failed", msg: "Didn't match the original" });
}

function resetResult() {
  $("result").hidden = true;
  $("goline").hidden = false;
  state.outDir = null;
}

/* ---------- wiring ---------- */
$("pickFile").addEventListener("click", () => (state.mode === "dump" ? chooseDumpFolder() : chooseFile()));
$("addMore").addEventListener("click", () => chooseFile(true));
$("arcGo").addEventListener("click", unpackArchive);
$("arcCancel").addEventListener("click", () => invoke("cancel_unpack"));
$("arcPw").addEventListener("input", () => renderArchive());
$("arcKeep").addEventListener("change", () => renderArchive());
$("arcIntoPick").addEventListener("click", async () => {
  const picked = await T.dialog.open({ title: "Unpack into which folder?", directory: true, multiple: false,
    defaultPath: store.get("arcInto") || undefined });
  if (!picked) return;
  store.set("arcInto", Array.isArray(picked) ? picked[0] : picked);
  listArchive();
});
$("arcIntoReset").addEventListener("click", () => { store.set("arcInto", ""); listArchive(); });
$("dGo").addEventListener("click", goDump);
$("dCancel").addEventListener("click", () => invoke("cancel_dump"));
$("dSkip").addEventListener("click", () => { invoke("skip_dump_check"); $("dSkip").disabled = true; });
$("dFolder").addEventListener("input", () => { if (state.dump) { state.dump.result = null; renderDump(); } });
document.querySelectorAll("input[name=dmode]").forEach((r) => r.addEventListener("change", () => { if (state.dump) { state.dump.result = null; renderDump(); } }));
$("dDrop").addEventListener("click", () => { if (state.dumping) return; state.dump = null; $("dumpBox").hidden = true; $("stepDumpGo").hidden = true; showDropIfEmpty(); renderQueue(); });
$("dIntoPick").addEventListener("click", async () => {
  const picked = await T.dialog.open({ title: "Pack romfs.bin in which folder?", directory: true, multiple: false, defaultPath: store.get("arcInto") || undefined });
  if (!picked) return;
  store.set("arcInto", Array.isArray(picked) ? picked[0] : picked);
  renderDump();
});
$("dIntoReset").addEventListener("click", () => { store.set("arcInto", ""); renderDump(); });
$("arcPw").addEventListener("keydown", (e) => { if (e.key === "Enter" && !$("arcGo").disabled) unpackArchive(); });
$("arcDrop").addEventListener("click", () => { if (state.unpacking) return; state.arc = null; $("arcBox").hidden = true; nextArchive(); });
$("goAll").addEventListener("click", goAll);
$("qList").addEventListener("click", (e) => {
  if (state.running) return;
  const del = e.target.closest("[data-del]");
  if (del) {
    const [gone] = state.queue.splice(+del.dataset.del, 1);
    if (gone?.path === state.file?.path) {
      if (state.queue.length) setFile(state.queue[0].path);
      else { state.file = null; forgetGame(); $("srcCard").hidden = true; $("drop").hidden = false; $("altPick").hidden = false; $("srcNote").hidden = true; resetResult(); }
    }
    renderQueue(); update();
    return;
  }
  const pick = e.target.closest(".qpick");
  if (pick) setFile(state.queue[+pick.dataset.i].path);
});
$("pickSplit").addEventListener("click", chooseSplitFolder);
$("saveOnly").addEventListener("click", async () => {
  const b = $("saveOnly");
  b.disabled = true;
  const lines = await saveCovers();
  b.disabled = false;
  const bad = lines.find(([k]) => k === "no");
  toast(bad ? bad[2] : lines.map(([, , m]) => m.split(":")[0]).join(" and "), !!bad);
  await refreshCover();
  if (!$("stepCard").hidden && state.cardGames) scanCard();
});
$("changeFile").addEventListener("click", () => chooseFile());
$("pickDest").addEventListener("click", chooseDest);
$("refreshDrives").addEventListener("click", () => refreshDrives(true));
$("drives").addEventListener("click", (e) => {
  const b = e.target.closest(".drive");
  if (b && !state.running) setDest(state.drives[+b.dataset.i].mount);
});
$("go").addEventListener("click", go);
$("destWarns").addEventListener("click", (e) => {
  const b = e.target.closest("[data-go]");
  if (b && !state.running) setDest(b.dataset.go);
});
$("cancel").addEventListener("click", () => {
  $("pStage").textContent = "Stopping…";
  invoke("cancel_split");
});
$("skipCheck").addEventListener("click", () => {
  $("skipCheck").disabled = true;
  note("Checks skipped: the rest is written without reading it back.");
  invoke("skip_check");
});
$("reveal").addEventListener("click", () => state.outDir && T.opener.revealItemInDir(state.outDir).catch((e) => toast(String(e), true)));
function forgetGame() {
  lookupToken++;
  state.game = null; state.cover = null; state.gameName = null;
  state.art = null; state.artFor = null; state.pick = null; artToken++;
  $("gameId").hidden = true;
  renderCover();
  if (state.dest) refreshCover(); // the card (and its whole-card covers) is still chosen
}
$("again").addEventListener("click", () => {
  state.file = null; state.queue = []; renderQueue();
  forgetGame();
  $("srcCard").hidden = true; $("drop").hidden = false; $("altPick").hidden = false; $("srcNote").hidden = true;
  resetResult(); update();
});
function clearAll(keepDest) {
  if (state.running || state.unpacking || state.dumping) return;
  state.dump = null; $("dumpBox").hidden = true; $("stepDumpGo").hidden = true;
  state.file = null; state.queue = []; renderQueue();
  state.arc = null; state.arcs = []; $("arcBox").hidden = true;
  forgetGame();
  if (!keepDest) { state.dest = null; store.set("dest", ""); }
  $("srcCard").hidden = true; $("drop").hidden = false; $("altPick").hidden = false; $("srcNote").hidden = true;
  if (!keepDest) resetDestCard();
  resetResult();
  renderDrives();
  update();
}
$("startOver").addEventListener("click", startOver);
document.querySelectorAll("[data-task]").forEach((b) => b.addEventListener("click", () => setMode(b.dataset.task)));
$("pickSplitCover").addEventListener("click", chooseSplitFolder);
$("copySha").addEventListener("click", async () => {
  try { await navigator.clipboard.writeText($("rSha").textContent); toast("Copied"); } catch (e) { toast("Couldn't copy", true); }
});
$("addCover").addEventListener("change", (e) => { store.set("cover", e.target.checked ? "1" : "0"); drawCover(); });
$("verify").checked = store.get("verify") !== "0";
$("verify").addEventListener("change", (e) => store.set("verify", e.target.checked ? "1" : "0"));

listen("split://progress", (e) => onProgress(e.payload));
listen("split://done", (e) => onDone(e.payload));
listen("split://part", (e) => onPart(e.payload));
listen("split://slow", (e) => note(`The card is being written at about ${e.payload.mbps} MB/s, which is slow. ` +
  "With a microSD Express card that usually means the reader isn't an Express reader; a USB 3 card reader or an Express reader is many times faster."));
listen("split://cancelled", (e) => {
  const ex = e.payload;
  state.stopQueue = true;
  state.existing = null; finish(); renderParts();
  settle({ status: "failed", msg: "Stopped" });
  toast(ex?.complete ? `Stopped. The ${ex.complete} finished ${ex.complete === 1 ? "part is" : "parts are"} kept, so “Carry on” picks up from there. Delete the folder if you don't want it.`
    : "Stopped. Nothing was left behind.");
});
listen("split://error", (e) => {
  state.existing = null; finish(); renderParts(); toast(String(e.payload), true);
  settle({ status: "failed", msg: String(e.payload).split(". ")[0] });
});

// drag and drop, anywhere on the window
T.webview.getCurrentWebview().onDragDropEvent((e) => {
  const p = e.payload;
  const veil = $("dropveil");
  if (state.running) return;
  if (p.type === "enter" || p.type === "over") veil.classList.add("on");
  else if (p.type === "leave") veil.classList.remove("on");
  else if (p.type === "drop") { veil.classList.remove("on"); if (p.paths?.length) addFiles(p.paths); }
});

// settings sheet + themes
document.querySelector("[data-open=settings]").addEventListener("click", () => $("settings").showModal());
document.querySelectorAll("[data-close]").forEach((b) => b.addEventListener("click", () => b.closest("dialog").close()));
$("settings").addEventListener("click", (e) => { if (e.target === e.currentTarget) e.currentTarget.close(); });
const theme = store.get("theme") || "auto";
document.querySelectorAll("input[name=theme]").forEach((r) => {
  r.checked = r.value === theme;
  r.addEventListener("change", () => { document.documentElement.setAttribute("data-theme", r.value); store.set("theme", r.value); });
});

// settings: the game list
async function refreshListLine() {
  const i = await invoke("titledb_info");
  if (i.updated) {
    const d = new Date(i.updated * 1000).toLocaleDateString(undefined, { day: "numeric", month: "short", year: "numeric" });
    $("listLine").textContent = `${i.count.toLocaleString()} games · updated ${d}`;
  }
}
$("refreshList").addEventListener("click", async () => {
  const b = $("refreshList");
  b.disabled = true;
  try { await invoke("refresh_titledb"); toast("Game list updated"); if (state.file) identifyGame(state.file.path); }
  catch (e) { toast(String(e), true); }
  b.disabled = false;
  refreshListLine();
});
refreshListLine();

/* ---------- covers for the whole card ---------- */
async function scanCard() {
  if (!state.dest) return;
  const token = (state.cardToken = (state.cardToken || 0) + 1);
  $("cardWhy").textContent = "Looking at the card…";
  $("cardSaveLine").hidden = true;
  let games;
  try { games = await invoke("scan_card", { dest: state.dest.path }); }
  catch (e) { $("cardWhy").textContent = String(e); return; }
  if (token !== state.cardToken) return;
  state.cardGames = games.map((g) => ({ ...g, opts: [], pick: 0, want: !g.cover && !!g.title, status: g.cover ? "has" : g.title ? "looking" : "unknown" }));
  const missing = state.cardGames.filter((g) => g.status === "looking").length;
  $("cardWhy").textContent = !games.length ? "No games in nx2-flow/games yet."
    : `${games.length} game${games.length === 1 ? "" : "s"} on the card, ${missing} without a cover.`;
  drawCard();
  // a few at a time, so the art sites aren't hammered
  const queue = state.cardGames.filter((g) => g.status === "looking");
  const worker = async () => {
    for (let g; (g = queue.shift()); ) {
      if (token !== state.cardToken) return;
      await lookCover(g);
      if (token === state.cardToken) drawCard();
    }
  };
  await Promise.all([worker(), worker(), worker()]);
}

/** Covers for one game on the card: by its name in the game list, else the one typed (or its file's). */
async function lookCover(g, typed) {
      g.problem = null;
      try {
        const t = await invoke("lookup_title", { id: g.title.base });
        g.name = typed || t.name || nameFromFile(g.label) || g.title.base;
        g.listed = !!t.name;
        const art = await invoke("find_art", { name: g.name });
        g.opts = (art.choices || []).filter((a) => a.kind === "front");
        if (t.icon_url) g.opts.push({ source: "eshop", kind: "front", url: t.icon_url, preview: t.icon });
        g.wrap = (art.choices || []).find((a) => a.kind === "wrap") || null;
      } catch (e) { g.problem = String(e); }
      g.status = g.opts.length ? "found" : "none";
      g.want = g.opts.length > 0;
}

function drawCard() {
  const list = state.cardGames || [];
  $("cardList").innerHTML = list.map((g, i) => {
    const o = g.opts[g.pick];
    const label = g.name || nameFromFile(g.label) || g.label;
    const status = {
      has: `<span class="pill ok">has a cover</span>`,
      looking: `<span>looking for covers…</span>`,
      found: `<span>${esc(SOURCE[o?.source] || "")}${g.opts.length > 1 ? ` · ${g.pick + 1} of ${g.opts.length}` : ""}${g.wrap ? " · plus full wrap" : ""}</span>`,
      none: `<span>no cover found${g.problem ? ": " + esc(g.problem) : ""}</span>`,
      unknown: `<span>can't tell which game this is (no title ID)</span>`,
      saved: `<span class="pill ok">cover saved</span>`,
      failed: `<span>${esc(g.problem || "not saved")}</span>`,
    }[g.status];
    return `<div class="cg${g.status === "saved" ? " done" : g.status === "failed" ? " fail" : ""}">
      <button class="cgpic${o ? "" : " empty"}" data-cycle="${i}" ${g.opts.length > 1 && g.status === "found" ? "" : "disabled"} aria-label="Other covers for ${esc(label)}">
        ${o?.preview ? `<img alt="" src="${esc(o.preview)}">` : icon(g.status === "has" || g.status === "saved" ? "check" : "package")}</button>
      <div class="cgmeta"><b>${esc(label)}</b><span>${g.title ? `<code class="code">${esc(g.title.base)}</code>` : ""}${status}</span>
        ${g.status === "none" || (g.status === "found" && !g.listed) ? `<span class="cgsearch"><input data-q="${i}" placeholder="Search by its name…" value="${esc(g.typed || "")}" spellcheck="false"><button class="btn press small" data-find="${i}"><svg class="ic"><use href="#i-search"/></svg><span>Search</span></button></span>` : ""}</div>
      ${g.status === "found" ? `<label class="tick"><input type="checkbox" data-want="${i}"${g.want ? " checked" : ""}>Save</label>` : ""}
    </div>`;
  }).join("");
  const n = list.filter((g) => g.status === "found" && g.want).length;
  $("cardSaveLine").hidden = !n;
  $("saveCardLabel").textContent = `Save ${n} cover${n === 1 ? "" : "s"}`;
}

$("scanCard").addEventListener("click", scanCard);
async function searchCardGame(i) {
  const g = state.cardGames[i], q = $("cardList").querySelector(`[data-q="${i}"]`)?.value.trim();
  if (!g || !q) return;
  g.typed = q; g.status = "looking"; drawCard();
  await lookCover(g, q);
  drawCard();
}
$("cardList").addEventListener("keydown", (e) => { const q = e.target.closest("[data-q]"); if (q && e.key === "Enter") searchCardGame(+q.dataset.q); });
$("cardList").addEventListener("click", (e) => {
  const f = e.target.closest("[data-find]");
  if (f) return searchCardGame(+f.dataset.find);
  const b = e.target.closest("[data-cycle]");
  if (b) { const g = state.cardGames[+b.dataset.cycle]; g.pick = (g.pick + 1) % g.opts.length; drawCard(); }
});
$("cardList").addEventListener("change", (e) => {
  const c = e.target.closest("[data-want]");
  if (c) { state.cardGames[+c.dataset.want].want = c.checked; drawCard(); }
});
$("saveCard").addEventListener("click", async () => {
  const todo = (state.cardGames || []).filter((g) => g.status === "found" && g.want);
  $("saveCard").disabled = true;
  let saved = 0;
  for (const g of todo) {
    try {
      await invoke("save_cover", { dest: state.dest.path, titleId: g.title.base, url: g.opts[g.pick].url, kind: "front" });
      if (g.wrap) { try { await invoke("save_cover", { dest: state.dest.path, titleId: g.title.base, url: g.wrap.url, kind: "wrap" }); } catch (e) {} }
      g.status = "saved"; saved++;
    } catch (e) { g.status = "failed"; g.problem = String(e); }
    drawCard();
  }
  $("saveCard").disabled = false;
  $("cardWhy").textContent = `Saved ${saved} cover${saved === 1 ? "" : "s"}${saved < todo.length ? `, ${todo.length - saved} failed` : ""}.`;
  refreshCover();
});

// settings: box art sources (keys stay in the app's own settings file)
const ART_FIELDS = {
  igdb: [["igdb_client_id", false], ["igdb_client_secret", true]],
  sgdb: [["sgdb_key", true]],
  screenscraper: [["ss_user", false], ["ss_password", true], ["ss_devid", false], ["ss_devpassword", true]],
};
function showArtSettings(p) {
  const on = { igdb: p.igdb, sgdb: p.sgdb, screenscraper: p.ss };
  for (const src in ART_FIELDS) {
    const st = $("st-" + src);
    st.textContent = on[src] ? "Set up" : "Not set up";
    st.classList.toggle("on", on[src]);
    for (const [id, secret] of ART_FIELDS[src]) {
      const el = $(id);
      if (secret) { el.value = ""; el.placeholder = on[src] ? "saved (hidden)" : ""; }
      else el.value = p[id] ?? el.value;
    }
  }
}
document.querySelectorAll(".artsrc").forEach((d) => {
  const src = d.dataset.src;
  const row = document.createElement("div");
  row.className = "srow";
  row.innerHTML = `<button class="btn small primary press" data-act="save">Save</button><button class="btn small press" data-act="test">Test</button>` +
    `<button class="btn small press" data-act="forget">Forget</button><span class="tres" aria-live="polite"></span>`;
  d.append(row);
  const res = row.querySelector(".tres");
  const say = (m, bad) => { res.textContent = m; res.classList.toggle("bad", !!bad); };
  row.addEventListener("click", async (e) => {
    const act = e.target.closest("button")?.dataset.act;
    if (!act) return;
    const patch = {};
    if (act === "save") {
      for (const [id, secret] of ART_FIELDS[src]) {
        const v = $(id).value.trim();
        if (!secret || v) patch[id] = v; // an empty secret box means "keep the saved one"
      }
    }
    if (act === "forget") for (const [id] of ART_FIELDS[src]) patch[id] = "";
    try {
      if (act !== "test") { showArtSettings(await invoke("save_art_settings", { patch })); say(act === "save" ? "Saved." : "Removed."); }
      else { say("Testing…"); say(await invoke("test_art", { source: src })); }
      if (act !== "test") { state.artFor = null; ensureArt(); }
    } catch (err) { say(String(err), true); }
  });
});
document.querySelectorAll(".linkbtn[data-url]").forEach((b) =>
  b.addEventListener("click", () => T.opener.openUrl(b.dataset.url).catch((e) => toast(String(e), true))));
invoke("art_settings").then(showArtSettings).catch(() => {});

// start: restore the last destination if it's still there, then keep watching for cards
(async () => {
  await refreshDrives(false);
  const last = store.get("dest");
  if (last) await setDest(last, true);
  update();
  setInterval(() => { if (!state.running && document.visibilityState === "visible") refreshDrives(true); }, 3000);
})();

setMode("home");
