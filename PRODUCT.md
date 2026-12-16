# Yap — product

Voice-to-text dictation for Linux, Windows, macOS. Press/hold a global hotkey,
speak, and the transcript is pasted into the focused app. Runs in the tray.

- **Users:** developers/writers who dictate short-to-medium text into existing apps.
- **Jobs:** capture anywhere via hotkey; transcribe via Groq (cloud) or local Whisper (offline); optionally polish with an LLM; paste.
- ** surfaces:** main settings window (`src/App.svelte`), transparent pill overlay (`src/Pill.svelte`), marketing page (`web/`).
- **Principles:** disappears into workflow; honest feedback (real mic level, timer, cancel); user's clipboard and API key are not ours to keep; settings save themselves.
