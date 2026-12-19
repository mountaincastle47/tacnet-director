# Building a Custom Audio Pack for `tacnet-director`

`tacnet-director` is an audio-agnostic engine. To create your own tactical radio pack, place the following layout inside `assets/` next to `tacnet-director.exe`:

```text
assets/
├── manifest.json          # Required exchange graph (see assets/manifest.example.json)
├── clips/                 # 48000 Hz mono 16-bit FLAC speech transmissions
│   ├── ex01_t00.flac
│   └── ex01_t01.flac
├── sfx/                   # Optional standalone PTT clicks, squelch tails, static bursts
│   ├── ptt_open_01.flac
│   ├── squelch_tail_01.flac
│   └── static_burst_01.flac
└── beds/                  # Optional seamless ambience loops (.opus, .ogg, .flac, .wav, .mp3)
    └── ambient_loop.opus
```

## Recommended Audio Preparation

1. **Sample Rate & Format:** Encode all speech clips in `assets/clips/` and SFX in `assets/sfx/` as `48000 Hz`, mono, 16-bit `.flac` with `±40 ms` boundary padding and `10 ms` micro-fades to avoid syllable clipping or boundary clicks.
2. **Loudness Normalization:** Apply linear two-pass EBU R128 normalization per exchange (`loudnorm=I=-16:TP=-2.0:LRA=18:linear=true,aresample=48000`) so relative voice levels within an exchange stay natural while all exchanges match consistently.
3. **Causal Exchange Grouping:** Group turns strictly in conversational order (`turn_index: 0..N-1`). Set `"allow_interleave_after": true` **only** at natural radio handoff pauses (e.g., `"Stand by"`, between `"Shot, out"` and `"Splash, over"`, or between check-in and tasking) so concurrent threads never interrupt mid-sentence or mid-readback.
4. **Root Callsign Collision Rules:** Populate `primary_callsigns` and each turn's `speaker_callsign` accurately. The director normalizes root unit families (e.g. `Grizzly Actual` / `Grizzly 2-2` → `grizzly`) and blocks concurrent callsign collisions while exempting HQ/TOC callsigns (`overlord`, `goliath`).
5. **Ambience Beds:** Drop any seamless `.opus`, `.ogg`, `.flac`, `.wav`, or `.mp3` loop into `assets/beds/`. The GUI automatically detects and lists all files in `assets/beds/` and lets you toggle or hot-swap them live.
