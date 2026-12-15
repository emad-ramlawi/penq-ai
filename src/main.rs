//! penq-ai: a voice + screen-sharing helper that puts you on a call with
//! Gemini Live. It hears you, sees your screen and talks you through things.

mod audio;
mod config;
mod gemini;
mod screen;
mod state;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText, Vec2};

use config::Config;
use state::{ScreenState, Shared, SharedRef, Status, Who};

fn main() -> eframe::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    gemini::init_tls();

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "penq-ai — talk to Gemini and share your screen so it can help you.\n\n\
             Usage: penq-ai [--setup] [--reset-screen]\n\
             \x20 --setup         open Settings (API key, model, language, checks) first\n\
             \x20 --reset-screen  forget the remembered screen-share choice\n\n\
             Settings: {}/config.json   (API key can also come from GEMINI_API_KEY)",
            config::config_dir().display()
        );
        return Ok(());
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("penq-ai {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if let Some(bad) = args.iter().skip(1).find(|a| !matches!(a.as_str(), "--setup" | "--reset-screen")) {
        eprintln!("unknown option: {bad} (see --help)");
        std::process::exit(2);
    }
    if args.iter().any(|a| a == "--reset-screen") {
        config::clear_restore_token();
    }
    let force_setup = args.iter().any(|a| a == "--setup");

    // Only one call at a time: two copies would fight over the mic and speakers.
    let _instance_lock = match single_instance_lock() {
        Some(lock) => lock,
        None => {
            eprintln!("penq-ai is already running.");
            return Ok(());
        }
    };

    let cfg = Config::load();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("penq-ai")
            .with_app_id("penq-ai")
            .with_inner_size([440.0, 560.0])
            .with_min_inner_size([360.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native(
        "penq-ai",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_zoom_factor(1.25);
            Ok(Box::new(App::new(cfg, force_setup, cc.egui_ctx.clone())))
        }),
    )
}

/// Holds an exclusive lock on a file for the life of the process.
/// Returns None if another penq-ai already holds it.
fn single_instance_lock() -> Option<std::fs::File> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(config::config_dir);
    let _ = std::fs::create_dir_all(&dir);
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("penq-ai.lock"))
    {
        Ok(f) => f,
        Err(e) => {
            log::warn!("could not create lock file, not checking for other copies: {e}");
            return std::fs::File::open("/dev/null").ok();
        }
    };
    match file.try_lock() {
        Ok(()) => Some(file),
        Err(std::fs::TryLockError::WouldBlock) => None,
        Err(e) => {
            log::warn!("could not lock, not checking for other copies: {e:?}");
            Some(file)
        }
    }
}

const AI_STUDIO_URL: &str = "https://aistudio.google.com/apikey";

/// Result of "Check everything", filled in by a background thread.
type CheckSlot = Arc<Mutex<Option<Vec<gemini::CheckItem>>>>;

struct SettingsForm {
    draft: Config,
    /// Shown on first run (no key yet): no "Back" button.
    first_run: bool,
    error: Option<String>,
    check: Option<CheckSlot>,
    show_key: bool,
}

enum Screen {
    Settings(SettingsForm),
    Call { shared: SharedRef },
}

struct App {
    cfg: Config,
    screen: Screen,
    ctx: egui::Context,
    closing_since: Option<std::time::Instant>,
}

impl App {
    fn new(cfg: Config, force_setup: bool, ctx: egui::Context) -> Self {
        let first_run = cfg.api_key.is_empty();
        let mut app = Self {
            screen: Screen::Settings(SettingsForm::new(cfg.clone(), true)),
            cfg,
            ctx,
            closing_since: None,
        };
        if !force_setup && !first_run {
            app.start_call();
        }
        app
    }

