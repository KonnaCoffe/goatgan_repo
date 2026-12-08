//! The screens.

use std::path::{Component, Path, Prefix};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

use eframe::egui::{self, vec2, Color32, FontFamily, RichText, Ui};
use goatgan_settings::{check_base_url, check_listen, Settings};

use crate::install::{self, Action, Found, Outcome, Stage, VERSION};
use crate::text::{Text, EN, KO};

const NAVY: Color32 = Color32::from_rgb(27, 29, 46);
const ORANGE: Color32 = Color32::from_rgb(232, 110, 40);
const MARKED: Color32 = Color32::from_rgb(242, 154, 98);
const ACCENT: Color32 = Color32::from_rgb(75, 79, 214);
const INK: Color32 = Color32::from_rgb(28, 28, 33);
const GREY: Color32 = Color32::from_rgb(107, 107, 118);
const FAINT: Color32 = Color32::from_rgb(143, 147, 173);
const BAD: Color32 = Color32::from_rgb(180, 37, 37);
const FACE: &[u8] = include_bytes!("../../../docs/brand/face.png");
const MODES: [&str; 3] = ["auto", "online", "offline"];

#[derive(Clone, PartialEq)]
enum Page {
    Welcome,
    /// Installed already, or a configuration is left: what to do with it.
    Choose,
    Server,
    Storage,
    Review,
    Installing,
    Done,
    Removed,
    Failed(String),
    Newer(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Choice {
    Keep,
    Change,
    Clean,
    Remove,
}

#[derive(Clone)]
struct Form {
    port: String,
    url: String,
    data: String,
    mode: usize,
    firewall: bool,
    check: bool,
    remote: bool,
}

impl Form {
    fn from(settings: &Settings) -> Self {
        let listen = settings.listen.clone().unwrap_or_else(|| ":8081".into());
        let data = settings.data_dir.clone().unwrap_or_else(|| "data".into());
        Self {
            port: listen.strip_prefix(':').unwrap_or(&listen).to_string(),
            url: settings.base_url.clone().unwrap_or_default(),
            data: install::config_dir().join(data).display().to_string(),
            mode: MODES
                .iter()
                .position(|m| settings.network_mode.as_deref() == Some(m))
                .unwrap_or(0),
            firewall: false,
            check: settings.update_check.unwrap_or(false),
            remote: settings.update_remote.unwrap_or(false),
        }
    }

    fn listen(&self) -> String {
        let port = self.port.trim();
        if port.contains(':') {
            port.into()
        } else {
            format!(":{port}")
        }
    }

    fn port_number(&self) -> Option<u16> {
        let listen = self.listen();
        check_listen(&listen).ok()?;
        listen.rsplit(':').next()?.parse().ok()
    }

    fn url(&self) -> &str {
        self.url.trim().trim_end_matches('/')
    }

    fn url_ok(&self) -> bool {
        self.url().is_empty() || (check_base_url(self.url()).is_ok() && !self.url.contains('"'))
    }

    fn data_ok(&self) -> bool {
        let path = Path::new(self.data.trim());
        let drive = matches!(
            path.components().next(),
            Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_))
        );
        drive && path.is_absolute() && !self.data.contains('"')
    }

    /// Files that are not Goatgan Repo's: the installation refuses such a folder.
    fn data_taken(&self) -> bool {
        let path = Path::new(self.data.trim());
        !path.join("goatgan.db").is_file()
            && std::fs::read_dir(path).is_ok_and(|mut files| files.next().is_some())
    }
}

struct App {
    t: &'static Text,
    page: Page,
    found: Found,
    form: Form,
    /// The form as setup opened it.
    start: Form,
    /// Whether an existing configuration could be read.
    readable: bool,
    /// The form from the existing configuration.
    current: Form,
    choice: Choice,
    /// A removal also deletes settings and data.
    delete_data: bool,
    /// The folders a clean installation deletes were acknowledged.
    confirmed: bool,
    /// What a clean installation or a removal with data deletes.
    folders: Vec<std::path::PathBuf>,
    /// The port last tried, and whether it was taken.
    port_busy: (String, bool),
    result: Option<Receiver<Result<Outcome, String>>>,
    hero: egui::TextureHandle,
    face: egui::TextureHandle,
    #[cfg(debug_assertions)]
    shot: Option<(String, u32)>,
}

