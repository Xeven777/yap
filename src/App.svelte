<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { emit, listen } from "@tauri-apps/api/event";
  import { readText, writeText } from "@tauri-apps/plugin-clipboard-manager";
  import { enable as autostartEnable, disable as autostartDisable, isEnabled as autostartIsEnabled } from "@tauri-apps/plugin-autostart";
  import { register, unregister } from "@tauri-apps/plugin-global-shortcut";
  import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
  import { onMount, onDestroy } from "svelte";
  import {
    Mic,
    Settings,
    Minus,
    Cloud,
    HardDrive,
    Globe,
    Keyboard,
    KeyRound,
    Sparkles,
    Wand2,
    Download,
    Trash2,
    X,
    Check,
    LoaderCircle,
    CircleCheck,
    CircleAlert,
    ArrowLeft,
    Copy,
    RotateCcw,
    History,
    Circle,
  } from "@lucide/svelte";
  import "./app.css";

  type Status = "idle" | "recording" | "transcribing" | "done" | "error";

  interface ModelStatus {
    id: string;
    label: string;
    filename: string;
    size_bytes: number;
    recommended: boolean;
    downloaded: boolean;
  }

  interface Settings {
    hotkey: string; hotkey_mode: string; language: string; backend: string;
    active_model: string; mic_device: string; cleanup_enabled: boolean;
    cleanup_style: string; custom_prompt: string; noise_gate: number;
    vad_threshold: number; restore_clipboard: boolean;
  }
  interface HistoryEntry { id: number; text: string; backend: string }

  const CLEANUP_PRESETS: Record<string, string> = {
    polished: "",
    meeting: "Rewrite this voice transcript as clear meeting notes: short bullet action items, who is responsible when mentioned, decisions highlighted. Remove filler. Output ONLY the notes.",
    email: "Rewrite this voice transcript as a polite, concise email draft. Add a greeting placeholder [Name] only if none is implied. Output ONLY the email.",
    code: "Rewrite this voice transcript as a developer comment / ticket note: precise, imperative, preserve identifiers, backtick code-like terms. Output ONLY the note.",
    custom: "",
  };
  const LANGUAGES: [string, string][] = [
    ["", "Auto-detect"], ["en", "English"], ["es", "Spanish"], ["fr", "French"],
    ["de", "German"], ["it", "Italian"], ["pt", "Portuguese"], ["nl", "Dutch"],
    ["pl", "Polish"], ["ru", "Russian"], ["ja", "Japanese"], ["ko", "Korean"],
    ["zh", "Chinese"], ["hi", "Hindi"], ["ar", "Arabic"], ["sv", "Swedish"],
    ["da", "Danish"], ["fi", "Finnish"], ["no", "Norwegian"], ["tr", "Turkish"],
  ];
  const MAX_RECORDING_SEC = 120;

  interface DownloadProgressEvent {
    model_id: string;
    downloaded: number;
    total: number;
  }

  let status: Status = $state("idle");
  let transcript = $state("");
  let apiKey = $state("");
  let language = $state("");
  let hotkey = $state("Ctrl+Shift+Space");
  let activeHotkey = $state("");
  let hotkeyMode = $state<"toggle" | "hold">("toggle");
  let activeHotkeyMode = $state<"toggle" | "hold">("toggle");
  let showSettings = $state(false);
  let errorMsg = $state("");

  let backend = $state("groq");
  let cleanupEnabled = $state(false);
  let activeModel = $state("parakeet-tdt-0.6b-v3-q5_k_m");
  let models: ModelStatus[] = $state([]);
  let downloadingModelId = $state<string | null>(null);
  let downloadProgress = $state<{ downloaded: number; total: number } | null>(null);
  let downloadError = $state("");

  let micDevice = $state("");
  let noiseGate = $state(0.005);
  let vadThreshold = $state(0.01);
  let restoreClipboard = $state(true);
  let cleanupStyle = $state("polished");
  let customPrompt = $state("");
  let devices: string[] = $state([]);
  let history: HistoryEntry[] = $state([]);
  let level = $state(0);
  let elapsedSec = $state(0);
  let settingsLoaded = $state(false);
  let autostartEnabled = $state(false);
  let testingMic = $state(false);
  let warmedModel = "";
  let unlistenLevel: (() => void) | null = null;
  let unlistenCancelled: (() => void) | null = null;

  let win: ReturnType<typeof getCurrentWebviewWindow> | null = null;
  let unlistenProgress: (() => void) | null = null;
  let unlistenDone: (() => void) | null = null;
  let unlistenError: (() => void) | null = null;

  $effect(() => {
    emit("yap://state", status);
  });

  let elapsedLabel = $derived(
    `${Math.floor(elapsedSec / 60)}:${String(elapsedSec % 60).padStart(2, "0")}`
  );
  let statusLabel = $derived<Record<Status, string>>({
    idle: "Ready",
    recording: "Recording",
    transcribing: cleanupEnabled && apiKey
      ? "Transcribing & polishing"
      : (backend === "local" ? "Transcribing locally" : "Transcribing"),
    done: "Copied to clipboard",
    error: "Something went wrong",
  });

  let statusSubtitle = $derived<Record<Status, string>>({
    idle: activeHotkeyMode === "hold"
      ? `Hold ${activeHotkey || hotkey} to talk`
      : `Press ${activeHotkey || hotkey} to start`,
    recording: activeHotkeyMode === "hold"
      ? `Release the hotkey to stop · ${elapsedLabel}`
      : `Press the hotkey again to stop · ${elapsedLabel}`,
    transcribing: "Just a moment…",
    done: "Pasted into the focused field",
    error: errorMsg || "Try again",
  });

  async function shortcutHandler(event: { state: string }) {
    if (activeHotkeyMode === "hold") {
      if (event.state === "Pressed" && status === "idle") {
        await startRecording();
      } else if (event.state === "Released" && status === "recording") {
        await stopRecording();
      }
      return;
    }
    if (event.state !== "Pressed") return;
    if (status === "idle") await startRecording();
    else if (status === "recording") await stopRecording();
  }

  let levelPct = $derived(Math.min(100, Math.round(level * 300)));
  function cleanupPrompt(): string {
    if (!cleanupEnabled) return "";
    if (cleanupStyle === "custom") return customPrompt.trim();
    return CLEANUP_PRESETS[cleanupStyle] ?? "";
  }

  async function loadModels() {
    models = await invoke<ModelStatus[]>("list_models");
  }

  onMount(async () => {
    win = getCurrentWebviewWindow();
    const [st, key, mdl, hist, devs] = await Promise.all([
      invoke<Settings>("get_settings"),
      invoke<string>("get_api_key"),
      invoke<ModelStatus[]>("list_models"),
      invoke<HistoryEntry[]>("get_history"),
      invoke<string[]>("list_input_devices"),
    ]);
    hotkey = st.hotkey; language = st.language; backend = st.backend;
    activeModel = st.active_model; cleanupEnabled = st.cleanup_enabled;
    cleanupStyle = st.cleanup_style; customPrompt = st.custom_prompt;
    micDevice = st.mic_device; noiseGate = st.noise_gate;
    vadThreshold = st.vad_threshold; restoreClipboard = st.restore_clipboard;
    hotkeyMode = st.hotkey_mode as "toggle" | "hold";
    activeHotkeyMode = hotkeyMode;
    apiKey = key; models = mdl; history = hist; devices = devs;
    autostartEnabled = await autostartIsEnabled().catch(() => false);
    settingsLoaded = true;
    if (backend === "local" && mdl.find((m) => m.id === activeModel)?.downloaded) {
      warmedModel = activeModel;
      invoke("warm_model", { modelId: activeModel }).catch(() => {});
    }

    try {
      await register(hotkey, shortcutHandler);
      activeHotkey = hotkey;
    } catch (e) {
      errorMsg = `Shortcut failed: ${e}`;
    }

    unlistenProgress = await listen<DownloadProgressEvent>("download_progress", (e) => {
      downloadingModelId = e.payload.model_id;
      downloadProgress = { downloaded: e.payload.downloaded, total: e.payload.total };
    });

    unlistenDone = await listen<{ model_id: string }>("download_done", async () => {
      downloadingModelId = null;
      downloadProgress = null;
      downloadError = "";
      await loadModels();
    });

    unlistenLevel = await listen<number>("yap://level", (e) => { level = e.payload; });
    unlistenCancelled = await listen("yap://cancelled", () => {
      status = "idle"; testingMic = false; level = 0;
    });
    unlistenError = await listen<{ model_id: string; error: string }>("download_error", (e) => {
      if (e.payload.error !== "Cancelled") {
        downloadError = `Download failed: ${e.payload.error}`;
      }
      downloadingModelId = null;
      downloadProgress = null;
    });
  });

  onDestroy(async () => {
    if (activeHotkey) await unregister(activeHotkey).catch(() => {});
    unlistenProgress?.();
    unlistenDone?.();
    unlistenError?.();
    unlistenLevel?.();
    unlistenCancelled?.();
  });

  async function startRecording() {
    status = "recording";
    transcript = "";
    errorMsg = "";
    try {
      await invoke("start_recording", { deviceName: micDevice || null, noiseGate });
    } catch (e) {
      status = "error";
      errorMsg = String(e);
      setTimeout(() => (status = "idle"), 3000);
    }
  }

  async function stopRecording() {
    status = "transcribing";
    try {
      const prevClipboard = restoreClipboard
        ? await readText().catch(() => null)
        : null;
      transcript = await invoke<string>("stop_recording", {
        apiKey,
        language: language || null,
        backend,
        modelId: activeModel,
        cleanup: cleanupEnabled && !!apiKey,
        cleanupPrompt: cleanupPrompt() || null,
        vadThreshold,
      });
      status = "done";
      history = await invoke<HistoryEntry[]>("get_history").catch(() => history);
      await writeText(transcript);
      await new Promise((r) => setTimeout(r, 80));
      await invoke("paste_text");
      if (restoreClipboard && prevClipboard !== null) {
        await new Promise((r) => setTimeout(r, 350));
        const cur = await readText().catch(() => null);
        if (cur === transcript && prevClipboard !== transcript) {
          await writeText(prevClipboard).catch(() => {});
        }
      }
    } catch (e) {
      status = "error";
      errorMsg = String(e);
    } finally {
      setTimeout(() => {
        if (status !== "recording") status = "idle";
      }, 3000);
    }
  }

  // Recording timer + max-duration auto-stop.
  $effect(() => {
    if (status !== "recording") { elapsedSec = 0; return; }
    const t0 = Date.now();
    const iv = setInterval(() => {
      elapsedSec = Math.floor((Date.now() - t0) / 1000);
      if (elapsedSec >= MAX_RECORDING_SEC) {
        clearInterval(iv);
        void stopRecording();
      }
    }, 250);
    return () => clearInterval(iv);
  });

  async function testMic() {
    testingMic = true;
    await startRecording();
    setTimeout(() => { invoke("cancel_recording").catch(() => {}); }, 3000);
  }

  async function copyText(t: string) { await writeText(t).catch(() => {}); }
  async function repaste(t: string) {
    await writeText(t).catch(() => {});
    await new Promise((r) => setTimeout(r, 80));
    await invoke("paste_text").catch(() => {});
  }
  async function removeHistory(id: number) {
    await invoke("delete_history", { id }).catch(() => {});
    history = await invoke<HistoryEntry[]>("get_history").catch(() => history);
  }
  async function clearHistory() {
    await invoke("clear_history").catch(() => {});
    history = [];
  }
  async function toggleAutostart() {
    autostartEnabled = !autostartEnabled;
    try {
      if (autostartEnabled) await autostartEnable(); else await autostartDisable();
    } catch (e) {
      autostartEnabled = !autostartEnabled;
      errorMsg = `Autostart failed: ${e}`;
    }
  }

  async function persist(st: Settings, key: string) {
    if (st.hotkey !== activeHotkey) {
      const prev = activeHotkey;
      try {
        if (prev) await unregister(prev).catch(() => {});
        await register(st.hotkey, shortcutHandler);
        activeHotkey = st.hotkey;
      } catch (e) {
        if (prev) {
          try { await register(prev, shortcutHandler); activeHotkey = prev; }
          catch { activeHotkey = ""; }
        }
        errorMsg = `'${st.hotkey}' not recognised (${e}) — reverted.`;
        hotkey = activeHotkey;
        return;
      }
    }
    if (st.hotkey_mode !== activeHotkeyMode) activeHotkeyMode = st.hotkey_mode as "toggle" | "hold";
    await invoke("save_settings", { settings: st }).catch((e) => { errorMsg = String(e); });
    await invoke("save_api_key", { key }).catch((e) => { errorMsg = String(e); });
    if (st.backend === "local" && st.active_model !== warmedModel && models.find((m) => m.id === st.active_model)?.downloaded) {
      warmedModel = st.active_model;
      invoke("warm_model", { modelId: st.active_model }).catch(() => {});
    }
  }

  // Autosave: any settings change persists (debounced). No Save/Cancel bar.
  $effect(() => {
    const st: Settings = {
      hotkey, hotkey_mode: hotkeyMode, language, backend,
      active_model: activeModel, mic_device: micDevice,
      cleanup_enabled: cleanupEnabled, cleanup_style: cleanupStyle,
      custom_prompt: customPrompt, noise_gate: noiseGate,
      vad_threshold: vadThreshold, restore_clipboard: restoreClipboard,
    };
    const key = apiKey;
    if (!settingsLoaded) return;
    const t = setTimeout(() => void persist(st, key), 500);
    return () => clearTimeout(t);
  });

  async function startDownload(modelId: string) {
    downloadError = "";
    try {
      await invoke("download_model", { modelId });
    } catch (e) {
      if (String(e) !== "Cancelled") downloadError = String(e);
    }
  }

  async function cancelDownload() { await invoke("cancel_download"); }

  async function deleteModel(modelId: string) {
    await invoke("delete_model", { modelId });
    await loadModels();
  }

  function formatBytes(bytes: number): string {
    if (bytes === 0) return "0 B";
    const gb = bytes / 1_073_741_824;
    if (gb >= 1) return gb.toFixed(1) + " GB";
    const mb = bytes / 1_048_576;
    if (mb >= 1) return mb.toFixed(0) + " MB";
    return (bytes / 1024).toFixed(0) + " KB";
  }

  function progressPct(downloaded: number, total: number): number {
    if (!total) return 0;
    return Math.round((downloaded / total) * 100);
  }

  let activeModelDownloaded = $derived(
    models.find((m) => m.id === activeModel)?.downloaded ?? false
  );
  let localReady = $derived(backend === "local" && activeModelDownloaded);
  let groqReady = $derived(backend === "groq" && !!apiKey);
  let canRecord = $derived(localReady || groqReady);

  function formatHotkey(s: string): string[] {
    return s.split("+").map((p) => p.trim()).filter(Boolean);
  }

  let capturingHotkey = $state(false);

  function captureKeydown(e: KeyboardEvent) {
    if (!capturingHotkey) return;
    e.preventDefault();
    e.stopPropagation();
    if (e.key === "Escape") {
      capturingHotkey = false;
      return;
    }
    const parts: string[] = [];
    if (e.ctrlKey) parts.push("Ctrl");
    if (e.altKey) parts.push("Alt");
    if (e.shiftKey) parts.push("Shift");
    if (e.metaKey) parts.push("Super");
    const k = e.key;
    // Ignore pure modifier presses — wait for a real key
    if (["Control", "Alt", "Shift", "Meta", "OS"].includes(k)) return;
    let main: string;
    if (k === " ") main = "Space";
    else if (k.length === 1) main = k.toUpperCase();
    else main = k.charAt(0).toUpperCase() + k.slice(1); // Enter, Tab, F1, ArrowUp…
    parts.push(main);
    hotkey = parts.join("+");
    capturingHotkey = false;
  }

  function startCapture() {
    errorMsg = "";
    capturingHotkey = true;
  }
