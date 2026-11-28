"use strict";

const invoke = (cmd, args) => window.__TAURI__.core.invoke(cmd, args);
const $ = (sel, el = document) => el.querySelector(sel);

const state = {
  view: null,        // "day" | "ask" | "settings" | "welcome"
  day: null,         // YYYY-MM-DD shown in the day view
  today: null,
  mode: "meeting",
  open: new Set(),   // conversation ids with transcript expanded
  sig: "",           // changes when data changes, to know when to refresh
  overview: null,
};

// ------------------------------------------------------------------ helpers

function esc(s) {
  return String(s ?? "").replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}
const hhmm = ts => (ts || "").slice(11, 16);

function dayLabel(day, today) {
  if (!day) return "";
  if (day === today) return "Today";
  const d = new Date(day + "T12:00:00");
  const t = new Date(today + "T12:00:00");
  const diff = Math.round((t - d) / 86400000);
  if (diff === 1) return "Yesterday";
  if (diff > 1 && diff < 7) return d.toLocaleDateString(undefined, { weekday: "long" });
  return d.toLocaleDateString(undefined, { day: "numeric", month: "short", year: d.getFullYear() === t.getFullYear() ? undefined : "numeric" });
}
function longDate(day) {
  return new Date(day + "T12:00:00").toLocaleDateString(undefined, { weekday: "long", day: "numeric", month: "long", year: "numeric" });
}
const SPEAKER = { me: "You", others: "Them", room: "Room" };