fn texture(ctx: &egui::Context, name: &str, bytes: &[u8]) -> egui::TextureHandle {
    let image = image::load_from_memory(bytes)
        .expect("built-in image")
        .to_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    ctx.load_texture(
        name,
        egui::ColorImage::from_rgba_unmultiplied(size, &image),
        egui::TextureOptions::LINEAR,
    )
}

/// Windows' own fonts. Malgun Gothic holds the Korean text and comes second,
/// because it draws a backslash as the won sign.
fn fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    for (name, file, family, at) in [
        ("segoe", "segoeui.ttf", FontFamily::Proportional, 0),
        ("malgun", "malgun.ttf", FontFamily::Proportional, 1),
        ("consolas", "consola.ttf", FontFamily::Monospace, 0),
        ("malgun-mono", "malgun.ttf", FontFamily::Monospace, 1),
    ] {
        let Ok(bytes) = std::fs::read(format!(r"{root}\Fonts\{file}")) else {
            continue;
        };
        fonts
            .font_data
            .insert(name.into(), Arc::new(egui::FontData::from_owned(bytes)));
        let list = fonts.families.entry(family).or_default();
        list.insert(at.min(list.len()), name.into());
    }
    ctx.set_fonts(fonts);
}

fn style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Light);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.spacing.button_padding = vec2(14.0, 6.0);
        s.spacing.interact_size.y = 28.0;
        s.visuals.selection.bg_fill = ACCENT;
        s.visuals.selection.stroke.color = Color32::WHITE;
        let line = egui::Stroke::new(1.0, Color32::from_rgb(217, 217, 224));
        s.visuals.widgets.inactive.bg_stroke = line;
        s.visuals.widgets.noninteractive.bg_stroke.color = Color32::from_rgb(232, 232, 236);
    });
}

/// The primary language of the Windows display language.
fn ui_language() -> u16 {
    extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    // SAFETY: takes no arguments and returns a language identifier.
    unsafe { GetUserDefaultUILanguage() & 0x3ff }
}

fn title(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(21.0).color(INK));
    ui.add_space(12.0);
}

fn field(ui: &mut Ui, text: &str) {
    ui.add_space(8.0);
    ui.label(RichText::new(text).color(INK));
}

fn note(ui: &mut Ui, text: &str, color: Color32) {
    ui.label(RichText::new(text).size(12.0).color(color));
}

fn input(ui: &mut Ui, value: &mut String, width: f32) {
    ui.add(
        egui::TextEdit::singleline(value)
            .desired_width(width)
            .margin(vec2(10.0, 7.0)),
    );
}