    fn start_call(&mut self) {
        self.stop_call();
        let shared = Shared::new();
        shared.set_repaint_ctx(self.ctx.clone());
        let cfg = self.cfg.clone();
        let s = shared.clone();
        std::thread::Builder::new()
            .name("call".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                rt.block_on(gemini::run_call(cfg, s));
                // Give background tasks a moment to close cleanly.
                rt.shutdown_timeout(Duration::from_secs(1));
            })
            .expect("spawn call thread");
        self.screen = Screen::Call { shared };
    }

    /// End the current call (if any) without closing the window.
    fn stop_call(&mut self) {
        if let Screen::Call { shared } = &self.screen {
            shared.hangup.store(true, Ordering::Relaxed);
        }
    }

    fn open_settings(&mut self) {
        self.stop_call();
        self.screen = Screen::Settings(SettingsForm::new(self.cfg.clone(), false));
    }

    fn settings_ui(&mut self, ui: &mut egui::Ui) {
        let Screen::Settings(form) = &mut self.screen else { return };
        let mut action = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            action = form.ui(ui);
        });
        match action {
            Some(SettingsAction::Save) => {
                let Screen::Settings(form) = &mut self.screen else { return };
                let mut draft = form.draft.clone();
                draft.api_key = draft.api_key.trim().to_string();
                if draft.api_key.len() < 20 {
                    form.error = Some("Please paste a valid API key first.".into());
                    return;
                }
                if let Err(e) = draft.save() {
                    form.error = Some(format!("Could not save settings: {e}"));
                    return;
                }
                self.cfg = draft;
                self.start_call();
            }
            Some(SettingsAction::Back) => self.start_call(),
            None => {}
        }
    }

    fn call_ui(&mut self, ui: &mut egui::Ui) {
        let Screen::Call { shared } = &self.screen else { return };
        let shared = shared.clone();
        let status = shared.status();
        let muted = shared.is_muted();
        let finished = matches!(status, Status::Ended | Status::Error(_));

        let (text, color) = match &status {
            _ if shared.hung_up() && !finished => ("Ending call…".to_string(), Color32::GRAY),
            Status::Starting => ("Starting…".to_string(), Color32::GRAY),
            Status::Connecting => ("Calling penq-ai…".to_string(), Color32::from_rgb(230, 180, 60)),
            Status::Listening if muted => ("Microphone is off".to_string(), Color32::from_rgb(230, 120, 60)),
            Status::Listening => ("I'm listening — just talk".to_string(), Color32::from_rgb(80, 200, 120)),
            Status::Speaking => ("penq-ai is talking…".to_string(), Color32::from_rgb(90, 160, 255)),
            Status::Reconnecting(m) => (m.clone(), Color32::from_rgb(230, 180, 60)),
            Status::Error(e) => (format!("Problem: {e}"), Color32::LIGHT_RED),
            Status::Ended => ("Call ended".to_string(), Color32::GRAY),
        };

        // Top bar: app name + settings.
        let mut open_settings = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("penq-ai").size(16.0).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("⚙ Settings").on_hover_text("API key, model, language, checks").clicked() {
                    open_settings = true;
                }
            });
        });
        if open_settings {
            self.open_settings();
            return;
        }

        ui.vertical_centered(|ui| {
            ui.add_space(6.0);
            ui.label(RichText::new(text).size(22.0).color(color).strong());
        });
        ui.add_space(6.0);
        if !finished {
            screen_row(ui, &shared);
        }
        ui.add_space(10.0);

        let w = ui.available_width();
        let mut hang_clicked = false;
        if finished {
            // Only reached on errors: a normal hang-up closes the window.
            ui.horizontal(|ui| {
                let third = (w - 2.0 * ui.spacing().item_spacing.x) / 3.0;
                if ui.add_sized([third, 44.0], egui::Button::new("Try again")).clicked() {
                    self.start_call();
                }
                if ui.add_sized([third, 44.0], egui::Button::new("⚙ Settings")).clicked() {
                    self.open_settings();
                }
                if ui.add_sized([third, 44.0], egui::Button::new("Close")).clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            if !matches!(self.screen, Screen::Call { .. }) {
                return;
            }
        } else {
            ui.horizontal(|ui| {
                let half = (w - ui.spacing().item_spacing.x) / 2.0;
                let mute_label = if muted { "🎤  Turn mic on" } else { "🔇  Mute" };
                if ui
                    .add_sized([half, 64.0], egui::Button::new(RichText::new(mute_label).size(20.0)))
                    .clicked()
                {
                    shared.muted.store(!muted, Ordering::Relaxed);
                }
                let hang = egui::Button::new(RichText::new("Hang up").size(22.0).color(Color32::WHITE).strong())
                    .fill(Color32::from_rgb(200, 40, 40));
                if ui.add_sized([half, 64.0], hang).clicked() {
                    hang_clicked = true;
                }
            });
        }

        if hang_clicked {
            // Hanging up ends the call and closes penq-ai, like a phone call.
            self.stop_call();
            self.closing_since = Some(std::time::Instant::now());
            return;
        }

        ui.add_space(10.0);
        ui.separator();
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for line in shared.lines() {
                    let (who, col) = match line.who {
                        Who::User => ("You", Color32::from_rgb(200, 200, 200)),
                        Who::Assistant => ("penq-ai", Color32::from_rgb(120, 180, 255)),
                        Who::Info => ("•", Color32::GRAY),
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);
                        ui.label(RichText::new(format!("{who}:")).color(col).strong());
                        ui.label(line.text.trim());
                    });
                    ui.add_space(4.0);
                }
            });
    }
}

