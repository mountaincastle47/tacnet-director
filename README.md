# TACNET DIRECTOR

A standalone, 100% pure-Rust tactical radio net simulator, real-time DSP mixer, and native Windows desktop GUI (`egui` / `eframe`) that generates infinite, causally coherent, non-looping multi-thread military radio chatter from modular user-supplied audio packs.

---

## Features

- **Native Windows Desktop GUI (No Console Window):** Double-click `tacnet-director.exe` to open a dark military HUD built with `eframe` / `egui` (`windows_subsystem = "windows"`), featuring live stereo VU meters, a `-1.5 dBFS` brickwall limiter indicator, a live-updating battle phase display, clickable numeric inputs (click any `%` or `dBFS` value to type exact numbers), active half-duplex thread status cards, and a zero-churn auto-scrolling comms log with customizable auto-clear line limits for multi-hour sessions.
- **Stateful Infinite Theater Director:**
  - Progresses organically across five battle phases (`1_SCREENING` → `2_CONTACT_ROE` → `3_HEAVY_SUPPORT` → `4_ATTRITION_BROKEN_ARROW` → `5_EVAC_HAMMERDOWN`) with pool-proportional phase weights, then executes a frequency-hop bridge and cycles cleanly into a new sector.
  - Runs `1–3` concurrent half-duplex exchange state machines that strictly preserve turn order and only switch threads at `allow_interleave_after == true` radio handoff pauses.
  - Enforces normalized **root-family callsign collision blocking** across `primary_callsigns` and per-turn `speaker_callsign` (while exempting HQ/TOC callsigns `overlord` and `goliath`).
  - Uses global cross-phase recency tracking, play-count fairness (shuffle-bag selection), organic adjacent-phase spillover, and natural inter-exchange breathing gaps with a seedable `ChaCha8Rng` so multi-hour sessions never feel repetitive and are reproducible on demand.
- **Lock-Free Real-Time Audio & DSP Engine:**
  - Direct Windows WASAPI output via `cpal 0.18` fed by a lock-free SPSC `ringbuf 0.5.2` (zero heap allocations, zero mutex locks, and zero I/O inside the audio callback), with a live **searchable Output Device Selector** (supports large 25+ device virtual/hardware setups, multi-channel endpoints, instant hot-switching, and persistent endpoint ID + name fallback across restarts).
  - Automatic 4-point Catmull-Rom cubic resampling from internal `48 kHz` DSP to any WASAPI mixer sample rate (`44.1 kHz`, `48 kHz`, `96 kHz`, `192 kHz`) plus clean mono/stereo/multi-channel routing.
  - Continuous band-limited pink/white RF receiver noise floor (`-60` to `-25 dBFS` + mute), per-exchange subtle biquad RF bandpass tilt (`260–3550 Hz`), `-6 dB` EAS alert tone attenuation (with live on/off toggle), authentic PTT/squelch SFX insertion, and a `5 ms` lookahead hearing-safe master brickwall peak limiter at `-1.5 dBFS`.
- **Click-Free Ambience Bed Mixer & Auto-Leveling:**
  - Streams and sample-accurately loops `.opus`, `.ogg` (Opus & Vorbis), `.flac`, `.wav`, and `.mp3` files via pure-Rust `symphonia 0.6` + `symphonia-opus` with zero gap at the wrap.
  - Prominent **ON / OFF** toggle (`B` hotkey) with a smooth `30 ms` gain ramp (zero click/pop), independent volume slider, automatic scanning of `assets/beds/`, and runtime **Browse...** hot-swap without restarting playback.
  - **Automatic Ambience Loudness Analysis & Volume Ratio Lock:** Analyzes broadband and `300–3400 Hz` speech-band RMS of any loaded ambience loop on a background thread, computes an optimal bed-to-radio balance relative to `-16 LUFS` voice clips, locks the bed-to-radio ratio proportionally as you adjust Radio Volume, and includes a one-click **Reset Volumes** button that restores optimal radio/RF/bed defaults and enables Ratio Lock.
  - Persists user settings to portable `tacnet_config.json` next to the executable.