/// A track as wide as the page, so the bar reads as one from the start.
fn progress_bar(ui: &mut Ui, done: f32) {
    ui.label(
        RichText::new(format!("{:.0}%", done * 100.0))
            .size(13.0)
            .color(GREY),
    );
    let size = vec2(ui.available_width(), 8.0);
    let (track, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let grey = Color32::from_rgb(232, 232, 236);
    ui.painter().rect_filled(track, 4.0, grey);
    let mut filled = track;
    filled.set_width(track.width() * done.clamp(0.0, 1.0));
    ui.painter().rect_filled(filled, 4.0, ACCENT);
}

fn primary(ui: &mut Ui, label: &str, enabled: bool) -> bool {
    let button = egui::Button::new(RichText::new(label).color(Color32::WHITE))
        .fill(ACCENT)
        .min_size(vec2(84.0, 34.0));
    ui.add_enabled(enabled, button).clicked()
}

fn plain(ui: &mut Ui, label: &str) -> bool {
    ui.add(egui::Button::new(label).min_size(vec2(84.0, 34.0)))
        .clicked()
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        fonts(&cc.egui_ctx);
        style(&cc.egui_ctx);
        let found = install::found();
        let current = std::fs::read_to_string(install::config_dir().join("goatgan.yaml"))
            .ok()
            .and_then(|t| Settings::read(&t).ok());
        let form = Form::from(current.as_ref().unwrap_or(&Settings::default()));
        let page = match &found {
            Found::Nothing => Page::Welcome,
            Found::Config | Found::Older | Found::Same => Page::Choose,
            Found::Newer(v) => Page::Newer(v.clone()),
        };
        let korean = ui_language() == 0x12; // LANG_KOREAN
        #[allow(unused_mut)]
        let mut app = Self {
            t: if korean { &KO } else { &EN },
            page,
            found,
            start: form.clone(),
            form,
            readable: current.is_some(),
            current: Form::from(current.as_ref().unwrap_or(&Settings::default())),
            choice: Choice::Keep,
            delete_data: false,
            confirmed: false,
            folders: install::data_folders(),
            port_busy: Default::default(),
            result: None,
            hero: texture(
                &cc.egui_ctx,
                "hero",
                include_bytes!("../../goatgan-server/console/brand/login-hero.webp"),
            ),
            face: texture(
                &cc.egui_ctx,
                "face",
                FACE,
            ),
            #[cfg(debug_assertions)]
            shot: std::env::var("GOATGAN_SETUP_SHOT").ok().map(|p| (p, 0)),
        };
        #[cfg(debug_assertions)]
        app.preview();
        app
    }

    fn installed(&self) -> bool {
        matches!(self.found, Found::Older | Found::Same)
    }

    /// The existing configuration is being changed.
    fn redo(&self) -> bool {
        self.choice == Choice::Change
    }

    /// Whether the chosen port is taken. The installed service may hold its own.
    fn port_taken(&mut self) -> bool {
        if self.port_busy.0 != self.form.port {
            let own = self.installed() && self.form.port == self.current.port;
            let taken = !own
                && self
                    .form
                    .port_number()
                    .is_some_and(|p| std::net::TcpListener::bind(("0.0.0.0", p)).is_err());
            self.port_busy = (self.form.port.clone(), taken);
        }
        self.port_busy.1
    }

    /// A chosen folder the installation would refuse. The one in use stays.
    fn data_blocked(&self) -> bool {
        self.form.data != self.start.data && self.form.data_taken()
    }

    /// The MSI's public properties for this run.
    fn properties(&self) -> Vec<(&'static str, String)> {
        let (f, s) = (&self.form, &self.start);
        let mut p = Vec::new();
        if self.found != Found::Nothing && matches!(self.choice, Choice::Keep | Choice::Remove) {
            return p;
        }
        // A new file takes every answer; a changed one only what was touched.
        let new = !self.redo();
        let flag = |b: bool| String::from(if b { "1" } else { "0" });
        if new || f.port != s.port {
            p.push(("GOATGAN_LISTEN", f.listen()));
        }
        if f.url != s.url || (new && !f.url().is_empty()) {
            let url = if f.url().is_empty() { "-" } else { f.url() };
            p.push(("GOATGAN_URL", url.into()));
        }
        // The default folder stays relative in a new file.
        if f.data.trim() != s.data {
            p.push(("GOATGAN_DATA", f.data.trim().into()));
        }
        if new || f.mode != s.mode {
            p.push(("GOATGAN_MODE", MODES[f.mode].into()));
        }
        if new || f.check != s.check {
            p.push(("GOATGAN_CHECK", flag(f.check)));
        }
        if new || f.remote != s.remote {
            p.push(("GOATGAN_REMOTE", flag(f.remote)));
        }
        if f.firewall {
            p.push(("GOATGAN_FIREWALL", flag(true)));
        }
        if self.redo() {
            p.push(("GOATGAN_REPLACE", flag(true)));
        }
        p
    }

    fn start_install(&mut self, ctx: &egui::Context) {
        let properties = self.properties();
        let action = match self.choice {
            Choice::Remove => Action::Remove {
                delete: self.delete_data,
            },
            choice => Action::Install {
                clean: choice == Choice::Clean,
            },
        };
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(install::run(action, &properties));
            ctx.request_repaint();
        });
        self.result = Some(rx);
        self.page = Page::Installing;
    }

    fn deletions(&self, ui: &mut Ui) {
        for folder in &self.folders {
            note(ui, &folder.display().to_string(), BAD);
        }
    }

    fn choose(&mut self, ui: &mut Ui) {
        let t = self.t;
        let installed = self.installed();
        title(ui, if installed { t.again } else { t.existing });
        let keep = match self.found {
            Found::Older => t.keep_update,
            Found::Same => t.keep,
            _ => t.keep_install,
        };
        ui.radio_value(&mut self.choice, Choice::Keep, keep);
        ui.add_enabled_ui(self.readable, |ui| {
            ui.radio_value(&mut self.choice, Choice::Change, t.redo);
        });
        ui.radio_value(&mut self.choice, Choice::Clean, t.clean);
        if installed {
            ui.radio_value(&mut self.choice, Choice::Remove, t.remove);
        }
        ui.add_space(10.0);
        match self.choice {
            Choice::Keep => {}
            Choice::Change => note(ui, t.redo_note, GREY),
            Choice::Clean => {
                self.deletions(ui);
                ui.checkbox(&mut self.confirmed, t.confirm);
            }
            Choice::Remove => {
                ui.checkbox(&mut self.delete_data, t.delete_data);
                if self.delete_data {
                    self.deletions(ui);
                }
            }
        }
        if !self.readable {
            note(ui, t.unreadable, BAD);
        }
    }

    fn console_url(&self) -> String {
        if !self.form.url().is_empty() {
            return format!("{}/console/", self.form.url());
        }
        let port = self.form.port_number().unwrap_or(8081);
        format!("http://localhost:{port}/console/")
    }

    fn yaml_preview(&self, ui: &mut Ui) {
        let f = &self.form;
        let (server, storage) = (self.page == Page::Server, self.page == Page::Storage);
        ui.label(
            RichText::new("goatgan.yaml")
                .monospace()
                .size(12.0)
                .color(FAINT),
        );
        ui.add_space(6.0);
        let url_key = if f.url().is_empty() {
            "  # baseUrl:"
        } else {
            "  baseUrl: "
        };
        let (check, remote) = (f.check.to_string(), f.remote.to_string());
        let listen = format!("\"{}\"", f.listen());
        let chars: Vec<char> = f.data.chars().collect();
        let data: String = match chars.len().checked_sub(24) {
            Some(skip) if skip > 0 => std::iter::once('…')
                .chain(chars[skip..].iter().copied())
                .collect(),
            _ => f.data.clone(),
        };
        ui.spacing_mut().item_spacing.y = 4.0;
        for (key, value, marked) in [
            ("server:", "", false),
            ("  listen: ", listen.as_str(), server),
            (url_key, f.url(), server),
            ("data:", "", false),
            ("  dir: ", data.as_str(), storage),
            ("network:", "", false),
            ("  mode: ", MODES[f.mode], server),
            ("update:", "", false),
            ("  check: ", check.as_str(), storage),
            ("  remote: ", remote.as_str(), storage),
        ] {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.spacing_mut().interact_size.y = 14.0;
                ui.label(RichText::new(key).monospace().size(12.0).color(FAINT));
                if !value.is_empty() {
                    let value = RichText::new(value).monospace().size(12.0);
                    let value = if marked {
                        value.color(NAVY).background_color(MARKED)
                    } else {
                        value.color(Color32::from_gray(237))
                    };
                    ui.add(egui::Label::new(value).truncate());
                }
            });
        }
    }

    fn side(&self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.add(egui::Image::new(&self.face).fit_to_exact_size(vec2(40.0, 40.0)));
            ui.spacing_mut().item_spacing.x = 5.0;
            ui.label(RichText::new("Goatgan").size(17.0).color(Color32::WHITE));
            ui.label(RichText::new("Repo").size(17.0).color(ORANGE));
        });
        ui.add_space(18.0);
        match self.page {
            Page::Server | Page::Storage | Page::Review => self.yaml_preview(ui),
            _ => {
                ui.add_space(30.0);
                ui.vertical_centered(|ui| {
                    ui.add(egui::Image::new(&self.hero).max_width(220.0));
                });
            }
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.label(RichText::new(VERSION).size(12.0).color(FAINT));
        });
    }

    fn content(&mut self, ui: &mut Ui) {
        let t = self.t;
        match self.page.clone() {
            Page::Welcome => {
                ui.add_space(90.0);
                title(ui, t.welcome);
            }
            Page::Newer(version) => {
                ui.add_space(70.0);
                title(ui, t.newer);
                note(ui, &format!("{version} > {VERSION}"), GREY);
            }
            Page::Choose => self.choose(ui),
            Page::Server => {
                title(ui, t.server);
                field(ui, t.port);
                input(ui, &mut self.form.port, 120.0);
                if self.form.port_number().is_none() {
                    note(ui, t.port_range, BAD);
                } else if self.port_taken() {
                    note(ui, t.port_used, BAD);
                }
                field(ui, t.url);
                input(ui, &mut self.form.url, f32::INFINITY);
                if !self.form.url_ok() {
                    note(ui, t.url_bad, BAD);
                }
                field(ui, t.mode);
                ui.horizontal(|ui| {
                    for (i, name) in t.modes.iter().enumerate() {
                        ui.selectable_value(&mut self.form.mode, i, *name);
                    }
                });
            }
            Page::Storage => {
                title(ui, t.storage);
                field(ui, t.data);
                ui.horizontal(|ui| {
                    let width = ui.available_width() - 120.0;
                    input(ui, &mut self.form.data, width);
                    if ui.button(t.browse).clicked() {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            self.form.data = dir.display().to_string();
                        }
                    }
                });
                if !self.form.data_ok() {
                    note(ui, t.data_bad, BAD);
                } else if self.data_blocked() {
                    note(ui, t.data_taken, BAD);
                } else if self.redo() && self.form.data != self.start.data {
                    note(ui, t.data_moved, BAD);
                }
                ui.add_space(12.0);
                ui.checkbox(&mut self.form.firewall, t.firewall);
                ui.checkbox(&mut self.form.check, t.check);
                ui.checkbox(&mut self.form.remote, t.remote);
            }
            Page::Review => {
                title(ui, t.review);
                let program = install::program_dir().display().to_string();
                let config = install::config_dir().join("goatgan.yaml");
                let config = config.display().to_string();
                let rule = if self.form.firewall { t.add } else { t.no_add };
                for (name, value) in [
                    (t.program, program.as_str()),
                    (t.config, config.as_str()),
                    (t.firewall_rule, rule),
                ] {
                    field(ui, name);
                    note(ui, value, GREY);
                }
                if self.choice == Choice::Clean {
                    field(ui, t.deletes);
                    self.deletions(ui);
                }
            }
            Page::Installing => {
                ui.add_space(90.0);
                let now = install::progress();
                title(
                    ui,
                    match now.stage {
                        Stage::Removing => t.removing,
                        Stage::Deleting => t.deleting,
                        Stage::Installing => t.installing,
                        Stage::Starting => t.starting,
                    },
                );
                // The whole run: removal, then installation, then the service.
                let (from, to) = match (self.choice, now.stage) {
                    (Choice::Remove, Stage::Removing) => (0.0, 0.9),
                    (Choice::Remove, _) => (0.9, 1.0),
                    (Choice::Clean, Stage::Removing) => (0.0, 0.3),
                    (Choice::Clean, Stage::Deleting) => (0.3, 0.35),
                    (Choice::Clean, Stage::Installing) => (0.35, 0.85),
                    (_, Stage::Starting) => (0.85, 1.0),
                    _ => (0.0, 0.85),
                };
                let done = from + (to - from) * now.done;
                progress_bar(ui, done);
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
            }
            Page::Removed => {
                ui.add_space(70.0);
                title(ui, t.removed);
                let what = if self.delete_data {
                    t.removed_deleted
                } else {
                    t.removed_kept
                };
                note(ui, what, GREY);
            }
            Page::Done => {
                ui.add_space(70.0);
                title(ui, t.done);
                note(ui, t.done_next, GREY);
                ui.add_space(8.0);
                ui.label(RichText::new(self.console_url()).monospace().color(ACCENT));
            }
            Page::Failed(why) => {
                ui.add_space(50.0);
                title(ui, t.failed);
                ui.add(egui::Label::new(RichText::new(why).monospace().size(12.0)).wrap());
            }
        }
    }

    fn footer(&mut self, ui: &mut Ui) {
        let t = self.t;
        let ctx = ui.ctx().clone();
        let close = || ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        ui.horizontal_centered(|ui| {
            let cancellable = !matches!(
                self.page,
                Page::Installing
                    | Page::Done
                    | Page::Removed
                    | Page::Failed(_)
                    | Page::Newer(_)
            );
            let cancel = egui::Button::new(RichText::new(t.cancel).color(GREY)).frame(false);
            if cancellable && ui.add(cancel).clicked() {
                close();
            }
            ui.with_layout(
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| match self.page.clone() {
                    Page::Welcome => {
                        if primary(ui, t.next, true) {
                            self.page = Page::Server;
                        }
                    }
                    Page::Choose => match self.choice {
                        Choice::Keep => {
                            let label = match self.found {
                                Found::Older => t.update,
                                Found::Same => t.reinstall,
                                _ => t.install,
                            };
                            if primary(ui, label, true) {
                                self.start_install(&ctx);
                            }
                        }
                        Choice::Remove => {
                            if primary(ui, t.remove, true) {
                                self.start_install(&ctx);
                            }
                        }
                        choice => {
                            let ok = choice == Choice::Change || self.confirmed;
                            if primary(ui, t.next, ok) {
                                let form = if choice == Choice::Change {
                                    self.current.clone()
                                } else {
                                    Form::from(&Settings::default())
                                };
                                self.start = form.clone();
                                self.form = form;
                                self.port_busy = Default::default();
                                self.page = Page::Server;
                            }
                        }
                    },
                    Page::Server => {
                        let ok = self.form.port_number().is_some()
                            && !self.port_taken()
                            && self.form.url_ok();
                        if primary(ui, t.next, ok) {
                            self.page = Page::Storage;
                        }
                        if plain(ui, t.back) {
                            self.page = if self.found == Found::Nothing {
                                Page::Welcome
                            } else {
                                Page::Choose
                            };
                        }
                    }
                    Page::Storage => {
                        if primary(ui, t.next, self.form.data_ok() && !self.data_blocked()) {
                            self.page = Page::Review;
                        }
                        if plain(ui, t.back) {
                            self.page = Page::Server;
                        }
                    }
                    Page::Review => {
                        if primary(ui, t.install, true) {
                            self.start_install(&ctx);
                        }
                        if plain(ui, t.back) {
                            self.page = Page::Storage;
                        }
                    }
                    Page::Installing => {}
                    Page::Done => {
                        if primary(ui, t.open, true) {
                            // explorer.exe hands the address to the user's browser,
                            // which then does not run elevated.
                            let _ = std::process::Command::new("explorer.exe")
                                .arg(self.console_url())
                                .spawn();
                            close();
                        }
                        if plain(ui, t.close) {
                            close();
                        }
                    }
                    Page::Removed | Page::Failed(_) | Page::Newer(_) => {
                        if plain(ui, t.close) {
                            close();
                        }
                    }
                },
            );
        });
    }

    fn language(&mut self, ui: &mut Ui) {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
            let korean = self.t.title == KO.title;
            egui::ComboBox::from_id_salt("language")
                .selected_text(if korean { "한국어" } else { "English" })
                .show_ui(ui, |ui| {
                    for (name, text, on) in [("한국어", &KO, korean), ("English", &EN, !korean)]
                    {
                        if ui.selectable_label(on, name).clicked() {
                            self.t = text;
                            ui.ctx()
                                .send_viewport_cmd(egui::ViewportCommand::Title(text.title.into()));
                        }
                    }
                });
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(result) = self.result.as_ref().and_then(|r| r.try_recv().ok()) {
            self.result = None;
            self.page = match result {
                Ok(Outcome::Installed) => Page::Done,
                Ok(Outcome::NotStarted) => Page::Failed(self.t.not_started.into()),
                Ok(Outcome::Removed) => Page::Removed,
                Err(why) => Page::Failed(why),
            };
        }
        // Closing would stop the installation halfway: the window stays until the end.
        if self.page == Page::Installing && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        egui::Panel::left("side")
            .resizable(false)
            .show_separator_line(false)
            .exact_size(292.0)
            .frame(egui::Frame::new().fill(NAVY).inner_margin(18))
            .show(ui, |ui| self.side(ui));
        let white = |y| {
            egui::Frame::new()
                .fill(Color32::WHITE)
                .inner_margin(egui::Margin::symmetric(30, y))
        };
        egui::Panel::bottom("footer")
            .resizable(false)
            .exact_size(62.0)
            .frame(white(12))
            .show(ui, |ui| self.footer(ui));
        egui::CentralPanel::default()
            .frame(white(18))
            .show(ui, |ui| {
                self.language(ui);
                self.content(ui);
            });
        #[cfg(debug_assertions)]
        self.screenshot(&ctx);
    }
}