/// "Your screen is shared" / "not shared" + a button to (re)share it.
fn screen_row(ui: &mut egui::Ui, shared: &SharedRef) {
    let amber = Color32::from_rgb(230, 180, 60);
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| match shared.screen() {
            ScreenState::On => {
                ui.label(RichText::new("🖥 Your screen is shared with penq-ai").color(Color32::from_rgb(80, 200, 120)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Share again").on_hover_text("Pick the screen again").clicked() {
                        shared.reshare.store(true, Ordering::Relaxed);
                    }
                });
            }
            ScreenState::Asking => {
                ui.label(
                    RichText::new("Pick your screen in the pop-up window, then press \"Share\".").color(amber),
                );
                if ui
                    .button("Can't see the pop-up? Ask again")
                    .clicked()
                {
                    shared.reshare.store(true, Ordering::Relaxed);
                }
            }
            ScreenState::Off => {
                ui.label(RichText::new("Screen is not shared").color(amber).strong());
                let b = egui::Button::new(RichText::new("🖥  Share my screen").size(17.0).strong().color(Color32::WHITE))
                    .fill(Color32::from_rgb(40, 110, 200));
                if ui.add(b).clicked() {
                    shared.reshare.store(true, Ordering::Relaxed);
                }
            }
        });
    });
}

enum SettingsAction {
    Save,
    Back,
}

impl SettingsForm {
    fn new(draft: Config, first_run: bool) -> Self {
        Self {
            first_run: first_run && draft.api_key.is_empty(),
            draft,
            error: None,
            check: None,
            show_key: false,
        }
    }