</script>

<svelte:window on:keydown={captureKeydown} />

<main>
  <header class="topbar">
    <div class="brand">
      <div class="brand-mark">
        <Mic size={14} strokeWidth={2.4} />
      </div>
      <div class="brand-text">
        <span class="brand-name">Yap</span>
        <span class="brand-sub">Voice → text</span>
      </div>
    </div>
    <div class="topbar-actions">
      <button
        class="icon-btn {showSettings ? 'is-active' : ''}"
        onclick={() => (showSettings = !showSettings)}
        title="Settings"
        aria-label="Settings"
      >
        {#if showSettings}
          <ArrowLeft size={15} strokeWidth={2} />
        {:else}
          <Settings size={15} strokeWidth={2} />
        {/if}
      </button>
      <button
        class="icon-btn"
        onclick={() => win?.hide()}
        title="Hide to tray"
        aria-label="Hide"
      >
        <Minus size={15} strokeWidth={2.4} />
      </button>
    </div>
  </header>

  {#if !showSettings}
    <section class="hero {status}" class:disabled={!canRecord} class:idle={status === 'idle'}>
      <div class="hero-glow"></div>

      <div class="hero-icon">
        {#if status === "recording"}
          <div class="wave">
            {#each [0.7, 1.15, 0.85, 1.3, 0.6] as m}
              <span style="transform: scaleY({Math.max(0.15, (levelPct / 100) * m * 1.6)})"></span>
            {/each}
          </div>
        {:else if status === "transcribing"}
          <LoaderCircle size={26} strokeWidth={2.2} class="spin" />
        {:else if status === "done"}
          <CircleCheck size={26} strokeWidth={2} />
        {:else if status === "error"}
          <CircleAlert size={26} strokeWidth={2} />
        {:else}
          <Mic size={26} strokeWidth={2} />
        {/if}
      </div>

      <div class="hero-text">
        <div class="hero-title">{statusLabel[status]}</div>
        <div class="hero-sub">{statusSubtitle[status]}</div>
      </div>

      {#if status === "idle" && activeHotkey}
        <div class="kbd-row">
          {#each formatHotkey(activeHotkey) as key, i}
            {#if i > 0}<span class="kbd-plus">+</span>{/if}
            <kbd>{key}</kbd>
          {/each}
        </div>
      {/if}
    </section>

    {#if !canRecord}
      <div class="notice">
        <div class="notice-body">
          <strong>Finish setup to start dictating</strong>
          <div class="onboard-steps">
            <span class="step" class:done={backend === "groq" ? !!apiKey : activeModelDownloaded}>
              {#if (backend === "groq" ? !!apiKey : activeModelDownloaded)}<Check size={12} strokeWidth={3} />{:else}<Circle size={12} strokeWidth={2.2} />{/if}
              {backend === "groq" ? "Add your Groq API key" : "Download a local model"}
            </span>
            <span class="step" class:done={!!activeHotkey}>
              {#if activeHotkey}<Check size={12} strokeWidth={3} />{:else}<Circle size={12} strokeWidth={2.2} />{/if}
              Hotkey registered
            </span>
            <span class="step"><Circle size={12} strokeWidth={2.2} /> Press the hotkey and speak</span>
          </div>
        </div>
        <button class="notice-cta" onclick={() => (showSettings = true)}>
          Open settings
        </button>
      </div>
    {/if}

    {#if transcript}
      <div class="transcript">
        <div class="transcript-head">
          <span class="transcript-label">Last transcript</span>
          <div class="transcript-tags">
            {#if cleanupEnabled && apiKey}
              <span class="transcript-badge"><Wand2 size={10} strokeWidth={2.4} /> Polished</span>
            {/if}
            <span class="transcript-meta">{transcript.trim().split(/\s+/).filter(Boolean).length} words · {transcript.length} chars</span>
          </div>
        </div>
        <div class="transcript-body">{transcript}</div>
        <div class="transcript-actions">
          <button class="btn btn-primary-sm" onclick={() => copyText(transcript)}><Copy size={11} strokeWidth={2.4} /> Copy</button>
          <button class="btn btn-ghost" onclick={() => repaste(transcript)}><RotateCcw size={11} strokeWidth={2.2} /> Paste again</button>
        </div>
      </div>
    {/if}

    {#if history.length}
      <div class="history">
        <div class="transcript-head">
          <span class="transcript-label"><History size={13} strokeWidth={2.2} /> History</span>
          <button class="btn btn-icon btn-delete" title="Clear history" aria-label="Clear history" onclick={clearHistory}><Trash2 size={12} strokeWidth={2} /></button>
        </div>
        {#each history.slice(0, 8) as h (h.id)}
          <div class="history-row">
            <span class="history-text">{h.text}</span>
            <span class="history-actions">
              <button class="btn btn-icon" title="Copy" aria-label="Copy transcript" onclick={() => copyText(h.text)}><Copy size={12} strokeWidth={2.2} /></button>
              <button class="btn btn-icon" title="Paste again" aria-label="Paste transcript again" onclick={() => repaste(h.text)}><RotateCcw size={12} strokeWidth={2.2} /></button>
              <button class="btn btn-icon btn-delete" title="Delete" aria-label="Delete transcript" onclick={() => removeHistory(h.id)}><Trash2 size={12} strokeWidth={2} /></button>
            </span>
          </div>
        {/each}
      </div>
    {/if}

    {#if errorMsg && status === "error"}
      <div class="err">
        <CircleAlert size={13} strokeWidth={2.2} />
        <span>{errorMsg}</span>
      </div>
    {/if}
  {:else}
    <section class="settings">
      <div class="setting-block">
        <div class="block-head">
          <span class="block-title">Backend</span>
          <span class="block-hint">Where audio gets transcribed</span>
        </div>
        <div class="segmented">
          <button
            class="seg-btn {backend === 'groq' ? 'is-active' : ''}" aria-pressed={backend === "groq"}
            onclick={() => (backend = "groq")}
          >
            <Cloud size={14} strokeWidth={2} />
            <span>Groq</span>
            <em>cloud</em>
          </button>
          <button
            class="seg-btn {backend === 'local' ? 'is-active' : ''}" aria-pressed={backend === "local"}
            onclick={() => (backend = "local")}
          >
            <HardDrive size={14} strokeWidth={2} />
            <span>Local</span>
            <em>on-device</em>
          </button>
        </div>
      </div>

      {#if backend === "groq"}
        <div class="setting-block alt">
          <div class="block-head">
            <span class="block-title"><KeyRound size={12} strokeWidth={2.2} /> Groq API key</span>
            <a class="block-link" href="https://console.groq.com/keys" target="_blank" rel="noreferrer">Get one ↗</a>
          </div>
          <input
            type="password"
            bind:value={apiKey}
            placeholder="gsk_…"
            autocomplete="off"
            class="input"
          />
        </div>
      {:else}
        <div class="setting-block">
          <div class="block-head">
            <span class="block-title"><Sparkles size={12} strokeWidth={2.2} /> Models</span>
            <span class="block-hint">Stored in app data folder</span>
          </div>

          {#if downloadError}
            <div class="err">
              <CircleAlert size={13} strokeWidth={2.2} />
              <span>{downloadError}</span>
            </div>
          {/if}

          <div class="model-list">
            {#each models as model (model.id)}
              {@const isDownloading = downloadingModelId === model.id}
              {@const isActive = activeModel === model.id}
              <div class="model-card" class:is-active={isActive && model.downloaded} class:is-downloading={isDownloading}>
                <div class="model-info">
                  <div class="model-name-row">
                    <span class="model-name">{model.label}</span>
                    {#if model.recommended}
                      <span class="badge badge-recommended" title="Recommended">
                        <Sparkles size={9} strokeWidth={2.4} /> Best
                      </span>
                    {/if}
                    {#if isActive && model.downloaded}
                      <span class="badge badge-active">
                        <Check size={9} strokeWidth={3} /> In use
                      </span>
                    {:else if model.downloaded}
                      <span class="badge badge-ready">Ready</span>
                    {/if}
                  </div>
                  <div class="model-meta">{formatBytes(model.size_bytes)}</div>

                  {#if isDownloading && downloadProgress}
                    <div class="progress-wrap">
                      <div class="progress-track">
                        <div
                          class="progress-fill"
                          style="width: {progressPct(downloadProgress.downloaded, downloadProgress.total)}%"
                        ></div>
                      </div>
                      <span class="progress-label">
                        {progressPct(downloadProgress.downloaded, downloadProgress.total)}%
                        · {formatBytes(downloadProgress.downloaded)} / {formatBytes(downloadProgress.total)}
                      </span>
                    </div>
                  {/if}
                </div>

                <div class="model-actions">
                  {#if isDownloading}
                    <button class="btn btn-danger" onclick={cancelDownload}>
                      <X size={11} strokeWidth={2.4} />
                      Cancel
                    </button>
                  {:else if model.downloaded}
                    {#if !isActive}
                      <button class="btn btn-primary-sm" onclick={() => (activeModel = model.id)}>
                        Use
                      </button>
                    {/if}
                    <button
                      class="btn btn-icon btn-delete"
                      onclick={() => deleteModel(model.id)}
                      title="Delete model"
                      aria-label="Delete model"
                    >
                      <Trash2 size={12} strokeWidth={2} />
                    </button>
                  {:else}
                    <button
                      class="btn btn-ghost"
                      onclick={() => startDownload(model.id)}
                      disabled={!!downloadingModelId}
                    >
                      <Download size={11} strokeWidth={2.2} />
                      Download
                    </button>
                  {/if}
                </div>
              </div>
            {/each}
          </div>
        </div>
      {/if}

      <div class="setting-block">
        <div class="block-head">
          <span class="block-title"><Globe size={12} strokeWidth={2.2} /> Language</span>
          <span class="block-hint">Blank = auto-detect</span>
        </div>
        <select bind:value={language} class="input" aria-label="Language">
          {#each LANGUAGES as [code, label]}
            <option value={code}>{label}{code ? ` (${code})` : ""}</option>
          {/each}
        </select>
      </div>

      <div class="setting-block alt">
        <div class="block-head">
          <span class="block-title"><Wand2 size={12} strokeWidth={2.2} /> Smart cleanup</span>
          <span class="block-hint">Polish transcripts with AI</span>
        </div>
        <button
          type="button"
          class="cleanup-toggle"
          class:is-on={cleanupEnabled}
          role="switch" aria-checked={cleanupEnabled}
          onclick={() => (cleanupEnabled = !cleanupEnabled)}
          disabled={!apiKey}
          title={apiKey ? "Toggle smart cleanup" : "Add a Groq API key to enable cleanup"}
        >
          <div class="cleanup-toggle-text">
            <span class="cleanup-toggle-title">
              {cleanupEnabled ? "On — fillers stripped, formatted" : "Off — raw transcript"}
            </span>
            <span class="cleanup-toggle-sub">
              {apiKey
                ? "Removes um/uh/like, fixes typos, adds punctuation."
                : "Requires a Groq API key."}
            </span>
          </div>
          <span class="switch" aria-hidden="true">
            <span class="switch-knob"></span>
          </span>
        </button>
        {#if cleanupEnabled}
          <select bind:value={cleanupStyle} class="input" aria-label="Cleanup style">
            <option value="polished">Polished transcript</option>
            <option value="meeting">Meeting notes</option>
            <option value="email">Email draft</option>
            <option value="code">Code / ticket note</option>
            <option value="custom">Custom prompt…</option>
          </select>
          {#if cleanupStyle === "custom"}
            <textarea bind:value={customPrompt} class="input" rows="3" placeholder="Instructions for the cleanup model…" aria-label="Custom cleanup prompt"></textarea>
          {/if}
        {/if}
      </div>

      <div class="setting-block">
        <div class="block-head">
          <span class="block-title"><Mic size={12} strokeWidth={2.2} /> Audio</span>
          <span class="block-hint">Microphone & sensitivity</span>
        </div>
        <select bind:value={micDevice} class="input" aria-label="Microphone">
          <option value="">Default microphone</option>
          {#each devices as d}<option value={d}>{d}</option>{/each}
        </select>
        <div class="mic-test">
          <button class="btn btn-ghost" onclick={testMic} disabled={testingMic || status === "recording"}>
            {testingMic ? "Listening… speak now" : "Test microphone"}
          </button>
          <div class="meter" aria-hidden="true"><div class="meter-fill" style="width: {levelPct}%"></div></div>
        </div>
        <div class="slider-label">Noise gate <span>{Math.round(noiseGate * 1000) / 10}%</span></div>
        <input type="range" min="0" max="0.05" step="0.001" bind:value={noiseGate} aria-label="Noise gate" />
        <div class="slider-label">Silence trim <span>{Math.round(vadThreshold * 1000) / 10}%</span></div>
        <input type="range" min="0" max="0.1" step="0.005" bind:value={vadThreshold} aria-label="Silence trim threshold" />
      </div>

      <div class="setting-block alt">
        <div class="block-head">
          <span class="block-title"><Sparkles size={12} strokeWidth={2.2} /> Startup & clipboard</span>
          <span class="block-hint">Background behaviour</span>
        </div>
        <button type="button" class="cleanup-toggle" class:is-on={autostartEnabled} role="switch" aria-checked={autostartEnabled} onclick={toggleAutostart}>
          <div class="cleanup-toggle-text">
            <span class="cleanup-toggle-title">{autostartEnabled ? "Launch at login — on" : "Launch at login — off"}</span>
            <span class="cleanup-toggle-sub">Yap starts hidden in the tray when you log in.</span>
          </div>
          <span class="switch" aria-hidden="true"><span class="switch-knob"></span></span>
        </button>
        <button type="button" class="cleanup-toggle" class:is-on={restoreClipboard} role="switch" aria-checked={restoreClipboard} onclick={() => (restoreClipboard = !restoreClipboard)}>
          <div class="cleanup-toggle-text">
            <span class="cleanup-toggle-title">{restoreClipboard ? "Restore previous clipboard — on" : "Restore previous clipboard — off"}</span>
            <span class="cleanup-toggle-sub">Your copied text comes back after dictation pastes.</span>
          </div>
          <span class="switch" aria-hidden="true"><span class="switch-knob"></span></span>
        </button>
      </div>

      <div class="setting-block">
        <div class="block-head">
          <span class="block-title"><Keyboard size={12} strokeWidth={2.2} /> Hotkey</span>
          <span class="block-hint">Global shortcut</span>
        </div>
        <button
          type="button"
          class="input hotkey-capture"
          class:is-capturing={capturingHotkey}
          onclick={startCapture}
          onfocusout={() => (capturingHotkey = false)}
          title="Click, then press your shortcut"
        >
          {#if capturingHotkey}
            <span class="hotkey-prompt">Press your combination... (Esc to cancel)</span>
          {:else}
            <span class="kbd-row" style="margin: 0;">
              {#each formatHotkey(hotkey) as key, i}
                {#if i > 0}<span class="kbd-plus">+</span>{/if}
                <kbd>{key}</kbd>
              {/each}
            </span>
          {/if}
        </button>
        <div class="segmented" style="margin-top: 10px;">
          <button
            class="seg-btn {hotkeyMode === 'toggle' ? 'is-active' : ''}" aria-pressed={hotkeyMode === "toggle"}
            onclick={() => (hotkeyMode = "toggle")}
          >
            <span>Tap</span>
            <em>press to start / stop</em>
          </button>
          <button
            class="seg-btn {hotkeyMode === 'hold' ? 'is-active' : ''}" aria-pressed={hotkeyMode === "hold"}
            onclick={() => (hotkeyMode = "hold")}
          >
            <span>Hold</span>
            <em>push-to-talk</em>
          </button>
        </div>
      </div>

      {#if errorMsg}
        <div class="err">
          <CircleAlert size={13} strokeWidth={2.2} />
          <span>{errorMsg}</span>
        </div>
      {/if}

      <div class="settings-actions">
        <span class="saved-hint"><Check size={13} strokeWidth={2.4} /> Changes save automatically</span>
      </div>
    </section>
  {/if}

  <footer class="tray-hint">Closing this window hides Yap to the system tray</footer>
</main>

<style>

  :global(html, body) {
    margin: 0;
    padding: 0;
    background: var(--ink);
    background-image:
      radial-gradient(circle at 1px 1px, rgba(252, 243, 0, 0.10) 1.2px, transparent 0);
    background-size: 20px 20px;
    color: var(--yellow);
    font-family: var(--font-sans);
    font-weight: 500;
    -webkit-font-smoothing: antialiased;
    -moz-osx-font-smoothing: grayscale;
    height: 100%;
  }

  main {
    padding: 20px;
    display: flex;
    flex-direction: column;
    gap: 16px;
    min-height: 100vh;
    animation: appEnter 0.5s var(--ease);
  }
  @keyframes appEnter {
    from { opacity: 0; transform: translateY(4px); }
    to { opacity: 1; transform: translateY(0); }
  }

  /* ---------- Top bar ---------- */
  .topbar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 2px 4px 6px;
  }
  .brand { display: flex; align-items: center; gap: 13px; }
  .brand-mark {
    width: 42px; height: 42px;
    display: grid; place-items: center;
    border-radius: 13px;
    background: var(--yellow);
    color: var(--ink);
    border: 3px solid var(--yellow);
    box-shadow: 3px 3px 0 black;
    transform: rotate(-5deg);
    transition: transform 0.25s var(--bounce);
  }
  .brand-mark :global(svg) { width: 22px; height: 22px; }
  .brand-mark:hover { transform: rotate(5deg) scale(1.08); }
  .brand-text { display: flex; flex-direction: column; line-height: 1; }
  .brand-name {
    font-family: var(--font-display);
    font-size: 30px;
    font-weight: 400;
    color: var(--yellow);
    letter-spacing: 0.5px;
    line-height: 1;
  }
  .brand-sub {
    font-size: 11px;
    font-weight: 800;
    color: var(--yellow);
    opacity: 0.55;
    margin-top: 5px;
    letter-spacing: 1.4px;
    text-transform: uppercase;
  }
  .topbar-actions { display: flex; gap: 9px; }

  .icon-btn {
    background: var(--yellow);
    border: 2.5px solid var(--yellow);
    cursor: pointer;
    width: 40px; height: 40px;
    border-radius: 12px;
    display: grid; place-items: center;
    color: var(--ink);
    transition: all 0.18s var(--bounce);
    box-shadow: 3px 3px 0 black;
  }
  .icon-btn :global(svg) { width: 18px; height: 18px; }
  .icon-btn:hover {
    transform: translate(-1px, -1px);
    box-shadow: 4px 4px 0 black;
  }
  .icon-btn:active {
    transform: translate(1px, 1px);
    box-shadow: 1px 1px 0 black;
  }
  .icon-btn.is-active {
    background: var(--blue);
    border-color: var(--blue);
    color: white;
    box-shadow: 3px 3px 0 var(--blue);
  }

  /* ---------- Hero status card ---------- */
  .hero {
    position: relative;
    overflow: hidden;
    display: flex;
    align-items: center;
    gap: 16px;
    padding: 24px 22px;
    background: var(--yellow);
    border: 3px solid var(--yellow);
    border-radius: 22px;
    color: var(--ink);
    box-shadow: 6px 6px 0 rgba(252, 243, 0, 0.25);
    transition:
      background 0.4s var(--ease),
      color 0.4s var(--ease),
      transform 0.3s var(--bounce),
      box-shadow 0.3s var(--bounce);
    animation: heroEnter 0.6s var(--bounce) both;
  }
  @keyframes heroEnter {
    from { opacity: 0; transform: translateY(10px) scale(0.94); }
    to { opacity: 1; transform: translateY(0) scale(1); }
  }
  .hero-glow { display: none; }
  .hero.recording {
    background: var(--blue);
    border-color: var(--blue);
    color: white;
    box-shadow: 6px 6px 0 rgba(5, 142, 217, 0.3);
  }
  .hero.transcribing {
    background: var(--yellow-soft);
    border-color: var(--yellow-soft);
    color: var(--ink);
  }
  .hero.done {
    background: var(--blue);
    border-color: var(--blue);
    color: white;
    box-shadow: 6px 6px 0 rgba(5, 142, 217, 0.3);
  }
  .hero.error {
    background: #ff5b5b;
    border-color: #ff5b5b;
    color: white;
  }
  .hero.disabled { opacity: 0.92; }

  .hero-icon {
    position: relative;
    width: 64px; height: 64px;
    border-radius: 18px;
    display: grid; place-items: center;
    color: var(--ink);
    background: white;
    border: 3px solid var(--ink);
    box-shadow: 3px 3px 0 var(--ink);
    flex-shrink: 0;
    z-index: 1;
    transform: rotate(-3deg);
  }
  .hero-icon :global(svg) { width: 30px; height: 30px; }
  .hero.recording .hero-icon {
    color: var(--blue);
    background: var(--yellow);
    animation: bounceIcon 1.2s var(--bounce) infinite;
  }
  .hero.transcribing .hero-icon { color: var(--ink); background: white; }
  .hero.done .hero-icon { color: var(--ink); background: var(--yellow); }
  .hero.error .hero-icon { color: #ff5b5b; background: white; }

  @keyframes bounceIcon {
    0%, 100% { transform: rotate(-4deg) translateY(0); }
    50% { transform: rotate(4deg) translateY(-3px); }
  }
  .hero.idle .hero-icon {
    animation: breathe 2.6s var(--bounce) infinite;
  }
  @keyframes breathe {
    0%, 100% { transform: rotate(-3deg) scale(1); }
    50% { transform: rotate(3deg) scale(1.05); }
  }

  :global(.spin) { animation: spin 0.9s linear infinite; }
  @keyframes spin { to { transform: rotate(360deg); } }

  .wave {
    display: flex; align-items: center; gap: 3px; height: 22px;
  }
  .wave span {
    width: 4px; border-radius: 99px;
    background: var(--blue);
    animation: wave 1s ease-in-out infinite;
  }
  .wave span:nth-child(1) { height: 40%; animation-delay: -0.4s; }
  .wave span:nth-child(2) { height: 75%; animation-delay: -0.2s; }
  .wave span:nth-child(3) { height: 100%; animation-delay: 0s; }
  .wave span:nth-child(4) { height: 70%; animation-delay: -0.3s; }
  .wave span:nth-child(5) { height: 45%; animation-delay: -0.1s; }
  @keyframes wave {
    0%, 100% { transform: scaleY(0.5); }
    50% { transform: scaleY(1); }
  }

  .hero-text {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .hero-title {
    font-family: var(--font-display);
    font-size: 28px;
    font-weight: 400;
    color: inherit;
    letter-spacing: 0.4px;
    line-height: 1;
  }
  .hero-sub {
    font-size: 13.5px;
    color: inherit;
    opacity: 0.78;
    font-weight: 600;
  }

  .kbd-row {
    display: flex; align-items: center; gap: 4px;
    flex-shrink: 0;
  }
  .kbd-plus {
    color: var(--ink);
    opacity: 0.55;
    font-size: 11px;
    font-weight: 800;
  }
  kbd {
    display: inline-flex; align-items: center; justify-content: center;
    min-width: 32px; height: 32px;
    padding: 0 10px;
    background: white;
    border: 2.5px solid var(--ink);
    border-radius: 9px;
    font-family: var(--font-sans);
    font-size: 12px;
    font-weight: 800;
    color: var(--ink);
    box-shadow: 2px 2px 0 var(--ink);
    letter-spacing: 0.3px;
    text-transform: uppercase;
    transition: transform 0.18s var(--bounce), box-shadow 0.18s var(--bounce);
    animation: kbdEnter 0.5s var(--bounce) both;
  }
  .kbd-row:hover kbd {
    transform: translate(-1px, -1px);
    box-shadow: 3px 3px 0 var(--ink);
  }
  .kbd-row kbd:nth-child(1) { animation-delay: 0.05s; }
  .kbd-row kbd:nth-child(3) { animation-delay: 0.10s; }
  .kbd-row kbd:nth-child(5) { animation-delay: 0.15s; }
  @keyframes kbdEnter {
    from { opacity: 0; transform: translateY(-3px); }
    to { opacity: 1; transform: translateY(0); }
  }

  /* ---------- Notice / Error ---------- */
  .notice {
    display: flex;
    align-items: center;
    gap: 13px;
    padding: 14px 16px;
    background: white;
    border: 3px solid white;
    border-radius: 16px;
    box-shadow: 4px 4px 0 rgba(255, 255, 255, 0.2);
    color: var(--ink);
    font-size: 13px;
    line-height: 1.4;
    animation: noticeEnter 0.55s var(--bounce) 0.15s both;
  }
  @keyframes noticeEnter {
    from { opacity: 0; transform: translateY(6px) scale(0.96); }
    to { opacity: 1; transform: translateY(0) scale(1); }
  }
  .notice-icon {
    width: 34px; height: 34px;
    border-radius: 10px;
    display: grid; place-items: center;
    background: var(--yellow);
    border: 2.5px solid var(--ink);
    color: var(--ink);
    flex-shrink: 0;
  }
  .notice-body { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 2px; }
  .notice-body strong { color: var(--ink); font-weight: 800; font-size: 13px; }
  .notice-body span { color: var(--ink); opacity: 0.65; font-size: 12.5px; font-weight: 500; }
  .notice-cta {
    background: var(--ink);
    border: 2.5px solid var(--ink);
    color: var(--yellow);
    border-radius: 10px;
    padding: 9px 15px;
    font-family: inherit;
    font-size: 12.5px;
    font-weight: 700;
    cursor: pointer;
    flex-shrink: 0;
    box-shadow: 2px 2px 0 var(--ink);
    transition: transform 0.18s var(--bounce), box-shadow 0.18s var(--bounce);
  }
  .notice-cta:hover {
    transform: translate(-1px, -1px);
    box-shadow: 3px 3px 0 var(--ink);
  }
  .notice-cta:active {
    transform: translate(1px, 1px);
    box-shadow: 1px 1px 0 var(--ink);
  }

  .err {
    display: flex;
    align-items: center;
    gap: 9px;
    padding: 12px 15px;
    background: #ff5b5b;
    border: 2.5px solid #ff5b5b;
    border-radius: 13px;
    color: white;
    font-size: 12.5px;
    font-weight: 700;
    line-height: 1.4;
  }

  /* ---------- Transcript ---------- */
  .transcript {
    display: flex; flex-direction: column; gap: 10px;
    padding: 16px 18px;
    background: white;
    border: 3px solid white;
    border-radius: 16px;
    animation: heroEnter 0.6s var(--bounce);
  }
  .transcript-head {
    display: flex; justify-content: space-between; align-items: center;
    padding-bottom: 9px;
    border-bottom: 2px dashed rgba(35, 30, 23, 0.25);
  }
  .transcript-label {
    font-family: var(--font-display);
    font-size: 16px; font-weight: 400;
    color: var(--ink);
    letter-spacing: 0.4px;
  }
  .transcript-meta {
    font-size: 11px;
    font-weight: 800;
    color: white;
    background: var(--blue);
    border: 2px solid var(--ink);
    padding: 3px 11px;
    border-radius: 99px;
    font-variant-numeric: tabular-nums;
  }
  .transcript-body {
    font-size: 14px;
    line-height: 1.6;
    color: var(--ink);
    font-weight: 500;
    white-space: pre-wrap;
    word-break: break-word;
  }

  /* ---------- Cleanup toggle ---------- */
  .cleanup-toggle {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 14px;
    width: 100%;
    padding: 14px 16px;
    background: white;
    border: 2.5px solid var(--ink);
    border-radius: 13px;
    cursor: pointer;
    font-family: inherit;
    text-align: left;
    box-shadow: 3px 3px 0 var(--ink);
    transition: transform 0.18s var(--bounce), box-shadow 0.18s var(--bounce), background 0.2s;
  }
  .cleanup-toggle:hover:not(:disabled) {
    transform: translate(-1px, -1px);
    box-shadow: 4px 4px 0 var(--ink);
  }
  .cleanup-toggle:disabled { opacity: 0.55; cursor: not-allowed; }
  .cleanup-toggle.is-on {
    background: var(--blue);
    color: white;
  }
  .cleanup-toggle-text { display: flex; flex-direction: column; gap: 3px; min-width: 0; }
  .cleanup-toggle-title {
    font-size: 13.5px;
    font-weight: 800;
    color: inherit;
  }
  .cleanup-toggle.is-on .cleanup-toggle-title { color: white; }
  .cleanup-toggle:not(.is-on) .cleanup-toggle-title { color: var(--ink); }
  .cleanup-toggle-sub {
    font-size: 11.5px;
    font-weight: 600;
    opacity: 0.7;
    color: inherit;
  }
  .switch {
    flex-shrink: 0;
    position: relative;
    width: 44px; height: 26px;
    border: 2.5px solid var(--ink);
    border-radius: 99px;
    background: var(--warm-soft);
    transition: background 0.2s;
  }
  .cleanup-toggle.is-on .switch { background: var(--yellow); border-color: var(--ink); }
  .switch-knob {
    position: absolute;
    top: 1.5px; left: 1.5px;
    width: 18px; height: 18px;
    border-radius: 50%;
    background: var(--ink);
    transition: transform 0.22s var(--bounce);
  }
  .cleanup-toggle.is-on .switch-knob { transform: translateX(18px); }

  /* Transcript polish badge */
  .transcript-tags { display: flex; align-items: center; gap: 6px; }
  .transcript-badge {
    display: inline-flex; align-items: center; gap: 4px;
    font-size: 10.5px;
    font-weight: 800;
    color: white;
    background: var(--ink);
    border: 2px solid var(--ink);
    padding: 3px 9px;
    border-radius: 99px;
    letter-spacing: 0.4px;
    text-transform: uppercase;
  }
  .transcript-badge :global(svg) { width: 11px; height: 11px; }

  /* ---------- Settings ---------- */
  .settings {
    display: flex;
    flex-direction: column;
    gap: 16px;
    padding: 4px 2px;
    overflow-y: auto;
    max-height: calc(100vh - 90px);
  }
  .settings::-webkit-scrollbar { width: 10px; }
  .settings::-webkit-scrollbar-track { background: transparent; }
  .settings::-webkit-scrollbar-thumb {
    background: var(--yellow);
    border-radius: 99px;
  }

  .setting-block {
    display: flex;
    flex-direction: column;
    gap: 12px;
    padding: 18px 18px;
    background: white;
    border: 3px solid white;
    border-radius: 18px;
    animation: heroEnter 0.55s var(--bounce) both;
  }
  .setting-block.alt { background: var(--yellow); border-color: var(--yellow); }
  .setting-block:nth-of-type(1) { animation-delay: 0.02s; }
  .setting-block:nth-of-type(2) { animation-delay: 0.07s; }
  .setting-block:nth-of-type(3) { animation-delay: 0.12s; }
  .setting-block:nth-of-type(4) { animation-delay: 0.17s; }

  .block-head {
    display: flex; align-items: center; justify-content: space-between;
    gap: 8px;
  }
  .block-title {
    display: inline-flex; align-items: center; gap: 8px;
    font-family: var(--font-display);
    font-size: 18px; font-weight: 400;
    color: var(--ink);
    letter-spacing: 0.4px;
  }
  .block-title :global(svg) { color: var(--ink); width: 16px; height: 16px; }
  .block-hint {
    font-size: 12px;
    font-weight: 700;
    color: var(--ink);
    opacity: 0.55;
  }
  .block-link {
    font-size: 12.5px;
    font-weight: 800;
    color: var(--blue);
    text-decoration: none;
    border-bottom: 2px solid var(--blue);
    padding-bottom: 1px;
  }
  .block-link:hover { color: var(--ink); border-color: var(--ink); }

  /* Segmented control */
  .segmented {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 8px;
  }
  .seg-btn {
    display: inline-flex; align-items: center; justify-content: center;
    gap: 9px;
    padding: 14px 12px;
    border: 2.5px solid var(--ink);
    border-radius: 13px;
    background: white;
    color: var(--ink);
    font-size: 14px;
    font-weight: 700;
    font-family: inherit;
    cursor: pointer;
    box-shadow: 3px 3px 0 var(--ink);
    transition: transform 0.18s var(--bounce), box-shadow 0.18s var(--bounce), background 0.15s;
  }
  .seg-btn :global(svg) { width: 16px; height: 16px; }
  .seg-btn em {
    font-style: normal;
    font-size: 10.5px;
    font-weight: 800;
    opacity: 0.6;
    letter-spacing: 0.7px;
    text-transform: uppercase;
  }
  .seg-btn:hover:not(.is-active) {
    transform: translate(-1px, -1px);
    box-shadow: 4px 4px 0 var(--ink);
  }
  .seg-btn.is-active {
    background: var(--ink);
    color: var(--yellow);
  }
  .seg-btn.is-active em { opacity: 0.7; }

  /* Inputs */
  .input {
    width: 100%;
    padding: 14px 16px;
    background: white;
    border: 2.5px solid var(--ink);
    border-radius: 12px;
    color: var(--ink);
    font-size: 14px;
    font-weight: 600;
    font-family: inherit;
    outline: none;
    box-shadow: 3px 3px 0 var(--ink);
    transition: transform 0.18s var(--bounce), box-shadow 0.18s var(--bounce);
  }
  .input:focus {
    transform: translate(-1px, -1px);
    box-shadow: 4px 4px 0 var(--blue);
    border-color: var(--blue);
  }
  .input::placeholder { color: var(--ink); opacity: 0.35; font-weight: 500; }

  .hotkey-capture {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    cursor: pointer;
    text-align: center;
    min-height: 48px;
  }
  .hotkey-capture.is-capturing {
    border-color: var(--blue);
    box-shadow: 4px 4px 0 var(--blue);
    transform: translate(-1px, -1px);
  }
  .hotkey-prompt {
    color: var(--ink);
    opacity: 0.75;
    font-weight: 600;
    font-size: 13px;
  }

  /* Model cards */
  .model-list {
    display: flex; flex-direction: column; gap: 10px;
  }
  .model-card {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 14px 16px;
    background: white;
    border: 2.5px solid var(--ink);
    border-radius: 14px;
    box-shadow: 3px 3px 0 var(--ink);
    transition: transform 0.18s var(--bounce), box-shadow 0.18s var(--bounce), background 0.2s;
    animation: heroEnter 0.5s var(--bounce) both;
  }
  .model-card:nth-child(1) { animation-delay: 0.04s; }
  .model-card:nth-child(2) { animation-delay: 0.09s; }
  .model-card:nth-child(3) { animation-delay: 0.14s; }
  .model-card:nth-child(4) { animation-delay: 0.19s; }
  .model-card:nth-child(5) { animation-delay: 0.24s; }
  .model-card:nth-child(6) { animation-delay: 0.29s; }
  .model-card:hover {
    transform: translate(-1px, -1px);
    box-shadow: 4px 4px 0 var(--ink);
  }
  .model-card.is-active {
    background: var(--yellow);
    box-shadow: 3px 3px 0 var(--blue);
  }
  .model-card.is-downloading {
    background: var(--blue);
    color: white;
  }
  .model-card.is-downloading .model-name,
  .model-card.is-downloading .model-meta { color: white; }
  .model-info { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 4px; }
  .model-name-row { display: flex; align-items: center; flex-wrap: wrap; gap: 6px; }
  .model-name {
    font-size: 14.5px; font-weight: 800;
    color: var(--ink);
    letter-spacing: -0.05px;
  }
  .model-meta {
    font-size: 12px;
    font-weight: 700;
    color: var(--ink);
    opacity: 0.55;
    font-variant-numeric: tabular-nums;
  }

  .badge {
    display: inline-flex; align-items: center; gap: 4px;
    font-size: 10.5px;
    font-weight: 800;
    padding: 4px 9px;
    border-radius: 999px;
    letter-spacing: 0.4px;
    text-transform: uppercase;
    border: 2px solid var(--ink);
  }
  .badge-recommended {
    color: var(--ink);
    background: var(--yellow);
  }
  .badge-active {
    color: white;
    background: var(--blue);
  }
  .badge-ready {
    color: var(--ink);
    background: white;
  }

  .progress-wrap { display: flex; flex-direction: column; gap: 6px; margin-top: 8px; }
  .progress-track {
    height: 12px;
    background: white;
    border: 2.5px solid var(--ink);
    border-radius: 99px;
    overflow: hidden;
  }
  .progress-fill {
    height: 100%;
    background: var(--yellow);
    border-radius: 99px;
    transition: width 0.2s ease;
  }
  .model-card.is-downloading .progress-track { background: var(--ink-2); }
  .progress-label {
    font-size: 12px;
    font-weight: 800;
    color: var(--yellow);
    font-variant-numeric: tabular-nums;
  }

  .model-actions {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-shrink: 0;
  }

  /* Buttons */
  .btn {
    display: inline-flex; align-items: center; justify-content: center;
    gap: 7px;
    padding: 10px 16px;
    border: 2.5px solid var(--ink);
    border-radius: 11px;
    font-size: 13px;
    font-weight: 800;
    font-family: inherit;
    cursor: pointer;
    box-shadow: 2px 2px 0 var(--ink);
    transition: transform 0.18s var(--bounce), box-shadow 0.18s var(--bounce), background 0.15s;
  }
  .btn :global(svg) { width: 14px; height: 14px; }
  .btn:hover:not(:disabled) {
    transform: translate(-1px, -1px);
    box-shadow: 3px 3px 0 var(--ink);
  }
  .btn:active:not(:disabled) {
    transform: translate(1px, 1px);
    box-shadow: 1px 1px 0 var(--ink);
  }
  .btn:disabled { opacity: 0.4; cursor: not-allowed; }

  .btn-ghost {
    background: var(--ink);
    color: var(--yellow);
  }
  .btn-primary-sm {
    background: var(--blue);
    color: white;
  }
  .btn-icon {
    padding: 6px;
    width: 36px; height: 36px;
    background: white;
    color: var(--ink);
  }
  .btn-delete:hover {
    color: white !important;
    background: #ff5b5b !important;
  }
  .btn-danger {
    background: #ff5b5b;
    color: white;
  }

  .btn-primary {
    padding: 14px 22px;
    background: var(--yellow);
    color: var(--ink);
    border-color: var(--yellow);
    font-family: var(--font-display);
    font-weight: 400;
    font-size: 16px;
    letter-spacing: 0.4px;
    border-radius: 13px;
    box-shadow: 4px 4px 0 rgba(252, 243, 0, 0.3);
  }
  .btn-primary :global(svg) { width: 16px; height: 16px; }
  .btn-primary:hover:not(:disabled) {
    transform: translate(-2px, -2px);
    box-shadow: 6px 6px 0 rgba(252, 243, 0, 0.4);
  }

  .btn-secondary {
    padding: 14px 22px;
    background: transparent;
    color: var(--yellow);
    border-color: var(--yellow);
    font-size: 14px;
    font-weight: 800;
    border-radius: 13px;
    box-shadow: 4px 4px 0 rgba(252, 243, 0, 0.2);
  }
  .btn-secondary:hover {
    transform: translate(-2px, -2px);
    box-shadow: 6px 6px 0 rgba(252, 243, 0, 0.3);
  }

  .settings-actions {
    display: flex;
    gap: 12px;
    justify-content: flex-end;
    padding-top: 6px;
  }

  /* New UI pieces */
  .onboard-steps { display: flex; flex-direction: column; gap: 5px; margin-top: 6px; }
  .onboard-steps .step { display: inline-flex; align-items: center; gap: 8px; font-size: 12.5px; color: var(--ink); opacity: 0.75; }
  .onboard-steps .step.done { opacity: 1; font-weight: 700; }
  .transcript-actions { display: flex; gap: 8px; }
  .history { display: flex; flex-direction: column; gap: 8px; padding: 16px 18px; background: white; border: 3px solid white; border-radius: 16px; animation: heroEnter 0.6s var(--bounce); }
  .history .transcript-label { display: inline-flex; align-items: center; gap: 7px; }
  .history-row { display: flex; align-items: center; gap: 10px; padding: 8px 0; border-top: 2px dashed rgba(35,30,23,0.18); }
  .history-text { flex: 1; min-width: 0; font-size: 13px; color: var(--ink); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .history-actions { display: inline-flex; gap: 5px; flex-shrink: 0; }
  .mic-test { display: flex; align-items: center; gap: 12px; }
  .meter { flex: 1; height: 14px; background: var(--warm-soft); border: 2.5px solid var(--ink); border-radius: 99px; overflow: hidden; }
  .meter-fill { height: 100%; background: var(--blue); transition: width 0.08s linear; }
  .slider-label { display: flex; justify-content: space-between; font-size: 12.5px; font-weight: 700; color: var(--ink); }
  .slider-label span { font-variant-numeric: tabular-nums; opacity: 0.65; }
  input[type="range"] { width: 100%; accent-color: var(--blue); }
  textarea.input { resize: vertical; min-height: 64px; }
  .saved-hint { display: inline-flex; align-items: center; gap: 7px; color: var(--yellow); font-size: 12.5px; font-weight: 700; opacity: 0.8; padding: 12px 4px; }

  /* Footer */
  .tray-hint {
    color: var(--yellow);
    opacity: 0.45;
    font-size: 11.5px;
    font-weight: 700;
    text-align: center;
    margin-top: auto;
    padding-top: 10px;
    letter-spacing: 0.2px;
  }
</style>

