// UI shell. Everything about settings — names, help text, types, choices,
// which choices this build supports, and the plain-language profile summary —
// comes from the engine, so nothing here changes when a setting is added.

const $ = (id) => document.getElementById(id);
const el = (tag, props = {}, ...children) => {
  const e = Object.assign(document.createElement(tag), props);
  e.append(...children);
  return e;
};
const worker = new Worker(new URL("./worker.js", import.meta.url), { type: "module" });

let schema = null;
let builtins = {};
let file = null;
let outputUrl = null;
let busy = false;
let lastResultProfile = null;

// ---- Settings form, generated from the schema ---------------------------------

const ACRONYMS = { dpi: "DPI", xmp: "XMP" };

function humanize(key) {
  const words = key.split("_").map((w) => ACRONYMS[w] ?? w);
  words[0] = words[0][0].toUpperCase() + words[0].slice(1);
  return words.join(" ");
}

// Doc comments use Markdown-style `code`; render those spans as <code>.
function inline(text) {
  return text.split("`").map((part, i) => (i % 2 ? el("code", { textContent: part }) : part));
}

function control(field, path) {
  const id = "s-" + path.join("-");
  let input;
  switch (field.kind) {
    case "bool":
      input = el("input", { type: "checkbox" });
      break;
    case "u8":
      input = el("input", { type: "number", min: 0, max: 255, step: 1 });
      break;
    case "f32":
      input = el("input", { type: "number", step: "any" });
      break;
    case "choice":
      input = el("select");
      for (const c of field.choices) {
        const opt = new Option(c.available ? c.name : `${c.name} (not in this build)`, c.name);
        opt.disabled = !c.available;
        input.append(opt);
      }
      break;
    default:
      throw new Error(`unknown setting kind ${field.kind}`);
  }
  input.id = id;
  input.dataset.path = path.join(".");
  input.addEventListener("input", settingsChanged);
  input.addEventListener("change", settingsChanged);

  const help = el("small");
  const row = el("div", { className: "row" }, el("label", { htmlFor: id, textContent: humanize(field.key) }), input, help);
  if (field.kind === "choice") {
    // Describe the selected option rather than listing them all.
    input.refreshHelp = () => {
      const c = field.choices.find((c) => c.name === input.value);
      help.replaceChildren(...inline(field.help), el("br"), ...inline(c ? `${c.name}: ${c.help}` : ""));
    };
  } else {
    help.append(...inline(field.help));
  }
  return row;
}

function renderForm() {
  const form = $("settings");
  const general = el("fieldset", {}, el("legend", { textContent: "General" }));
  form.replaceChildren();
  for (const field of schema.fields) {
    if (field.kind === "group") {
      const fs = el("fieldset", {}, el("legend", { textContent: field.help || humanize(field.key) }));
      for (const sub of field.fields) fs.append(control(sub, [field.key, sub.key]));
      form.append(fs);
    } else {
      general.append(control(field, [field.key]));
    }
  }
  form.append(general);
}

// ---- Profile values -------------------------------------------------------------

const get = (obj, path) => path.split(".").reduce((o, k) => o?.[k], obj);
function set(obj, path, value) {
  const keys = path.split(".");
  const last = keys.pop();
  let o = obj;
  for (const k of keys) o = o[k] ??= {};
  o[last] = value;
}
const inputs = () => [...$("settings").querySelectorAll("[data-path]")];

function readValue(input) {
  if (input.type === "checkbox") return input.checked;
  if (input.type === "number") return input.step === "1" ? parseInt(input.value, 10) : parseFloat(input.value);
  return input.value;
}

function writeValue(input, value) {
  if (input.type === "checkbox") input.checked = !!value;
  else input.value = value;
  input.refreshHelp?.();
}

function loadProfile(name) {
  for (const input of inputs()) writeValue(input, get(builtins[name], input.dataset.path));
  settingsChanged();
}

function currentProfile() {
  const p = structuredClone(builtins[$("profile").value]);
  for (const input of inputs()) set(p, input.dataset.path, readValue(input));
  if (changedCount()) p.name = `${p.name} (customised)`;
  return p;
}

function changedCount() {
  return document.querySelectorAll(".row.changed").length;
}

