// Fake backend so the UI can be designed in a normal browser.
// Inside the Neo app window.__TAURI__ already exists and this file does nothing.
(function () {
  if (window.__TAURI__) return;
  const params = new URLSearchParams(location.search);
  const empty = params.has("empty");
  const today = new Date().toISOString().slice(0, 10);
  const yday = new Date(Date.now() - 86400000).toISOString().slice(0, 10);
  const conv = [
    { id: 1, day: yday, started_at: yday + "T11:02:00", ended_at: yday + "T11:31:00", status: "done",
      title: "GST filing with CA", summary: "Went through the October invoices with the CA. Two vendor invoices are missing GSTINs, so input credit is on hold until they are corrected.",
      actions: ["Ask Sharma Traders and Bluepeak for corrected invoices", "(note) GSTR-3B due on the 20th"], speakers: ["me", "others"], lines: 41 },
    { id: 2, day: today, started_at: today + "T10:00:00", ended_at: today + "T10:24:00", status: "done",
      title: "Dashboard quotation with Ravi", summary: "Ravi will send the quotation for the dashboard project by Friday. Total is ₹4 lakh, with maintenance quoted separately at ₹60,000 a year.",
      actions: ["Ravi sends quotation by Friday", "Me: share last year's maintenance contract with Ravi", "(note) ₹4 lakh project, ₹60k/year maintenance"], speakers: ["me", "others"], lines: 38 },
    { id: 3, day: today, started_at: today + "T12:30:00", ended_at: today + "T12:52:00", status: "done",
      title: "Standup: release planning", summary: "Release moves to Tuesday because QA found a login bug on Android. Priya owns the fix; Arjun will update the client.",
      actions: ["Priya fixes Android login bug by Monday", "Arjun emails client about Tuesday release"], speakers: ["me", "others"], lines: 56 },
    { id: 4, day: today, started_at: today + "T15:10:00", ended_at: today + "T15:13:00", status: "pending",
      title: null, summary: null, actions: [], speakers: ["room"], lines: 6,
      preview: "Haan, toh kal subah bank jaana hai, cheque deposit karna hai aur passbook update" },
  ];
  const transcript = {
    2: [["me", "10:00:04", "Ravi, can you send me the quotation for the dashboard project?"],
        ["others", "10:00:11", "Sure, I'll send it by Friday. The total comes to four lakh rupees."],
        ["me", "10:00:19", "Okay. And please put the annual maintenance as a separate line item."],
        ["others", "10:00:26", "Yes, maintenance will be sixty thousand per year."]],
  };
  let recording = null, levelT = 0, settings = { llm_base: "http://localhost:11434/v1", llm_model: "qwen2.5:3b-instruct" };
  const llmDown = params.has("llmdown");

  const handlers = {
    overview: () => ({
      live: recording ? {
        recording: true, stopping: false, mode: recording.mode, started_at: "", warning: null, error: null,
        sources: recording.mode === "room" ? [["room", "MacBook Air Microphone"]] : [["mic", "MacBook Air Microphone"], ["system", "Speakers"]],
        levels: { mic: Math.abs(Math.sin(levelT += .7)) * .12, system: Math.abs(Math.cos(levelT * .6)) * .08, room: Math.abs(Math.sin(levelT)) * .1 },
      } : { recording: false, stopping: false, mode: "", sources: [], levels: {}, warning: null, error: null },
      elapsed: recording ? Math.floor((Date.now() - recording.t) / 1000) + 754 : null,
      worker: params.has("busy") ? { state: "downloading", detail: "Downloading ggml-small.bin", progress: .42, llm_error: null, error: null }
        : { state: "idle", detail: "", progress: null, llm_error: llmDown ? "calling LLM at http://localhost:11434/v1" : null, error: null },
      counts: empty ? { chunks_pending: 0, chunks_failed: 0, segments: 0, conversations: 0, summaries_pending: 0 }
        : { chunks_pending: 0, chunks_failed: 0, segments: 141, conversations: 4, summaries_pending: 1 },
      data_dir: "/Users/you/.neo", llm: { base: settings.llm_base, model: settings.llm_model },
      whisper_model: "small", model_ready: true, today, idle: 5, platform: "macos",
    }),
    days: () => empty ? [] : [{ day: today, conversations: 3 }, { day: yday, conversations: 1 }],
    day: ({ day }) => empty ? [] : conv.filter(c => c.day === day),
    transcript: ({ id }) => (transcript[id] || transcript[2]).map(([speaker, t, text]) => ({ speaker, at: today + "T" + t, text })),
    start_recording: ({ mode }) => { recording = { mode, t: Date.now() }; },
    stop_recording: () => { recording = null; },
    ask: ({ question }) => new Promise(r => setTimeout(() => r({
      answer: "**Ravi** promised to send the dashboard quotation **by Friday** (today, 10:00). He quoted:\n- ₹4 lakh for the project\n- ₹60,000 a year for maintenance, as a separate line item",
      sources: [{ id: 2, started_at: today + "T10:00:00", title: "Dashboard quotation with Ravi" }],
    }), 700)),
    digest: () => new Promise(r => setTimeout(() => r("=== " + today + " ===\n\n**What happened**\n- Agreed dashboard pricing with Ravi\n- Release moved to Tuesday\n\n**Open action items**\n- Ravi: quotation by Friday\n- Priya: Android login fix by Monday\n\n**Worth remembering**\n- ₹4 lakh project, ₹60k/yr maintenance"), 600)),
    get_settings: () => ({ saved: settings, effective: { ...settings, has_key: false, whisper_model: "small", whisper_language: null, idle_minutes: 5 }, data_dir: "/Users/you/.neo" }),
    save_settings: ({ settings: s }) => { settings = { ...settings, ...s }; },
    process_now: () => {},
    open_data_folder: () => {},
  };
  window.__TAURI__ = { core: { invoke: async (cmd, args) => {
    if (!handlers[cmd]) throw new Error("mock: no " + cmd);
    return handlers[cmd](args || {});
  } } };
})();