- **Built-In Offline Session Exporter (GUI Tab + Headless CLI):**
  - Renders unique N-minute `.flac` (pure Rust `flacenc`), `.wav` (`hound`), or `.opus` (via `ffmpeg`) sessions faster-than-realtime (`~100x` realtime) alongside a synced `.transcript.txt` timeline log.

---

## Architecture

```text
┌───────────────────────────┐        ┌────────────────────────────────┐
│   GUI / CLI Controls      │        │  assets/manifest.json          │
│ (eframe/egui, atomics)    │        │  assets/clips/*.flac (48 kHz)  │
└─────────────┬─────────────┘        │  assets/sfx/*.flac             │
              │ Commands / Atomics   │  assets/beds/*.(opus|flac|ogg) │
              ▼                      └───────────────┬────────────────┘
┌───────────────────────────┐                        │
│   DSP Producer Thread     │◄───────────────────────┘
│  Director -> MixEngine    │
│  (RF Biquad, Pink Noise,  │  Lock-Free SPSC RingBuf (48k -> WASAPI SR)
│   30ms Bed Ramp, Limiter) ├──────────────────────────────────────────► CPAL WASAPI Callback
└───────────────────────────┘                                            (0 allocs, 0 locks)
```

---

## Quick Start

### 1. Prepare an Audio Pack
This public repository contains the engine only and ships **zero copyrighted audio assets**. To run with your own audio pack, see [`assets/manifest.example.json`](assets/manifest.example.json) and [`scripts/build_pack/README.md`](scripts/build_pack/README.md), then place your pack beside `tacnet-director.exe`:

```text
tacnet-director.exe
assets/
├── manifest.json
├── clips/
├── sfx/
└── beds/
```

### 2. Launch Desktop GUI
Double-click `tacnet-director.exe` (or run `cargo run --release`).

**Live Keyboard Shortcuts:**
- `Space` — Pause / Resume
- `N` — Skip current transmission
- `E` — Escalate battle phase
- `F` — Trigger frequency hop
- `B` — Toggle Ambience Bed ON / OFF (click-free 30 ms fade)

### 3. Headless Offline Export CLI
```powershell
.\tacnet-director.exe --export-minutes 45 --seed 2026 --start-phase 1 --out .\session_45m.flac
```

**Supported CLI Flags:**
| Flag | Description |
|---|---|
| `--assets <DIR>` | Path to `assets/` directory (auto-resolved relative to exe first) |
| `--seed <U64>` | Deterministic RNG seed (defaults to OS entropy) |
| `--arc-minutes <F64>` | Full Phase `1→5` theater arc duration in minutes (default `25.0`) |
| `--start-phase <1..5>` | Starting battle phase |
| `--bed <FILE>` | Path to seamless looping ambience bed (`.opus`, `.ogg`, `.flac`, `.wav`, `.mp3`) |
| `--no-bed` | Start with Ambience Bed muted/off |
| `--radio-vol <F32>` | Radio net volume multiplier (`0.0..1.5`) |
| `--bed-vol <F32>` | Ambience bed volume multiplier (`0.0..1.0`) |
| `--rf-noise-db <F32>` | RF receiver noise floor in dBFS (`-60.0..-25.0`, default `-42.0`) |
| `--no-eas` | Skip `EAS BROADCAST` alert turns |
| `--device <NAME_OR_ID>` | Preferred Windows audio output device name or endpoint ID |
| `--export-minutes <F64>` | Run faster-than-realtime headless export for N minutes |
| `--out <FILE>` | Output file path (`.flac`, `.wav`, or `.opus`) |
| `--also-opus` | Also transcode exported audio to 128 kbps `.opus` via `ffmpeg` |

---

## Building from Source

Requires Rust `1.88+` (Windows `x86_64-pc-windows-msvc`):

```powershell
cargo test
cargo build --release
```

The standalone release binary is written to `target/release/tacnet-director.exe`.

---

## License

MIT — see [LICENSE](LICENSE).