let describeSeq = 0;
let describeTimer = null;
function settingsChanged(e) {
  e?.target?.refreshHelp?.();
  const base = builtins[$("profile").value];
  for (const input of inputs()) {
    input.closest(".row").classList.toggle("changed", readValue(input) !== get(base, input.dataset.path));
  }
  const n = changedCount();
  $("reset").disabled = !n;
  $("customised").hidden = !n;
  $("customised").textContent = `customised (${n})`;
  clearTimeout(describeTimer);
  describeTimer = setTimeout(() => worker.postMessage({ type: "describe", profile: currentProfile(), seq: ++describeSeq }), 80);
  if (lastResultProfile) $("stale").hidden = JSON.stringify(currentProfile()) === lastResultProfile;
}

// ---- Output pane states -----------------------------------------------------------

function show(state) {
  for (const s of ["drop", "working", "done", "failed"]) $(s).hidden = s !== state;
}

function human(n) {
  if (n >= 1e6) return (n / 1e6).toFixed(2) + " MB";
  if (n >= 1e3) return (n / 1e3).toFixed(1) + " kB";
  return n + " B";
}

function updateGo() {
  $("go").disabled = !file || !schema || busy;
  $("go").textContent = busy ? "Squeezing…" : lastResultProfile ? "Squeeze again" : "Squeeze";
}

function chooseFile(f) {
  if (!f || busy) return;
  file = f;
  lastResultProfile = null;
  $("drop").classList.add("has-file");
  $("drop-title").textContent = f.name;
  $("drop-hint").textContent = `${human(f.size)}. Press Squeeze, or drop another file to replace it.`;
  $("password-row").hidden = true;
  $("password").value = "";
  show("drop");
  updateGo();
}

// ---- Progress ---------------------------------------------------------------------

let started = 0;
let ticker = null;
let currentPhase = null;
let pending = null;

function startProgress() {
  $("phases").replaceChildren();
  $("working-name").textContent = file.name;
  $("elapsed").textContent = "";
  currentPhase = null;
  started = performance.now();
  ticker = setInterval(() => {
    $("elapsed").textContent = `${((performance.now() - started) / 1000).toFixed(1)} s elapsed`;
  }, 100);
  show("working");
  if (matchMedia("(max-width: 899px)").matches) $("output").scrollIntoView({ behavior: "smooth" });
}

function stopProgress() {
  clearInterval(ticker);
}

// Progress messages can arrive thousands of times; render at most once a frame.
function progress(msg) {
  // Never drop the last update of a phase (or a whole short phase).
  if (pending && pending.phase !== msg.phase) renderProgress();
  const scheduled = pending !== null;
  pending = msg;
  if (!scheduled) requestAnimationFrame(renderProgress);
}

function renderProgress() {
  if (!pending) return;
  const { phase, done, total } = pending;
  pending = null;
  if (phase !== currentPhase?.label) {
    if (currentPhase) finishPhase();
    const li = el("li", { className: "current" }, el("span", { className: "tick" }), el("span", { textContent: phase }), el("span", { className: "count" }));
    $("phases").append(li);
    currentPhase = { label: phase, li, started: performance.now() };
  }
  if (total > 0) {
    const { li } = currentPhase;
    li.querySelector(".count").textContent = `${done} / ${total}`;
    let bar = li.querySelector(".bar i");
    if (!bar) {
      bar = el("i");
      li.append(el("div", { className: "bar" }, bar));
    }
    bar.style.width = `${(100 * done) / total}%`;
  }
}

function finishPhase() {
  if (!currentPhase) return;
  const { li, started: t } = currentPhase;
  li.classList.remove("current");
  li.querySelector(".bar")?.remove();
  const count = li.querySelector(".count");
  count.textContent = [count.textContent, `${((performance.now() - t) / 1000).toFixed(1)} s`].filter(Boolean).join(" · ");
}

// ---- Running --------------------------------------------------------------------

async function squeeze() {
  if (!file || busy) return;
  busy = true;
  updateGo();
  startProgress();
  const profile = currentProfile();
  lastResultProfile = JSON.stringify(profile);
  const bytes = await file.arrayBuffer();
  worker.postMessage({ type: "squeeze", bytes, profile, password: $("password").value }, [bytes]);
}

function renderReport(text) {
  const container = $("report");
  container.replaceChildren();
  const sections = [];
  let current = null;
  for (const line of text.split("\n")) {
    if (line.startsWith("── ")) sections.push((current = { title: line.slice(3), lines: [] }));
    else if (line.trim() && current) current.lines.push(line);
  }
  for (const s of sections.filter((s) => s.lines.length)) {
    const n = s.lines.length;
    const pre = el("pre", { textContent: s.lines.join("\n") });
    if (s.title === "Summary") pre.style.whiteSpace = "pre-wrap";
    const d = el("details", {}, el("summary", {}, s.title + " ", el("small", { textContent: `(${n} ${n === 1 ? "line" : "lines"})` })), pre);
    d.open = s.title.startsWith("Size by kind");
    container.append(d);
  }
}

