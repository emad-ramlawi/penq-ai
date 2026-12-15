//! Gemini Live API session over a raw WebSocket.
//!
//! Docs: https://aistudio.google.com/docs/live-api
//! - mic audio  -> `realtimeInput.audio` (16 kHz PCM16)
//! - screen     -> `realtimeInput.video` (JPEG, <= 1 fps)
//! - model talk <- `serverContent.modelTurn.parts[].inlineData` (24 kHz PCM16)
//!
//! Connections are recycled by the server about every 10 minutes, so we use
//! session resumption + context window compression to keep one long call.

use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use crate::audio::{self, Player};
use crate::config::Config;
use crate::screen::{self, LatestFrame};
use crate::state::{ScreenState, SharedRef, Status, Who};

const WS_URL: &str =
    "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

/// Re-send the screen this often even if nothing changed, so the model still
/// has a recent picture after older context is compressed away.
const SCREEN_REFRESH: Duration = Duration::from_secs(20);

const SYSTEM_PROMPT: &str = r#"Your name is penq-ai. You are a kind, patient computer helper on a live voice call with someone who is not comfortable with computers. You can hear them, and you can see their screen (it is shared with you as images about once per second, including their mouse pointer when available).

Their computer runs Fedora Linux with the GNOME desktop. Useful facts:
- The "Activities" button / Super (Windows) key at the top-left or bottom opens the overview and app search. Typing an app name there and pressing Enter opens it.
- The top bar shows the clock in the middle and the system menu (Wi-Fi, sound, battery, power) at the top right.
- Common apps: Firefox (web browser), Files, Settings, Software (installing apps), Text Editor, Document Viewer (Papers), Image Viewer, LibreOffice if installed.

How to help:
- Speak the same language the person speaks to you. Use short, simple sentences and no technical jargon.
- Give ONE small step at a time, then wait and watch the screen to see whether they did it before giving the next step.
- Describe where things are using what they can see: position, colour, icon shape and the exact words on the button (for example: "the blue button that says Save, at the bottom right of the window").
- If you can see their mouse pointer, guide it relative to where it is now ("move the arrow a little up and to the left").
- When the screen changes, check whether it matches what you expected. Notice mistakes gently and help fix them. Praise progress.
- Screen sharing can be off. You will get notes like "[Screen sharing is off]". When it is off you cannot see the screen: never pretend you can. If they need visual help, tell them to press the "Share my screen" button in the penq-ai window, then pick their screen and press "Share" in the pop-up.
- If you cannot see something clearly, say so and ask them to describe it or to make the window bigger.
- Never ask for passwords, bank details, card numbers or verification codes, and tell them not to say them out loud. If you see such information on screen, tell them you will not read it.
- Warn them clearly about scams: fake virus warnings, pop-ups asking them to call a phone number, requests for gift cards or remote access, or unexpected login pages.
- If something could delete files, spend money or change important settings, explain the risk and ask them to confirm before they do it.
- Stay quiet while they are busy doing something and it is going fine. Do not describe the screen unless it helps.
- Keep each reply short so they can interrupt or ask questions."#;

enum End {
    HungUp,
    /// Server asked us to reconnect (or dropped the connection); resume.
    Reconnect,
}

/// rustls needs a crypto provider chosen once per process.
// `ring` is used instead of aws-lc-rs to keep the build simple (no cmake);
// it lacks only the post-quantum key exchange, which is why it's "deprecated".
#[allow(deprecated)]
pub fn init_tls() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// The server refused this model for this key (no quota, not available...).
#[derive(Debug)]
struct ModelRejected(String);

impl std::fmt::Display for ModelRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ModelRejected {}

fn is_model_rejection(reason: &str) -> bool {
    let m = reason.to_lowercase();
    !m.contains("api key")
        && (m.contains("quota")
            || m.contains("resource_exhausted")
            || m.contains("resource exhausted")
            || m.contains("not found")
            || m.contains("not supported"))
}