/** Small, safe Markdown subset: headings, bullets, bold. */
function prose(text) {
  const lines = esc(text).split("\n");
  let html = "", inList = false;
  const inline = s => s.replace(/\*\*(.+?)\*\*/g, "<strong>$1</strong>");
  for (const raw of lines) {
    const line = raw.trimEnd();
    const bullet = line.match(/^\s*(?:[-*•]|\d+\.)\s+(.*)/);
    if (bullet) {
      if (!inList) { html += "<ul>"; inList = true; }
      html += `<li>${inline(bullet[1])}</li>`;
      continue;
    }
    if (inList) { html += "</ul>"; inList = false; }
    const head = line.match(/^#{1,4}\s+(.*)/) || line.match(/^\*\*(.+?)\*\*:?$/) || line.match(/^(={3}.*={3})$/);
    if (head) html += `<h3>${inline(head[1])}</h3>`;
    else if (line.trim()) html += `<p>${inline(line)}</p>`;
  }
  if (inList) html += "</ul>";
  return html;
}

// --------------------------------------------------------------- navigation

function show(view, opts = {}) {
  state.view = view;
  for (const v of ["day", "ask", "settings", "welcome"]) $("#view-" + v).hidden = v !== view;
  document.querySelectorAll(".nav-item").forEach(b => b.classList.remove("active"));
  if (view === "ask") $("#nav-ask").classList.add("active");
  if (view === "settings") { $("#nav-settings").classList.add("active"); loadSettings(); }
  if (view === "day") {
    state.day = opts.day || state.day || state.today;
    document.querySelectorAll(`.days [data-day="${state.day}"]`).forEach(b => b.classList.add("active"));
    loadDay(opts.focus);
  }
  if (view === "ask") setTimeout(() => $("#ask-input").focus(), 0);
  $(".main").scrollTop = 0;
}

document.addEventListener("click", e => {
  const nav = e.target.closest("[data-view]");
  if (nav) show(nav.dataset.view);
  const go = e.target.closest("[data-goto]");
  if (go) show(go.dataset.goto);
  const d = e.target.closest("[data-day]");
  if (d) show("day", { day: d.dataset.day });
});

// ----------------------------------------------------------------- recorder

const HINTS = {
  meeting: "Your mic and the other side of the call",
  room: "Just your mic, for people in the room",
};

document.querySelectorAll(".segmented button").forEach(b => b.addEventListener("click", () => {
  state.mode = b.dataset.mode;
  document.querySelectorAll(".segmented button").forEach(x => x.setAttribute("aria-checked", String(x === b)));
  $("#rec-hint").textContent = HINTS[state.mode];
}));

$("#rec-start").addEventListener("click", async () => {
  $("#rec-start").disabled = true;
  $("#rec-error").hidden = true;
  try {
    await invoke("start_recording", { mode: state.mode });
    if (state.view === "welcome") show("day", { day: state.today });
  } catch (e) {
    $("#rec-error").textContent = String(e);
    $("#rec-error").hidden = false;
  } finally {
    $("#rec-start").disabled = false;
    tick();
  }
});
$("#rec-stop").addEventListener("click", async () => {
  await invoke("stop_recording");
  tick();
});

function renderRecorder(o) {
  const live = o.live;
  const rec = $("#recorder");
  rec.classList.toggle("live", live.recording);
  if (o.platform !== "windows") {
    HINTS.meeting = "Your mic. It also picks up the call if you're not on headphones.";
    if (state.mode === "meeting") $("#rec-hint").textContent = HINTS.meeting;
  }
  if (live.recording) {
    const s = o.elapsed || 0;
    const h = Math.floor(s / 3600), m = Math.floor(s / 60) % 60, sec = s % 60;
    $("#rec-time").textContent = (h ? h + ":" + String(m).padStart(2, "0") : String(m).padStart(2, "0")) + ":" + String(sec).padStart(2, "0");
    $("#rec-label").textContent = live.stopping ? "Saving…" : (live.mode === "room" ? "In person" : "Call");
    $("#rec-stop").disabled = live.stopping;
    const meters = $("#meters");
    const srcs = live.sources.length ? live.sources : [[live.mode === "room" ? "room" : "mic", ""]];
    meters.innerHTML = srcs.map(([label]) => {
      const cls = label === "system" ? "others" : label === "room" ? "room" : "me";
      const name = label === "system" ? "Them" : label === "room" ? "Room" : "You";
      // Speech RMS is roughly 0.01–0.2; map to a pleasant meter.
      const v = live.levels[label] || 0;
      const pct = Math.min(100, Math.round(Math.sqrt(v / 0.15) * 100));
      return `<div class="meter ${cls}"><span>${name}</span><div class="meter-track"><div class="meter-fill" style="width:${pct}%"></div></div></div>`;
    }).join("");
  }
  const err = live.error || live.warning;
  if (err && !live.recording) {
    $("#rec-error").textContent = live.error ? "Could not record: " + live.error : live.warning;
    $("#rec-error").hidden = false;
  }
}

// ------------------------------------------------------------------- worker

function renderWorker(o) {
  const w = o.worker, el = $("#worker"), bar = $("#worker-bar");
  el.classList.remove("busy", "warn");
  let text;
  if (w.state !== "idle") {
    el.classList.add("busy");
    text = w.detail || "Working…";
  } else if (w.error) {
    el.classList.add("warn");
    text = "Transcription problem: " + w.error;
  } else if (o.counts.chunks_pending > 0) {
    text = "Audio waiting to be transcribed";
  } else if (w.llm_error) {
    el.classList.add("warn");
    text = "Summaries waiting for an AI model";
  } else {
    text = "Up to date";
  }
  $("#worker-text").textContent = text;
  el.title = text;
  bar.hidden = w.progress == null;
  if (w.progress != null) bar.firstElementChild.style.width = Math.round(w.progress * 100) + "%";
  $("#llm-banner").hidden = !w.llm_error;
  if (w.llm_error) $("#llm-banner-text").textContent =
    `Transcripts are saved. Neo could not reach ${o.llm.model} at ${o.llm.base}. Connect a model in Settings to get titles, summaries and action items.`;
}

// --------------------------------------------------------------------- days

async function loadDays() {
  const days = await invoke("days");
  const list = $("#days");
  const today = state.today;
  if (!days.some(d => d.day === today)) days.unshift({ day: today, conversations: 0 });
  list.innerHTML = days.map(d => `
    <li><button class="nav-item${state.view === "day" && d.day === state.day ? " active" : ""}" data-day="${d.day}">
      <span>${esc(dayLabel(d.day, today))}</span><span class="count">${d.conversations || ""}</span>
    </button></li>`).join("");
  return days;
}

async function loadDay(focus) {
  const day = state.day;
  $("#day-title").textContent = dayLabel(day, state.today);
  $("#day-sub").textContent = day === state.today || dayLabel(day, state.today) !== longDate(day) ? longDate(day) : "";
  const cards = await invoke("day", { day });
  if (state.day !== day) return;
  const box = $("#cards");
  if (!cards.length) {
    const live = state.overview?.live?.recording;
    box.innerHTML = `<div class="empty-day"><strong>${live ? "Listening…" : "Nothing recorded yet"}</strong>${live
      ? "Conversations appear here a minute or so after people start talking."
      : "Press Start recording before your next call or conversation."}</div>`;
    return;
  }
  box.innerHTML = cards.slice().reverse().map(cardHtml).join("");
  for (const id of state.open) if (box.querySelector(`[data-id="${id}"]`)) await openTranscript(id);
  if (focus) {
    const el = box.querySelector(`[data-id="${focus}"]`);
    if (el) { await openTranscript(focus); el.scrollIntoView({ block: "start", behavior: "smooth" }); }
  }
}

function cardHtml(c) {
  const done = c.status === "done";
  const title = done ? esc(c.title || "Untitled") : (c.lines ? "Conversation in progress" : "Listening…");
  const actions = (c.actions || []).map(a => a.startsWith("(note) ")
    ? `<li class="note">${esc(a.slice(7))}</li>` : `<li>${esc(a)}</li>`).join("");
  const speakers = (c.speakers || []).map(s => `<span class="tag ${esc(s)}">${esc(SPEAKER[s] || s)}</span>`).join("");
  const minutes = Math.max(1, Math.round((new Date(c.ended_at) - new Date(c.started_at)) / 60000));
  return `
  <article class="card${done ? "" : " pending"}" data-id="${c.id}">
    <div class="card-time"><strong>${hhmm(c.started_at)}</strong>${minutes} min</div>
    <div>
      <h2 class="card-title">${title}</h2>
      ${done && c.summary ? `<p class="card-summary">${esc(c.summary)}</p>` : ""}
      ${!done && c.preview ? `<p class="preview">“${esc(c.preview)}…”</p>` : ""}
      ${actions ? `<ul class="actions">${actions}</ul>` : ""}
      <div class="card-foot">
        ${speakers}
        ${done ? "" : `<span class="tag working">Summary after a ${state.overview?.idle ?? 5}-minute pause</span>`}
        <button class="link" data-toggle="${c.id}">${state.open.has(c.id) ? "Hide" : "Transcript"} · ${c.lines} lines</button>
      </div>
    </div>
  </article>`;
}

async function openTranscript(id) {
  const card = $(`.card[data-id="${id}"]`);
  if (!card) return;
  state.open.add(id);
  let t = card.querySelector(".transcript");
  if (!t) { t = document.createElement("div"); t.className = "transcript"; card.appendChild(t); }
  const lines = await invoke("transcript", { id });
  t.innerHTML = lines.map(l => `
    <div class="line ${esc(l.speaker)}">
      <div class="line-meta"><b>${esc(SPEAKER[l.speaker] || l.speaker)}</b>${hhmm(l.at)}</div>
      <p class="line-text">${esc(l.text)}</p>
    </div>`).join("");
  const btn = card.querySelector("[data-toggle]");
  if (btn) btn.textContent = `Hide · ${lines.length} lines`;
}

$("#cards").addEventListener("click", e => {
  const b = e.target.closest("[data-toggle]");
  if (!b) return;
  const id = Number(b.dataset.toggle);
  if (state.open.has(id)) {
    state.open.delete(id);
    b.closest(".card").querySelector(".transcript")?.remove();
    b.textContent = b.textContent.replace("Hide", "Transcript");
  } else openTranscript(id);
});

$("#digest-btn").addEventListener("click", async () => {
  const box = $("#digest"), body = $("#digest-body");
  box.hidden = false;
  body.innerHTML = `<div class="loading">Writing the brief…</div>`;
  try {
    const text = await invoke("digest", { day: state.day });
    body.innerHTML = prose(text.replace(/\n--- raw ---[\s\S]*$/, "").replace(/^=== .* ===\s*/, ""));
  } catch (e) {
    body.innerHTML = `<p>${esc(e)}</p>`;
  }
});
$("#digest-close").addEventListener("click", () => { $("#digest").hidden = true; });

// ---------------------------------------------------------------------- ask

$("#ask-form").addEventListener("submit", async e => {
  e.preventDefault();
  const q = $("#ask-input").value.trim();
  if (!q) return;
  const box = $("#answer"), body = $("#answer-body");
  box.hidden = false;
  body.className = "answer-body prose";
  body.innerHTML = `<div class="loading">Searching your conversations…</div>`;
  $("#sources").innerHTML = "";
  $("#ask-go").disabled = true;
  try {
    const r = await invoke("ask", { question: q });
    body.innerHTML = prose(r.answer);
    $("#sources").innerHTML = r.sources.map(s => `
      <button class="source" data-src-day="${esc(s.started_at.slice(0, 10))}" data-src-id="${s.id}">
        <time>${esc(dayLabel(s.started_at.slice(0, 10), state.today))} ${hhmm(s.started_at)}</time>${esc(s.title)}
      </button>`).join("");
  } catch (err) {
    body.classList.add("error");
    body.textContent = String(err).includes("calling LLM")
      ? "Neo could not reach the AI model. Check Settings → AI for summaries and answers."
      : String(err);
  } finally {
    $("#ask-go").disabled = false;
  }
});
$("#ask-chips").addEventListener("click", e => {
  const c = e.target.closest(".chip");
  if (!c) return;
  $("#ask-input").value = c.textContent;
  $("#ask-form").requestSubmit();
});
$("#sources").addEventListener("click", e => {
  const s = e.target.closest(".source");
  if (s) show("day", { day: s.dataset.srcDay, focus: Number(s.dataset.srcId) });
});

// ----------------------------------------------------------------- settings

const PRESETS = {
  ollama: { llm_base: "http://localhost:11434/v1", llm_model: "qwen2.5:3b-instruct", key: false,
    help: "Install Ollama from ollama.com, then run: ollama pull qwen2.5:3b-instruct" },
  groq: { llm_base: "https://api.groq.com/openai/v1", llm_model: "llama-3.3-70b-versatile", key: true,
    help: "Get a free key at console.groq.com → API Keys, and paste it above." },
  custom: { key: true, help: "Any server that speaks the OpenAI chat-completions API." },
};
function presetFor(base) {
  if (/localhost:11434|127\.0\.0\.1:11434/.test(base)) return "ollama";
  if (/groq\.com/.test(base)) return "groq";
  return "custom";
}
function choosePreset(name, fill) {
  document.querySelectorAll(".preset").forEach(p => p.setAttribute("aria-checked", String(p.dataset.preset === name)));
  const p = PRESETS[name], f = $("#settings-form");
  if (fill && p.llm_base) { f.llm_base.value = p.llm_base; f.llm_model.value = p.llm_model; }
  f.llm_key.closest("label").hidden = !p.key;
  $("#preset-help").textContent = p.help;
}
document.querySelectorAll(".preset").forEach(p => p.addEventListener("click", () => choosePreset(p.dataset.preset, true)));

async function loadSettings() {
  const s = await invoke("get_settings");
  const f = $("#settings-form"), e = s.effective;
  f.llm_base.value = e.llm_base;
  f.llm_model.value = e.llm_model;
  f.llm_key.value = "";
  f.llm_key.placeholder = e.has_key ? "Saved. Leave empty to keep it" : "Paste your key";
  f.whisper_model.value = ["base", "small", "medium"].includes(e.whisper_model) ? e.whisper_model : "small";
  f.whisper_language.value = e.whisper_language || "";
  f.idle_minutes.value = String(e.idle_minutes);
  $("#data-dir").textContent = s.data_dir;
  choosePreset(presetFor(e.llm_base), false);
  $("#saved-msg").hidden = true;
}

$("#settings-form").addEventListener("submit", async e => {
  e.preventDefault();
  const f = e.target;
  const preset = document.querySelector('.preset[aria-checked="true"]')?.dataset.preset;
  await invoke("save_settings", {
    settings: {
      llm_base: f.llm_base.value.trim(),
      llm_model: f.llm_model.value.trim(),
      llm_key: preset === "ollama" ? "ollama" : f.llm_key.value.trim(),
      whisper_model: f.whisper_model.value,
      whisper_language: f.whisper_language.value || "auto",
      idle_minutes: Number(f.idle_minutes.value),
    },
  });
  $("#saved-msg").hidden = false;
  setTimeout(() => { $("#saved-msg").hidden = true; }, 2500);
  loadSettings();
});
$("#open-folder").addEventListener("click", () => invoke("open_data_folder"));

// --------------------------------------------------------------------- loop

async function tick() {
  let o;
  try { o = await invoke("overview"); } catch { return; }
  state.overview = o;
  const firstRun = state.today === null;
  state.today = o.today;
  renderRecorder(o);
  renderWorker(o);

  const sig = JSON.stringify([o.counts, o.today, o.live.recording]);
  if (sig !== state.sig) {
    state.sig = sig;
    const days = await loadDays();
    if (firstRun) {
      const nothing = o.counts.segments === 0 && o.counts.chunks_pending === 0 && !o.live.recording;
      if (nothing) show("welcome");
      else show("day", { day: days.find(d => d.conversations)?.day || o.today });
    } else if (state.view === "day") {
      loadDay();
    }
  }
}

tick();
setInterval(tick, 1000);
document.addEventListener("keydown", e => {
  if ((e.metaKey || e.ctrlKey) && e.key === "k") { e.preventDefault(); show("ask"); }
});