/// Looking at one screen from a debug build: `GOATGAN_SETUP_PAGE`,
/// `GOATGAN_SETUP_LANG` and `GOATGAN_SETUP_SHOT` (a PNG to write, then exit).
#[cfg(debug_assertions)]
impl App {
    fn preview(&mut self) {
        match std::env::var("GOATGAN_SETUP_LANG").as_deref() {
            Ok("en") => self.t = &EN,
            Ok("ko") => self.t = &KO,
            _ => {}
        }
        self.page = match std::env::var("GOATGAN_SETUP_PAGE").as_deref() {
            Ok("server") => Page::Server,
            Ok("storage") => Page::Storage,
            Ok("review") => Page::Review,
            Ok("choose") => {
                self.found = Found::Same;
                Page::Choose
            }
            Ok("clean") => {
                self.found = Found::Same;
                self.choice = Choice::Clean;
                Page::Choose
            }
            Ok("remove") => {
                self.found = Found::Same;
                self.choice = Choice::Remove;
                self.delete_data = true;
                Page::Choose
            }
            Ok("installing") => Page::Installing,
            Ok("done") => Page::Done,
            _ => return,
        };
    }

    fn screenshot(&mut self, ctx: &egui::Context) {
        let Some((path, frames)) = &mut self.shot else {
            return;
        };
        *frames += 1;
        if *frames == 8 {
            let (path, done) = (path.clone(), ctx.clone());
            let save = egui::ScreenshotCallback::new(move |image| {
                let [w, h] = image.resolution();
                let bytes: Vec<u8> = image.pixels().iter().flat_map(|p| p.to_array()).collect();
                let kind = image::ExtendedColorType::Rgba8;
                image::save_buffer(path, &bytes, w as u32, h as u32, kind)
                    .expect("save the screenshot");
                done.send_viewport_cmd(egui::ViewportCommand::Close);
                done.request_repaint();
            });
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(save));
        }
        ctx.request_repaint();
    }
}

pub fn run() -> eframe::Result {
    let face = image::load_from_memory(FACE)
        .expect("built-in image")
        .to_rgba8();
    let icon = egui::IconData {
        width: face.width(),
        height: face.height(),
        rgba: face.into_raw(),
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([800.0, 508.0])
            .with_icon(icon)
            .with_resizable(false)
            .with_maximize_button(false),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "Goatgan Repo Setup",
        options,
        Box::new(|cc| {
            let app = App::new(cc);
            cc.egui_ctx
                .send_viewport_cmd(egui::ViewportCommand::Title(app.t.title.into()));
            Ok(Box::new(app))
        }),
    )
}