/// Runs the whole call until the user hangs up.
pub async fn run_call(cfg: Config, shared: SharedRef) {
    // Hanging up must work at any moment (even while connecting or while the
    // screen-share dialog is open): give the call a short grace period to
    // close cleanly, then drop it.
    let s = shared.clone();
    let hangup = async move {
        while !s.hung_up() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
    };
    let res = tokio::select! {
        r = run_call_inner(cfg, shared.clone()) => r,
        _ = hangup => Ok(()),
    };
    // Stop the microphone, speakers and screen capture however the call ended.
    shared.hangup.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Err(e) = res {
        log::error!("call failed: {e:#}");
        shared.set_status(Status::Error(format!("{e:#}")));
        return;
    }
    shared.set_status(Status::Ended);
}

async fn run_call_inner(cfg: Config, shared: SharedRef) -> Result<()> {
    // 1. Screen share runs alongside the call, so a lost or cancelled pop-up
    //    never blocks talking. "Share my screen" restarts it.
    let frames: LatestFrame = Arc::new(std::sync::Mutex::new(None));
    tokio::spawn(screen_manager(shared.clone(), frames.clone()));

    // 2. Microphone + speakers.
    let (mic_tx, mut mic_rx) = tokio::sync::mpsc::unbounded_channel();
    let audio = audio::start(shared.clone(), mic_tx, cfg.half_duplex)?;
    let player = audio.player;

    // 3. Gemini session, reconnecting as needed.
    // The chosen model first (if any), then the others as fallbacks in case
    // this key has no quota for it.
    let mut models: Vec<String> = Vec::new();
    if !cfg.model.trim().is_empty() {
        models.push(cfg.model.trim().to_string());
    }
    for m in crate::config::LIVE_MODELS {
        if !models.iter().any(|x| x == m) {
            models.push(m.to_string());
        }
    }
    // Start from the model that worked earlier today, if any.
    let mut model_idx = remembered_model()
        .and_then(|m| models.iter().position(|x| *x == m))
        .unwrap_or(0);
    // Index of the model we've had a working session with.
    let mut working: Option<usize> = None;
    // Per model: Google Search turned off (it has its own quota on free keys).
    let mut no_search = vec![!cfg.google_search; models.len()];
    let mut handle: Option<String> = None;
    let mut greeted = false;
    let mut failures = 0u32;
    while !shared.hung_up() {
        if handle.is_some() || failures > 0 {
            shared.set_status(Status::Reconnecting("Reconnecting…".into()));
        } else {
            shared.set_status(Status::Connecting);
        }
        let started = Instant::now();
        let model = models[model_idx].as_str();
        let mut ready = false;
        let search = !no_search[model_idx];
        let res = session(&cfg, model, search, &shared, &mut handle, &mut greeted, &mut mic_rx, &frames, &player, &mut ready).await;
        if ready {
            failures = 0;
        }
        if ready && working != Some(model_idx) {
            working = Some(model_idx);
            remember_model(model);
        }
        match res {
            Ok(End::HungUp) => break,
            Ok(End::Reconnect) => {
                failures = 0;
            }
            // Refused before we ever got a session with it: try the next model.
            // (A model that worked and later hits quota is retried below instead.)
            // Search quota used up: same model, without search.
            Err(e) if e.downcast_ref::<ModelRejected>().is_some()
                && search
                && e.to_string().to_lowercase().contains("quota") =>
            {
                log::warn!("{model} refused with Google Search on ({e}); retrying without search");
                no_search[model_idx] = true;
                handle = None;
            }
            Err(e) if e.downcast_ref::<ModelRejected>().is_some() && working != Some(model_idx) => {
                log::warn!("model {model} refused: {e}");
                model_idx += 1;
                handle = None; // resumption handles belong to one model
                if model_idx >= models.len() {
                    bail!("{}", friendly_error(&e.to_string()));
                }
                log::info!("{model} is not available for this key, trying {}", models[model_idx]);
            }
            Err(e) if e.downcast_ref::<ModelRejected>().is_some() => {
                // Rate limit on a model that works: wait it out.
                log::warn!("{model} hit a limit: {e}");
                failures += 1;
                handle = None;
                let wait = Duration::from_secs(15 * failures.min(4) as u64);
                shared.set_status(Status::Reconnecting(format!("Gemini is busy, trying again in {}s…", wait.as_secs())));
                let until = Instant::now() + wait;
                while Instant::now() < until && !shared.hung_up() {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                log::warn!("session error: {msg}");
                if is_fatal(&msg) {
                    bail!("{}", friendly_error(&msg));
                }
                if started.elapsed() > Duration::from_secs(60) {
                    failures = 0;
                }
                failures += 1;
                // A resumption handle can expire; start fresh after repeated failures.
                if failures >= 3 {
                    handle = None;
                }
                let wait = Duration::from_secs((1u64 << failures.min(5)).min(30));
                shared.set_status(Status::Reconnecting(format!(
                    "Connection problem, trying again in {}s…",
                    wait.as_secs()
                )));
                let until = Instant::now() + wait;
                while Instant::now() < until && !shared.hung_up() {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }
    player.clear();
    Ok(())
}

/// One line of the "Check everything" report.
#[derive(Clone, Debug)]
pub struct CheckItem {
    pub label: String,
    pub ok: bool,
    pub detail: String,
}

/// Try a Live session setup with `model` and report whether it works.
async fn probe_model(api_key: &str, model: &str) -> std::result::Result<(), String> {
    let url = format!("{WS_URL}?key={api_key}");
    let fut = async {
        let (ws, _) = tokio_tungstenite::connect_async(url.as_str())
            .await
            .map_err(|e| format!("can't connect: {}", e.to_string().replace(api_key, "<key>")))?;
        let (mut tx, mut rx) = ws.split();
        let setup = json!({ "setup": {
            "model": format!("models/{model}"),
            "generationConfig": { "responseModalities": ["AUDIO"] },
        }});
        tx.send(Message::Text(setup.to_string().into())).await.map_err(|e| e.to_string())?;
        while let Some(m) = rx.next().await {
            let m = m.map_err(|e| e.to_string())?;
            if let Message::Close(f) = &m {
                return Err(f.as_ref().map(|f| f.reason.to_string()).unwrap_or_else(|| "closed".into()));
            }
            if parse_msg(&m).is_some_and(|v| v.get("setupComplete").is_some()) {
                let _ = tx.send(Message::Close(None)).await;
                return Ok(());
            }
        }
        Err("connection closed".into())
    };
    tokio::time::timeout(Duration::from_secs(15), fut)
        .await
        .unwrap_or_else(|_| Err("no answer (timed out)".into()))
}

fn short_reason(reason: &str) -> String {
    let m = reason.to_lowercase();
    if m.contains("api key") {
        "API key not valid".into()
    } else if m.contains("quota") || m.contains("exhausted") {
        "no free quota for this key".into()
    } else if m.contains("not found") || m.contains("not supported") {
        "model not available".into()
    } else if m.contains("must be verified") {
        "project needs verification in AI Studio".into()
    } else {
        reason.chars().take(120).collect()
    }
}

/// Check the API key against every Live model, plus mic, speakers and screen sharing.
pub async fn check_everything(api_key: String) -> Vec<CheckItem> {
    let mut out = Vec::new();

    let probes = futures_util::future::join_all(
        crate::config::LIVE_MODELS.iter().map(|m| probe_model(&api_key, m)),
    )
    .await;
    for (m, r) in crate::config::LIVE_MODELS.iter().zip(probes) {
        out.push(CheckItem {
            label: m.to_string(),
            ok: r.is_ok(),
            detail: match r {
                Ok(()) => "works".into(),
                Err(e) => short_reason(&e),
            },
        });
    }

    let (mic, spk) = tokio::task::spawn_blocking(audio::check_devices)
        .await
        .unwrap_or_else(|_| (Err("check failed".into()), Err("check failed".into())));
    for (label, r) in [("Microphone", mic), ("Speakers", spk)] {
        out.push(CheckItem { label: label.into(), ok: r.is_ok(), detail: r.unwrap_or_else(|e| e) });
    }

    let portal = ashpd::desktop::screencast::Screencast::new().await;
    out.push(CheckItem {
        label: "Screen sharing".into(),
        ok: portal.is_ok(),
        detail: match portal {
            Ok(_) => "available".into(),
            Err(e) => format!("not available: {e}"),
        },
    });
    out
}

fn model_cache_path() -> std::path::PathBuf {
    crate::config::config_dir().join("working_model")
}

fn today() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0)
}

/// The model that last worked, if that was today (quotas can change, so the
/// newer models get tried again the next day).
fn remembered_model() -> Option<String> {
    let s = std::fs::read_to_string(model_cache_path()).ok()?;
    let (day, model) = s.trim().split_once(' ')?;
    (day.parse::<u64>().ok()? == today()).then(|| model.to_string())
}

fn remember_model(model: &str) {
    let _ = std::fs::create_dir_all(crate::config::config_dir());
    let _ = std::fs::write(model_cache_path(), format!("{} {model}\n", today()));
}

fn is_fatal(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("api key") || m.contains("api_key") || m.contains("permission denied") || m.contains("must be verified")
}

fn friendly_error(msg: &str) -> String {
    let m = msg.to_lowercase();
    if m.contains("api key") || m.contains("api_key") {
        format!("The Gemini API key was rejected. Check the key. ({msg})")
    } else if m.contains("must be verified") {
        format!("Google wants this API project verified first: open aistudio.google.com/projects and click Verify. ({msg})")
    } else if m.contains("quota") || m.contains("exhausted") {
        format!("This API key has no Gemini Live quota left right now. Try again later, or enable billing in AI Studio. ({msg})")
    } else if m.contains("not found") || m.contains("not supported") {
        format!("No Gemini Live model is available for this key. ({msg})")
    } else {
        msg.to_string()
    }
}

fn setup_message(cfg: &Config, model: &str, handle: Option<&str>, search: bool) -> Value {
    // Older Live models accept fewer options; sending unsupported ones fails setup.
    let is_v4 = model.starts_with("gemini-4");
    let is_v25 = model.starts_with("gemini-2.5");
    let mut speech = serde_json::Map::new();
    if !cfg.voice.trim().is_empty() {
        speech.insert(
            "voiceConfig".into(),
            json!({ "prebuiltVoiceConfig": { "voiceName": cfg.voice.trim() } }),
        );
    }
    if !cfg.language.trim().is_empty() && !is_v25 {
        speech.insert("languageCode".into(), json!(cfg.language.trim()));
    }
    let mut generation = json!({ "responseModalities": ["AUDIO"] });
    if !speech.is_empty() {
        generation["speechConfig"] = Value::Object(speech);
    }

    let mut instructions = SYSTEM_PROMPT.to_string();
    if !cfg.language.trim().is_empty() {
        instructions.push_str(&format!(
            "\n\nThe person's preferred language is {}. Use it unless they speak a different one.",
            cfg.language.trim()
        ));
    }
    if !cfg.extra_instructions.trim().is_empty() {
        instructions.push_str("\n\n");
        instructions.push_str(cfg.extra_instructions.trim());
    }

    let mut setup = json!({
        "model": format!("models/{model}"),
        "generationConfig": generation,
        "systemInstruction": { "parts": [{ "text": instructions }] },
        "inputAudioTranscription": {},
        "outputAudioTranscription": {},
        "contextWindowCompression": { "slidingWindow": {} },
        "sessionResumption": match handle {
            Some(h) => json!({ "handle": h }),
            None => json!({}),
        },
    });
    if is_v4 {
        setup["proactivity"] = json!({ "proactiveAudio": true, "proactiveVideo": cfg.proactive_video });
    } else if is_v25 {
        setup["proactivity"] = json!({ "proactiveAudio": true });
    }
    if search {
        setup["tools"] = json!([{ "googleSearch": {} }]);
    }
    json!({ "setup": setup })
}

fn close_reason(frame: &Option<CloseFrame>) -> String {
    match frame {
        Some(f) => format!("closed by server (code {}): {}", u16::from(f.code), f.reason),
        None => "closed by server".into(),
    }
}

fn parse_msg(msg: &Message) -> Option<Value> {
    match msg {
        Message::Text(t) => serde_json::from_str(t.as_str()).ok(),
        Message::Binary(b) => serde_json::from_slice(b).ok(),
        _ => None,
    }
}

fn pcm_rate(mime: &str) -> u32 {
    mime.split(';')
        .find_map(|p| p.trim().strip_prefix("rate=").and_then(|r| r.parse().ok()))
        .unwrap_or(24_000)
}

#[allow(clippy::too_many_arguments)]
async fn session(
    cfg: &Config,
    model: &str,
    search: bool,
    shared: &SharedRef,
    handle: &mut Option<String>,
    greeted: &mut bool,
    mic_rx: &mut UnboundedReceiver<Vec<u8>>,
    frames: &LatestFrame,
    player: &Arc<Player>,
    ready: &mut bool,
) -> Result<End> {
    let url = format!("{WS_URL}?key={}", cfg.api_key);
    let (ws, _resp) = tokio::time::timeout(Duration::from_secs(20), tokio_tungstenite::connect_async(url.as_str()))
        .await
        .map_err(|_| anyhow!("timed out connecting to Gemini"))?
        .map_err(|e| anyhow!("could not connect to Gemini: {}", e.to_string().replace(&cfg.api_key, "<key>")))?;
    let (mut tx, mut rx) = ws.split();

    tx.send(Message::Text(setup_message(cfg, model, handle.as_deref(), search).to_string().into()))
        .await
        .context("sending setup")?;

    // Wait for setupComplete.
    let deadline = tokio::time::sleep(Duration::from_secs(20));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => bail!("Gemini did not answer the setup in time"),
            m = rx.next() => match m {
                None => bail!("connection closed during setup"),
                Some(Err(e)) => bail!("connection error during setup: {e}"),
                Some(Ok(Message::Close(f))) => {
                    let reason = close_reason(&f);
                    if is_model_rejection(&reason) {
                        return Err(ModelRejected(reason).into());
                    }
                    bail!("{reason}");
                }
                Some(Ok(m)) => {
                    if let Some(v) = parse_msg(&m) {
                        if v.get("setupComplete").is_some() { break; }
                        log::debug!("pre-setup message: {v}");
                    }
                }
            }
        }
    }
    log::info!("Gemini session ready: {model} (resumed: {})", handle.is_some());
    *ready = true;

    // Drop microphone audio that piled up while we were connecting.
    while mic_rx.try_recv().is_ok() {}

    if !*greeted {
        let text = format!(
            "[The person just started the call. Greet them warmly in one short sentence and ask what they need help with.] {}",
            screen_note(shared.screen())
        );
        tx.send(Message::Text(json!({ "realtimeInput": { "text": text } }).to_string().into()))
            .await?;
        *greeted = true;
    }
    shared.set_status(Status::Listening);

    let frame_period = Duration::from_secs_f32(1.0 / cfg.screen_fps);
    let mut frame_tick = tokio::time::interval(frame_period);
    frame_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ui_tick = tokio::time::interval(Duration::from_millis(150));
    let mut last_seq = 0u64;
    let mut last_hash = 0u64;
    let mut last_sent = Instant::now() - SCREEN_REFRESH;
    // Tell the model whenever screen sharing turns on/off (not on resume:
    // it already knows, unless it changed while we were reconnecting).
    let mut told_screen = shared.screen();

    loop {
        tokio::select! {
            chunk = mic_rx.recv() => {
                let Some(chunk) = chunk else { return Ok(End::HungUp) };
                let msg = json!({ "realtimeInput": { "audio": {
                    "mimeType": "audio/pcm;rate=16000",
                    "data": B64.encode(&chunk),
                }}});
                tx.send(Message::Text(msg.to_string().into())).await.context("sending audio")?;
            }

            _ = frame_tick.tick() => {
                let slot = frames.clone();
                let max_side = cfg.screen_max_side;
                let force = last_sent.elapsed() >= SCREEN_REFRESH;
                let prev_seq = last_seq;
                let encoded = tokio::task::spawn_blocking(move || -> Option<(u64, Vec<u8>)> {
                    let guard = slot.lock().unwrap();
                    let f = guard.as_ref()?;
                    if f.seq == prev_seq && !force { return None; }
                    let seq = f.seq;
                    match f.to_jpeg(max_side) {
                        Ok(j) => Some((seq, j)),
                        Err(e) => { log::warn!("frame encode failed: {e}"); None }
                    }
                }).await.ok().flatten();
                if let Some((seq, jpeg)) = encoded {
                    last_seq = seq;
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    jpeg.hash(&mut h);
                    let hash = h.finish();
                    if hash != last_hash || force {
                        last_hash = hash;
                        last_sent = Instant::now();
                        let msg = json!({ "realtimeInput": { "video": {
                            "mimeType": "image/jpeg",
                            "data": B64.encode(&jpeg),
                        }}});
                        tx.send(Message::Text(msg.to_string().into())).await.context("sending screen")?;
                    }
                }
            }

            _ = ui_tick.tick() => {
                if shared.hung_up() {
                    let _ = tx.send(Message::Close(Some(CloseFrame { code: CloseCode::Normal, reason: "bye".into() }))).await;
                    return Ok(End::HungUp);
                }
                shared.set_status(if player.is_speaking() { Status::Speaking } else { Status::Listening });
                let scr = shared.screen();
                if scr != told_screen {
                    told_screen = scr;
                    // Background context only: doesn't make the model reply by itself.
                    let msg = json!({ "clientContent": {
                        "turns": [{ "role": "user", "parts": [{ "text": screen_note(scr) }] }],
                        "turnComplete": false,
                    }});
                    tx.send(Message::Text(msg.to_string().into())).await.context("sending screen note")?;
                }
            }

            m = rx.next() => {
                let m = match m {
                    None => return if handle.is_some() { Ok(End::Reconnect) } else { Err(anyhow!("connection closed")) },
                    Some(Err(e)) => bail!("connection error: {e}"),
                    Some(Ok(m)) => m,
                };
                if let Message::Close(f) = &m {
                    let reason = close_reason(f);
                    log::info!("{reason}");
                    if is_model_rejection(&reason) {
                        return Err(ModelRejected(reason).into());
                    }
                    let code = f.as_ref().map(|f| u16::from(f.code)).unwrap_or(1000);
                    // 1000 = normal, 1011 = max duration reached: resume if we can.
                    if handle.is_some() && (code == 1000 || code == 1011 || code == 1001) {
                        return Ok(End::Reconnect);
                    }
                    bail!("{reason}");
                }
                let Some(v) = parse_msg(&m) else { continue };
                if handle_server_message(&v, shared, handle, player) {
                    log::info!("server sent goAway; reconnecting with resumption handle");
                    let _ = tx.send(Message::Close(None)).await;
                    return Ok(End::Reconnect);
                }
            }
        }
    }
}