    fn start_check(&mut self, ctx: egui::Context) {
        let slot: CheckSlot = Arc::new(Mutex::new(None));
        self.check = Some(slot.clone());
        let key = self.draft.api_key.trim().to_string();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build();
            let items = match rt {
                Ok(rt) => rt.block_on(gemini::check_everything(key)),
                Err(e) => vec![gemini::CheckItem { label: "Check".into(), ok: false, detail: e.to_string() }],
            };
            *slot.lock().unwrap() = Some(items);
            ctx.request_repaint();
        });
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> Option<SettingsAction> {
        let mut action = None;
        ui.horizontal(|ui| {
            ui.heading(if self.first_run { "Welcome to penq-ai" } else { "penq-ai settings" });
        });
        ui.add_space(6.0);

        // --- API key ---
        ui.label(RichText::new("Gemini API key").strong());
        ui.horizontal_wrapped(|ui| {
            ui.label("Get a free key at");
            ui.hyperlink_to(RichText::new("aistudio.google.com/apikey").strong(), AI_STUDIO_URL);
            ui.label("(sign in → Create API key → copy).");
        });
        if ui.add_sized([ui.available_width(), 32.0], egui::Button::new("🌐  Open Google AI Studio")).clicked() {
            ui.ctx().open_url(egui::OpenUrl::new_tab(AI_STUDIO_URL));
        }
        ui.horizontal(|ui| {
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.draft.api_key)
                    .password(!self.show_key)
                    .hint_text("Paste the API key here")
                    .desired_width(ui.available_width() - 130.0),
            );
            if ui.button("📋 Paste").clicked() {
                // The paste goes to the focused text box, so focus it first.
                field.request_focus();
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            }
            ui.checkbox(&mut self.show_key, "Show");
        });
        ui.add_space(8.0);

        // --- Check ---
        let checking = self.check.as_ref().is_some_and(|c| c.lock().unwrap().is_none());
        ui.horizontal(|ui| {
            let can_check = !checking && self.draft.api_key.trim().len() >= 20;
            if ui.add_enabled(can_check, egui::Button::new("🔍 Check everything")).clicked() {
                self.start_check(ui.ctx().clone());
            }
            if checking {
                ui.spinner();
                ui.label("Checking key, models, mic, speakers, screen…");
            }
        });
        if let Some(items) = self.check.as_ref().and_then(|c| c.lock().unwrap().clone()) {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                for it in &items {
                    ui.horizontal_wrapped(|ui| {
                        let (mark, col) = if it.ok { ("✔", Color32::from_rgb(80, 200, 120)) } else { ("✖", Color32::LIGHT_RED) };
                        ui.label(RichText::new(mark).color(col).strong());
                        ui.label(RichText::new(&it.label).strong());
                        ui.label(RichText::new(&it.detail).color(Color32::GRAY));
                    });
                }
            });
        }
        ui.add_space(8.0);

        // --- Model ---
        ui.label(RichText::new("Model").strong());
        let current = if self.draft.model.is_empty() { "Automatic (fastest free model)".to_string() } else { self.draft.model.clone() };
        egui::ComboBox::from_id_salt("model")
            .selected_text(current)
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.draft.model, String::new(), "Automatic (fastest free model)");
                for m in config::LIVE_MODELS {
                    ui.selectable_value(&mut self.draft.model, m.to_string(), *m);
                }
            });
        ui.add_space(8.0);

        // --- Language ---
        ui.label(RichText::new("Language").strong());
        ui.add(
            egui::TextEdit::singleline(&mut self.draft.language)
                .hint_text("Automatic — or a code like ar-EG, en-US, fr-FR")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(8.0);

        // --- Behaviour ---
        let mut headphones = !self.draft.half_duplex;
        ui.checkbox(&mut headphones, "I use headphones (let me interrupt penq-ai while it talks)");
        self.draft.half_duplex = !headphones;
        ui.checkbox(&mut self.draft.google_search, "Let penq-ai search Google for answers");
        ui.add_space(4.0);
        if ui.button("🖥 Choose a different screen next call").clicked() {
            config::clear_restore_token();
            self.error = Some("OK — you'll be asked which screen to share on the next call.".into());
        }

        if let Some(e) = &self.error {
            ui.add_space(6.0);
            ui.colored_label(Color32::from_rgb(230, 180, 60), e.as_str());
        }

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let w = ui.available_width();
            let n = if self.first_run { 1.0 } else { 2.0 };
            let bw = (w - (n - 1.0) * ui.spacing().item_spacing.x) / n;
            let save_label = if self.first_run { "Save and start" } else { "Save and call" };
            if ui.add_sized([bw, 44.0], egui::Button::new(RichText::new(save_label).size(18.0).strong())).clicked() {
                action = Some(SettingsAction::Save);
            }
            if !self.first_run && ui.add_sized([bw, 44.0], egui::Button::new(RichText::new("Back to call").size(18.0))).clicked() {
                action = Some(SettingsAction::Back);
            }
        });
        action
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Closing the window hangs up the call first.
        if ui.ctx().input(|i| i.viewport().close_requested())
            && let Screen::Call { shared } = &self.screen
        {
            let done = matches!(shared.status(), Status::Ended | Status::Error(_));
            let waited = self.closing_since.get_or_insert_with(std::time::Instant::now).elapsed();
            if !done && waited < Duration::from_millis(1500) {
                self.stop_call();
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
        }
        if let Some(t) = self.closing_since
            && let Screen::Call { shared } = &self.screen
            && (matches!(shared.status(), Status::Ended | Status::Error(_)) || t.elapsed() > Duration::from_millis(1500))
        {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }

        egui::CentralPanel::default().show(ui, |ui| match self.screen {
            Screen::Settings(_) => self.settings_ui(ui),
            Screen::Call { .. } => self.call_ui(ui),
        });
        // Keep the status (talking / listening) fresh.
        ui.ctx().request_repaint_after(Duration::from_millis(250));
    }
}
