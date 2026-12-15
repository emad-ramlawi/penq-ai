# penq-ai

## Why this exists

My mom uses a Fedora laptop and isn't comfortable with computers. For everyday
things like opening an email attachment, joining a video call, printing a
document, connecting to Wi-Fi or installing an app, she often needed someone to
call and walk her through it. penq-ai does that: she opens it, and Gemini is on a
call with her. It can see her screen and patiently guides her one step at a time,
in her own language.

## What it is

A small Linux app (Rust) that puts you on a **voice call with Gemini** and
**shares your screen**, so Gemini can see what you're doing and talk you through
it one step at a time. It's built for someone who isn't comfortable with
computers: click the icon, pick the screen once, and just talk.

- Real-time voice through the Gemini Live API, using Gemini's default voice
- Screen shared through the desktop's normal "Share screen" dialog (Wayland portal + PipeWire); the choice is remembered.
  The call starts right away; if the pop-up gets lost or cancelled, the **🖥 Share my screen** button brings it back.
- With `gemini-4-live`, penq-ai watches the screen and can speak up when something goes wrong
- Big **Mute** and **Hang up** buttons and a live transcript. **Hang up** ends the call and closes penq-ai.
- **⚙ Settings** in the main window: API key, model, language, headphones, and a **Check everything** button
- Reconnects on its own; calls can run as long as you like; only one copy runs at a time

## Install (any Linux with PipeWire)

```sh
./install.sh
```

The script:
1. installs the build tools with your package manager (dnf, apt, pacman, zypper, xbps, apk, eopkg). It asks for your password.
2. installs Rust in your home folder with rustup if the system Rust is older than 1.96
3. builds penq-ai from source on this machine
4. removes any older copy (including old "Computer Helper" entries) and installs to
   `~/.local/bin`, with a **penq-ai** icon in the app menu and on the desktop

Other options: `./install.sh --no-deps`, `./install.sh --uninstall`, and
`./install.sh --purge` (also deletes settings and the API key). Root isn't needed.

## First run: API key

The Gemini *app* account can't be used by other programs directly. You need a
free **API key** from the same Google account. penq-ai opens its Settings screen on
first run with a clickable link to <https://aistudio.google.com/apikey>:
sign in → **Create API key** → copy → **📋 Paste** → **Save and start**.

You can change the key any time with **⚙ Settings** in the main window.

> **Privacy:** on Google's free tier, data you send (voice and screenshots) **may be
> used to improve Google products**. penq-ai is told never to ask for passwords or
> bank details, but it's still a good idea not to keep sensitive pages open during
> a call.

## Models

**Automatic** (the default) uses the fastest Live model your key can use,
tried in this order:

| Model | Time to first audio (measured) |
|---|---|
| `gemini-4-live` | ~0.65–0.95 s (also watches the screen proactively) |
| `gemini-3.1-flash-live-preview` | ~0.7–1.1 s |
| `gemini-3.8-live` | ~0.7–1.2 s |
| `gemini-2.5-flash-native-audio-preview-12-2025` | ~2.2–3.5 s |

You can pin one model in Settings. If the key has no quota for it, penq-ai
falls back to the next one. Only Live API models work: regular models like
`gemini-3.5-flash-lite` can't do real-time voice.

**Google Search is off by default.** On free keys, search has its own quota.
With search on, the Gemini 3 and 4 Live models refuse the call ("You exceeded
your current quota"). If you turn search on and that happens, penq-ai retries
the same model without search.

## Speakers vs headphones

With laptop speakers, Gemini could hear its own voice through the microphone.
By default the mic is **paused while penq-ai is talking**, so let it finish before
speaking. With headphones, tick **"I use headphones"** in Settings so you can
interrupt at any time.

## Settings file

`~/.config/penq-ai/config.json` (mode 600). Settings writes it for you:

```json
{
  "api_key": "…",
  "model": "",
  "voice": "",
  "language": "",
  "screen_fps": 1.0,
  "screen_max_side": 1280,
  "proactive_video": true,
  "half_duplex": true,
  "google_search": false,
  "extra_instructions": ""
}
```

- `model`: empty means Automatic.
- `voice`: empty means Gemini's default voice.
- `language`: a BCP-47 code like `ar-EG` or `en-US`. Empty means automatic.
- `extra_instructions`: anything penq-ai should know, e.g. `"Her name is Mona. She uses Gmail in Firefox."`

The key can also come from `GEMINI_API_KEY`. Flags: `--setup` opens Settings first,
`--reset-screen` forgets the screen choice, `--version`. Set `RUST_LOG=debug`
for detailed logs.

## Development

```sh
cargo build --release
cargo test
GEMINI_API_KEY=… cargo test -- --ignored check_all --nocapture    # key, models, mic, speakers, portal
GEMINI_API_KEY=… TEST_MODEL=gemini-4-live cargo test -- --ignored live_setup --nocapture
```

| Part | File |
|---|---|
| Gemini Live session, reconnects, model fallback, checks | `src/gemini.rs` |
| Screen capture (xdg-desktop-portal ScreenCast + PipeWire → JPEG ≤1 fps) | `src/screen.rs` |
| Mic and speakers (cpal on PipeWire, 16 kHz in, 24 kHz out) | `src/audio.rs` |
| Window, Settings | `src/main.rs` |
| Settings file | `src/config.rs` |