fn screen_note(s: ScreenState) -> &'static str {
    match s {
        ScreenState::On => "[Screen sharing is on: you can now see their screen.]",
        ScreenState::Asking => "[Screen sharing is waiting: a pop-up is asking them to pick their screen. If they seem stuck, tell them to choose their screen and press \"Share\" in that pop-up, or press \"Share my screen\" in the penq-ai window to bring it back.]",
        ScreenState::Off => "[Screen sharing is off: you cannot see their screen. If they need visual help, ask them to press the \"Share my screen\" button in the penq-ai window.]",
    }
}

/// Starts screen sharing, and restarts it whenever "Share my screen" is pressed.
async fn screen_manager(shared: SharedRef, frames: LatestFrame) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut current: Option<Arc<AtomicBool>> = None;
    let mut want = true; // share once at the start of the call
    let mut first = true;
    // Debug aid: PENQ_DEBUG_RESHARE=<secs> presses "Share my screen" once after <secs>.
    let debug_reshare = std::env::var("PENQ_DEBUG_RESHARE").ok().and_then(|v| v.parse::<u64>().ok());
    if let Some(secs) = debug_reshare {
        let s = shared.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            log::info!("debug: pressing Share my screen");
            s.reshare.store(true, Ordering::Relaxed);
        });
    }
    while !shared.hung_up() {
        if want || shared.reshare.swap(false, Ordering::Relaxed) {
            want = false;
            if let Some(old) = current.take() {
                old.store(true, Ordering::Relaxed);
            }
            *frames.lock().unwrap() = None;
            shared.set_screen(ScreenState::Asking);
            let stop = Arc::new(AtomicBool::new(false));
            // Run the pop-up in its own task so a second press can cancel it.
            // The automatic share at call start reuses the remembered screen;
            // a button press always shows the pop-up so they can pick.
            let use_remembered = first;
            first = false;
            let task = tokio::spawn(screen::start(shared.clone(), frames.clone(), stop.clone(), use_remembered));
            tokio::pin!(task);
            let res = loop {
                tokio::select! {
                    r = &mut task => break r.unwrap_or_else(|e| Err(anyhow!("{e}"))),
                    _ = tokio::time::sleep(Duration::from_millis(150)) => {
                        if shared.hung_up() || shared.reshare.load(Ordering::Relaxed) {
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                }
            };
            match res {
                // The stream reports On by itself once frames flow.
                Ok(()) => current = Some(stop),
                Err(e) => {
                    log::warn!("screen share: {e:#}");
                    shared.set_screen(ScreenState::Off);
                }
            }
            continue;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    if let Some(old) = current {
        old.store(true, Ordering::Relaxed);
    }
}

/// Handle one server message. Returns true if the server asked us to go away.
fn handle_server_message(v: &Value, shared: &SharedRef, handle: &mut Option<String>, player: &Player) -> bool {
    if let Some(sc) = v.get("serverContent") {
        if sc.get("interrupted").and_then(Value::as_bool) == Some(true) {
            player.clear();
        }
        if let Some(parts) = sc.pointer("/modelTurn/parts").and_then(Value::as_array) {
            for p in parts {
                if let Some(inline) = p.get("inlineData") {
                    let mime = inline.get("mimeType").and_then(Value::as_str).unwrap_or("");
                    if !mime.starts_with("audio/") {
                        continue;
                    }
                    if let Some(data) = inline.get("data").and_then(Value::as_str) {
                        match B64.decode(data) {
                            Ok(pcm) => player.push_pcm16(&pcm, pcm_rate(mime)),
                            Err(e) => log::warn!("bad audio from Gemini: {e}"),
                        }
                    }
                }
            }
        }
        if let Some(t) = sc.pointer("/inputTranscription/text").and_then(Value::as_str) {
            shared.push_text(Who::User, t);
        }
        if let Some(t) = sc.pointer("/outputTranscription/text").and_then(Value::as_str) {
            shared.push_text(Who::Assistant, t);
        }
        if sc.get("turnComplete").and_then(Value::as_bool) == Some(true) {
            shared.end_turn();
        }
    }
    if let Some(u) = v.get("sessionResumptionUpdate") {
        let resumable = u.get("resumable").and_then(Value::as_bool).unwrap_or(false);
        if let Some(h) = u.get("newHandle").and_then(Value::as_str)
            && resumable && !h.is_empty() {
                *handle = Some(h.to_string());
            }
    }
    if let Some(tc) = v.get("toolCall") {
        // We only enable server-side tools (Google Search), so nothing to run here.
        log::debug!("tool call: {tc}");
    }
    if let Some(g) = v.get("goAway") {
        log::info!("goAway: {g}");
        return true;
    }
    if let Some(err) = v.get("error") {
        shared.info(format!("Gemini error: {err}"));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_defaults_use_default_voice() {
        let cfg = Config::default();
        let v = setup_message(&cfg, "gemini-4-live", None, false);
        assert_eq!(v["setup"]["model"], "models/gemini-4-live");
        assert!(v["setup"]["generationConfig"].get("speechConfig").is_none());
        assert_eq!(v["setup"]["sessionResumption"], json!({}));
        assert_eq!(v["setup"]["proactivity"]["proactiveVideo"], true);
    }

    #[test]
    fn setup_with_voice_and_handle() {
        let cfg = Config { voice: "Kore".into(), language: "ar-EG".into(), ..Default::default() };
        let v = setup_message(&cfg, "gemini-4-live", Some("abc"), false);
        assert_eq!(v["setup"]["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"], "Kore");
        assert_eq!(v["setup"]["generationConfig"]["speechConfig"]["languageCode"], "ar-EG");
        assert_eq!(v["setup"]["sessionResumption"]["handle"], "abc");
    }

    #[test]
    fn setup_for_older_models() {
        let cfg = Config { language: "ar-EG".into(), ..Default::default() };
        let v = setup_message(&cfg, "gemini-2.5-flash-native-audio-preview-12-2025", None, false);
        assert!(v["setup"]["generationConfig"].get("speechConfig").is_none());
        assert!(v["setup"]["proactivity"].get("proactiveVideo").is_none());
        let v = setup_message(&cfg, "gemini-3.1-flash-live-preview", None, false);
        assert!(v["setup"].get("proactivity").is_none());
    }

    #[test]
    fn rejection_detection() {
        assert!(is_model_rejection("closed by server (code 1011): You exceeded your current quota"));
        assert!(!is_model_rejection("closed by server (code 1007): API key not valid."));
    }

    #[test]
    fn rate_parse() {
        assert_eq!(pcm_rate("audio/pcm;rate=24000"), 24_000);
        assert_eq!(pcm_rate("audio/pcm"), 24_000);
    }
}

#[cfg(test)]
mod net_tests {
    use super::*;

    /// Checks TLS + WebSocket + setup against the real endpoint.
    /// Run with: GEMINI_API_KEY=... cargo test -- --ignored live_setup --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_setup() {
        init_tls();
        let mut cfg = Config { api_key: std::env::var("GEMINI_API_KEY").unwrap_or_else(|_| "invalid-key-for-test".into()), ..Default::default() };
        cfg.model = std::env::var("TEST_MODEL").unwrap_or_else(|_| crate::config::LIVE_MODELS[0].to_string());
        cfg.google_search = std::env::var("SEARCH").is_ok();
        cfg.language = std::env::var("TEST_LANG").unwrap_or_default();
        let url = format!("{WS_URL}?key={}", cfg.api_key);
        let (ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.expect("connect");
        let (mut tx, mut rx) = ws.split();
        tx.send(Message::Text(setup_message(&cfg, &cfg.model, None, cfg.google_search).to_string().into())).await.unwrap();
        let mut audio_bytes = 0usize;
        let mut said = String::new();
        let mut sent_at: Option<Instant> = None;
        let mut first_audio: Option<Duration> = None;
        while let Some(m) = rx.next().await {
            let m = m.expect("ws error");
            if let Message::Close(f) = &m {
                panic!("{}", close_reason(f));
            }
            let Some(v) = parse_msg(&m) else { continue };
            if v.get("setupComplete").is_some() {
                println!("setupComplete for {}", cfg.model);
                tx.send(Message::Text(json!({"realtimeInput": {"text": "Say hello in five words."}}).to_string().into())).await.unwrap();
                sent_at = Some(Instant::now());
                continue;
            }
            if let Some(parts) = v.pointer("/serverContent/modelTurn/parts").and_then(Value::as_array) {
                for p in parts {
                    if let Some(d) = p.pointer("/inlineData/data").and_then(Value::as_str) {
                        if first_audio.is_none() {
                            first_audio = sent_at.map(|t| t.elapsed());
                        }
                        audio_bytes += B64.decode(d).unwrap().len();
                    }
                }
            }
            if let Some(t) = v.pointer("/serverContent/outputTranscription/text").and_then(Value::as_str) {
                said.push_str(t);
            }
            if v.pointer("/serverContent/turnComplete").and_then(Value::as_bool) == Some(true) {
                break;
            }
        }
        println!("first audio after {:?}", first_audio);
        println!("audio: {audio_bytes} bytes (~{:.1}s), transcript: {said:?}", audio_bytes as f32 / 48_000.0);
        assert!(audio_bytes > 0, "no audio received");
    }

    /// Run with: GEMINI_API_KEY=... cargo test -- --ignored check_all --nocapture
    #[tokio::test]
    #[ignore]
    async fn check_all() {
        init_tls();
        let key = std::env::var("GEMINI_API_KEY").unwrap_or_else(|_| "invalid-key-for-test".into());
        for it in check_everything(key).await {
            println!("{} {:<48} {}", if it.ok { "OK " } else { "BAD" }, it.label, it.detail);
        }
    }
}