function showResult({ output, report, ms }) {
  renderProgress();
  finishPhase();
  stopProgress();
  busy = false;
  const before = file.size;
  const after = output.byteLength;
  const smaller = after < before;
  const pct = Math.abs((1 - after / before) * 100);
  $("done-name").textContent = file.name;
  $("saved").textContent = `${smaller ? "−" : "+"}${pct.toFixed(1)}%`;
  $("saved").classList.toggle("worse", !smaller);
  $("sizes").replaceChildren(
    el("b", { textContent: human(before) }), " → ", el("b", { textContent: human(after) }),
    el("br"), `in ${(ms / 1000).toFixed(1)} s${smaller ? "" : " · not smaller: keep the original"}`,
  );
  const max = Math.max(before, after);
  $("compare").replaceChildren(
    el("span", { textContent: "before" }), el("div", { style: `width:${(100 * before) / max}%` }),
    el("span", { textContent: "after" }), el("div", { className: "after", style: `width:${(100 * after) / max}%` }),
  );
  if (outputUrl) URL.revokeObjectURL(outputUrl);
  outputUrl = URL.createObjectURL(new Blob([output], { type: "application/pdf" }));
  $("download").href = outputUrl;
  $("download").download = file.name.replace(/\.pdf$/i, "") + "-compressed.pdf";
  $("download").textContent = `Download (${human(after)})`;
  $("stale").hidden = true;
  renderReport(report);
  show("done");
  updateGo();
}

function showError(message) {
  stopProgress();
  busy = false;
  lastResultProfile = null;
  if (/encrypted|password/i.test(message)) {
    $("password-row").hidden = false;
    $("password").focus();
    message = /wrong password/i.test(message)
      ? "That password didn't work. Try again?"
      : "This PDF is encrypted. Enter its password on the left and squeeze again.";
  }
  $("error").textContent = message;
  show("failed");
  updateGo();
}

worker.onmessage = ({ data }) => {
  switch (data.type) {
    case "ready":
      schema = data.schema;
      builtins = data.builtins;
      for (const name of schema.builtins) $("profile").append(new Option(name, name));
      $("profile").value = schema.default_profile;
      renderForm();
      loadProfile(schema.default_profile);
      updateGo();
      break;
    case "describe":
      if (data.seq === describeSeq) $("summary").replaceChildren(...data.lines.map((l) => el("li", { textContent: l })));
      break;
    case "progress":
      progress(data);
      break;
    case "done":
      showResult(data);
      break;
    case "error":
      showError(data.message);
      break;
    case "toml": {
      const a = el("a", { href: URL.createObjectURL(new Blob([data.toml], { type: "application/toml" })), download: "profile.toml" });
      a.click();
      URL.revokeObjectURL(a.href);
      break;
    }
  }
};
worker.onerror = (e) => showError(`The engine failed to load: ${e.message}`);

// ---- Wiring -----------------------------------------------------------------------

for (const picker of [$("file"), ...document.querySelectorAll("[data-pick]")]) {
  picker.addEventListener("change", (e) => {
    chooseFile(e.target.files[0]);
    e.target.value = "";
  });
}
$("profile").addEventListener("change", (e) => loadProfile(e.target.value));
$("reset").addEventListener("click", () => loadProfile($("profile").value));
$("go").addEventListener("click", squeeze);
$("export").addEventListener("click", () => worker.postMessage({ type: "toml", profile: currentProfile() }));
$("edit").addEventListener("click", () => {
  const open = $("advanced").hidden;
  $("advanced").hidden = !open;
  $("edit").setAttribute("aria-expanded", String(open));
  $("edit").textContent = open ? "Hide settings" : "Edit settings…";
});

// The whole window is a drop target; the drop zone lights up while dragging.
let dragDepth = 0;
document.addEventListener("dragenter", (e) => {
  e.preventDefault();
  dragDepth++;
  document.body.classList.add("over");
});
document.addEventListener("dragover", (e) => e.preventDefault());
document.addEventListener("dragleave", () => {
  if (--dragDepth <= 0) document.body.classList.remove("over");
});
document.addEventListener("drop", (e) => {
  e.preventDefault();
  dragDepth = 0;
  document.body.classList.remove("over");
  chooseFile(e.dataTransfer.files[0]);
});
