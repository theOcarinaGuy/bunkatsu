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

const state = { file: null, dest: null, drives: [], running: false, outDir: null, startedAt: 0, speed: 0, lastDone: 0, lastT: 0 };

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
async function chooseFile() {
  const picked = await T.dialog.open({
    title: "Choose the file to split",
    multiple: false,
    directory: false,
    defaultPath: store.get("srcDir") || undefined,
    filters: [
      { name: "Switch files", extensions: ["nsp", "xci", "nsz", "xcz", "NSP", "XCI", "NSZ", "XCZ"] },
      { name: "All files", extensions: ["*"] },
    ],
  });
  if (picked) await setFile(picked);
}

async function setFile(path) {
  try {
    const info = await invoke("inspect_file", { path });
    state.file = info;
    if (info.dir) store.set("srcDir", info.dir);
    $("drop").hidden = true;
    $("srcCard").hidden = false;
    $("srcName").textContent = info.name;
    $("srcFacts").innerHTML = `<span>${size(info.size)}</span>` +
      (info.needs_split ? `<span class="pill fat">${info.parts} parts</span>` : `<span class="pill">fits in one piece</span>`);
    $("srcPath").textContent = info.path;
    const note = $("srcNote");
    if (!info.needs_split) {
      note.hidden = false;
      note.textContent = "This file is under 4 GB, so FAT32 takes it as it is. Copy it straight to the card; it doesn't need splitting.";
    } else {
      note.hidden = true;
    }
    resetResult();
    update();
  } catch (e) {
    toast(String(e), true);
  }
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
    state.dest = info;
    store.set("dest", info.path);
    renderDest();
    renderDrives();
    update();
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

async function refreshDrives(announce) {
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
  if (!f.needs_split) return { block: "This file doesn't need splitting." };
  if (!d) return { block: "Choose where the parts go." };
  const warns = [];
  const out = join(d.path, f.name);
  if (d.drive) {
    if (d.drive.free < f.size)
      return { block: "Not enough space there.", warns: [["bad", `${d.drive.label} has ${size(d.drive.free)} free and this needs ${size(f.size)}. Free some space or pick another drive.`]] };
    if (!d.drive.fat)
      warns.push(["", d.drive.fs === "exFAT"
        ? "This drive is exFAT. exFAT takes big files as they are, so splitting is only needed for FAT32. You can still split if you want."
        : `This drive is ${d.drive.fs}, not FAT32. The archive bit can only be set on FAT32, so after you copy the folder to the SD card, set it there (Hekate: Tools → Arch bit → Fix Archive bit).`]);
  }
  if (f.dir && normalise(f.dir) === normalise(d.path))
    return { block: "Pick a different folder.", warns: [["bad", "The parts folder would have the same name as the file, in the same place. Choose another folder, such as the SD card."]] };
  return { block: null, warns, out };
}

function update() {
  const p = problems();
  $("stepSrc").classList.toggle("ready", !!state.file?.needs_split);
  $("stepDest").classList.toggle("ready", !!state.dest);
  $("destWarns").innerHTML = (p.warns || []).map(([k, m]) =>
    `<p class="warn ${k}">${icon(k === "bad" ? "alert" : "alert")}<span>${esc(m)}</span></p>`).join("");
  $("go").disabled = !!p.block || state.running;
  $("clear").hidden = (!state.file && !state.dest) || state.running;
  $("why").textContent = p.block || "Ready when you are.";
  if (state.file?.needs_split) {
    $("plan").hidden = false;
    $("planPath").textContent = p.out ? join(p.out, "") : state.file.name + sep();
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
    html.push(`<div class="part t${i % 8}" id="part${i}"><b>${String(i).padStart(2, "0")}</b><span>${size(bytes)}</span></div>`);
  }
  box.innerHTML = html.join("");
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
  resetResult();
  renderParts();
  state.running = true;
  $("goline").hidden = true;
  $("progress").hidden = false;
  $("progress").classList.remove("verify");
  setLocked(true);
  try {
    await invoke("start_split", { src: state.file.path, dest: state.dest.path, verify: $("verify").checked });
  } catch (e) {
    finish();
    toast(String(e), true);
  }
}

function setLocked(on) {
  for (const id of ["changeFile", "pickDest", "pickFile", "refreshDrives", "verify"]) $(id).disabled = on;
  document.querySelectorAll(".drive").forEach((b) => (b.disabled = on));
}

function onProgress({ stage, done, total, part }) {
  const now = performance.now();
  if (stage !== state.stage) { state.stage = stage; state.lastDone = 0; state.lastT = now; state.speed = 0; $("progress").classList.toggle("verify", stage === "verify"); }
  const dt = (now - state.lastT) / 1000;
  if (dt > 0.25) {
    const inst = (done - state.lastDone) / dt;
    state.speed = state.speed ? state.speed * 0.7 + inst * 0.3 : inst;
    state.lastDone = done; state.lastT = now;
  }
  const pct = total ? (done / total) * 100 : 0;
  const parts = state.file.parts;
  $("pStage").textContent = `${stage === "split" ? "Writing" : "Checking"} part ${part + 1} of ${parts}`;
  $("pPct").textContent = Math.floor(pct) + "%";
  $("pFill").style.width = pct.toFixed(2) + "%";
  const left = state.speed > 0 ? (total - done) / state.speed : NaN;
  $("pStats").textContent = `${size(done)} of ${size(total)}` +
    (state.speed > 0 ? ` · ${size(state.speed)}/s · ${duration(left)} left` : "");
  paintParts(stage, done);
}

function finish() {
  state.running = false;
  $("progress").hidden = true;
  $("goline").hidden = false;
  setLocked(false);
  update();
}

function onDone(o) {
  finish();
  state.outDir = o.out_dir;
  const verifiedOk = o.verified !== false;
  $("goline").hidden = true;
  $("result").hidden = false;
  const banner = $("result").querySelector(".banner");
  banner.classList.toggle("bad", !verifiedOk);
  banner.querySelector(".bico").innerHTML = icon(verifiedOk ? "check" : "alert");
  $("rTitle").textContent = verifiedOk ? `Done. ${o.parts} parts written.` : "The parts don't match the original";
  $("rSub").textContent = verifiedOk ? o.out_dir : "Something changed between writing and reading back. The card may be failing. Try again, or try another card.";
  const checks = [];
  if (o.verified === true) checks.push(["ok", "check", "Every part read back and matches the original (SHA-256)."]);
  if (o.verified === null) checks.push(["no", "clock", "Read-back check was off, so the parts weren't compared with the original."]);
  checks.push(o.archive.state === "set" ? ["ok", "check", o.archive.message] : ["no", "alert", o.archive.message]);
  $("rChecks").innerHTML = checks.map(([c, i, m]) => `<li class="${c}">${icon(i)}<span>${esc(m)}</span></li>`).join("");
  $("rSha").textContent = o.sha256;
  paintParts("verify", o.verified ? o.size : 0);
  refreshDrives(false);
}

function resetResult() {
  $("result").hidden = true;
  $("goline").hidden = false;
  state.outDir = null;
}

/* ---------- wiring ---------- */
$("pickFile").addEventListener("click", chooseFile);
$("changeFile").addEventListener("click", chooseFile);
$("pickDest").addEventListener("click", chooseDest);
$("refreshDrives").addEventListener("click", () => refreshDrives(true));
$("drives").addEventListener("click", (e) => {
  const b = e.target.closest(".drive");
  if (b && !state.running) setDest(state.drives[+b.dataset.i].mount);
});
$("go").addEventListener("click", go);
$("cancel").addEventListener("click", () => { $("pStage").textContent = "Stopping…"; invoke("cancel_split"); });
$("reveal").addEventListener("click", () => state.outDir && T.opener.revealItemInDir(state.outDir).catch((e) => toast(String(e), true)));
$("again").addEventListener("click", () => {
  state.file = null;
  $("srcCard").hidden = true; $("drop").hidden = false; $("srcNote").hidden = true;
  resetResult(); update();
});
function clearAll() {
  if (state.running) return;
  state.file = null;
  state.dest = null;
  store.set("dest", "");
  $("srcCard").hidden = true; $("drop").hidden = false; $("srcNote").hidden = true;
  resetDestCard();
  resetResult();
  renderDrives();
  update();
}
$("clear").addEventListener("click", clearAll);
$("clearAll").addEventListener("click", clearAll);
$("copySha").addEventListener("click", async () => {
  try { await navigator.clipboard.writeText($("rSha").textContent); toast("Copied"); } catch (e) { toast("Couldn't copy", true); }
});
$("verify").checked = store.get("verify") !== "0";
$("verify").addEventListener("change", (e) => store.set("verify", e.target.checked ? "1" : "0"));

listen("split://progress", (e) => onProgress(e.payload));
listen("split://done", (e) => onDone(e.payload));
listen("split://cancelled", () => { finish(); renderParts(); toast("Stopped. The half-written folder was removed."); });
listen("split://error", (e) => { finish(); renderParts(); toast(String(e.payload), true); });

// drag and drop, anywhere on the window
T.webview.getCurrentWebview().onDragDropEvent((e) => {
  const p = e.payload;
  const veil = $("dropveil");
  if (state.running) return;
  if (p.type === "enter" || p.type === "over") veil.classList.add("on");
  else if (p.type === "leave") veil.classList.remove("on");
  else if (p.type === "drop") { veil.classList.remove("on"); if (p.paths?.length) setFile(p.paths[0]); }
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

// start: restore the last destination if it's still there, then keep watching for cards
(async () => {
  await refreshDrives(false);
  const last = store.get("dest");
  if (last) await setDest(last, true);
  update();
  setInterval(() => { if (!state.running && document.visibilityState === "visible") refreshDrives(true); }, 3000);
})();
