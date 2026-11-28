use std::sync::{Arc, RwLock};

use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

use crate::config::{Appearance, Config, PanelCfg, PanelKind};
use crate::emotes::EmoteCatalog;
use crate::images::{ImageCache, WebpAnimationLoader};
use crate::model::{Entry, Platform, StreamInfo};
use crate::providers::{ConnectionStatus, ProviderEvent, streamx, twitch};
use crate::ui::timeline::Timeline;
use crate::ui::{self, row, NEAR_BOTTOM_PX};
use crate::update::{self, UpdateState};

/// How often unused emote textures are looked for, in seconds.
const IMAGE_GC_INTERVAL: f64 = 1.0;

pub struct SourceState {
    pub cfg: PanelCfg,
    pub status: ConnectionStatus,
    pub error: Option<String>,
    pub catalog: Arc<RwLock<EmoteCatalog>>,
    /// Twitch only: title and category of the stream behind the channel.
    pub info: Option<StreamInfo>,
}

pub struct App {
    pub timeline: Timeline,
    pub sources: Vec<SourceState>,
    pub config_error: Option<String>,
    tx: UnboundedSender<ProviderEvent>,
    rx: UnboundedReceiver<ProviderEvent>,
    runtime: tokio::runtime::Runtime,
    ctx: egui::Context,
    handles: Vec<Option<JoinHandle<()>>>,
    pending_reconnects: Vec<bool>,
    spawn_enabled: bool,
    config: Config,
    config_path: std::path::PathBuf,
    appearance: Appearance,
    fonts: Option<Vec<String>>,
    font_query: String,
    settings_open: bool,
    update_state: UpdateState,
    update_rx: Option<UnboundedReceiver<UpdateState>>,
    webp_loader: Option<Arc<WebpAnimationLoader>>,
    image_cache: ImageCache,
    last_image_gc: f64,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        config: Config,
        config_error: Option<String>,
    ) -> Self {
        egui_extras::install_image_loaders(&cc.egui_ctx);
        let webp_loader = Arc::new(WebpAnimationLoader::default());
        cc.egui_ctx.add_texture_loader(webp_loader.clone());
        cc.egui_ctx.set_visuals(egui::Visuals::dark());

        let mut app = Self::build(config, cc.egui_ctx.clone());
        app.config_error = config_error;
        app.webp_loader = Some(webp_loader.clone());
        app.spawn_enabled = true;
        crate::settings::apply(&cc.egui_ctx, &app.appearance);
        webp_loader.set_animation(app.appearance.animate_emotes, app.appearance.emote_fps);
        if app.config.updates.check {
            let (tx, rx) = mpsc::unbounded_channel();
            app.update_rx = Some(rx);
            std::thread::spawn(move || update::check(tx));
        }
        app.spawn_all();
        app
    }

    pub fn build(config: Config, ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let sources = config
            .panel
            .iter()
            .map(|cfg| SourceState {
                cfg: cfg.clone(),
                status: ConnectionStatus::Connecting,
                error: None,
                catalog: Arc::new(RwLock::new(EmoteCatalog::new())),
                info: None,
            })
            .collect::<Vec<_>>();
        let pending_reconnects = vec![false; sources.len()];
        let appearance = config.appearance.clone();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("lechat-net")
            .enable_all()
            .build()
            .expect("tokio runtime");

        Self {
            timeline: Timeline::new(),
            sources,
            config_error: None,
            tx,
            rx,
            runtime,
            ctx,
            handles: Vec::new(),
            pending_reconnects,
            spawn_enabled: false,
            config,
            config_path: Config::default_path(),
            appearance,
            fonts: None,
            font_query: String::new(),
            settings_open: false,
            update_state: UpdateState::Disabled,
            update_rx: None,
            webp_loader: None,
            image_cache: ImageCache::new(),
            last_image_gc: 0.0,
        }
    }

    fn spawn_all(&mut self) {
        if !self.spawn_enabled {
            return;
        }
        for handle in self.handles.drain(..).flatten() {
            handle.abort();
        }
        self.handles = (0..self.sources.len()).map(|_| None).collect();
        for index in 0..self.sources.len() {
            self.spawn_source(index);
        }
    }

    fn spawn_source(&mut self, index: usize) {
        let source = &self.sources[index];
        let handle = match source.cfg.kind {
            PanelKind::Twitch => self.runtime.spawn(twitch::run(
                index,
                source.cfg.channel.clone(),
                source.catalog.clone(),
                self.tx.clone(),
                self.ctx.clone(),
            )),
            PanelKind::Streamx => self.runtime.spawn(streamx::run(
                index,
                source.cfg.clone(),
                self.tx.clone(),
                self.ctx.clone(),
            )),
        };
        if self.handles.len() <= index {
            self.handles.resize_with(index + 1, || None);
        }
        self.handles[index] = Some(handle);
    }

    pub fn request_reconnect_all(&mut self) {
        self.pending_reconnects.fill(true);
        for source in &mut self.sources {
            source.status = ConnectionStatus::Connecting;
        }
        self.spawn_all();
    }

    #[cfg(test)]
    pub fn pending_reconnects(&self) -> Vec<bool> {
        self.pending_reconnects.clone()
    }

    fn start_update_check(&mut self) {
        let (tx, rx) = mpsc::unbounded_channel();
        self.update_rx = Some(rx);
        self.update_state = UpdateState::Checking;
        std::thread::spawn(move || update::check(tx));
    }

    fn drain_events(&mut self) {
        let mut applied = false;
        while let Ok(event) = self.rx.try_recv() {
            self.apply_event(event);
            applied = true;
        }
        if applied {
            self.ctx.request_repaint();
        }
    }

    /// Drops decoded frames and textures of emotes that are no longer painted.
    /// egui keeps every loaded image until it is told otherwise, so without
    /// this the caches grow for the whole session.
    fn gc_images(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|input| input.time);
        if now - self.last_image_gc < IMAGE_GC_INTERVAL {
            return;
        }
        self.last_image_gc = now;

        let Some(loader) = self.webp_loader.as_ref() else {
            return;
        };
        let painted = loader.take_painted();
        let bytes = loader.cached_bytes();
        self.image_cache.touch(now, &painted);
        let victims = self.image_cache.evict(now, &painted, bytes);
        if victims.is_empty() {
            return;
        }
        tracing::debug!(
            count = victims.len(),
            bytes,
            "сброшены неиспользуемые эмоуты"
        );
        for uri in victims {
            ctx.forget_image(&uri);
        }
        // Decoding allocates and frees a lot of small buffers; glibc keeps
        // those pages instead of returning them, which counts as RSS.
        crate::util::release_free_memory();
    }

    pub fn apply_event(&mut self, event: ProviderEvent) {
        match event {
            ProviderEvent::Status(index, status) => {
                if let Some(source) = self.sources.get_mut(index) {
                    source.status = status;
                    if status == ConnectionStatus::Connected {
                        source.error = None;
                    }
                }
            }
            ProviderEvent::Error(index, error) => {
                if let Some(source) = self.sources.get_mut(index) {
                    source.error = Some(error);
                    source.status = ConnectionStatus::Failed;
                }
            }
            ProviderEvent::Note(text) => {
                let ts = chrono::Utc::now().timestamp_millis();
                self.timeline.push_note(text, ts);
            }
            ProviderEvent::Message(message) => {
                self.timeline.insert_sorted(Entry::Msg(message));
                if !self.timeline.follow {
                    self.timeline.unread += 1;
                }
            }
            ProviderEvent::History(messages) => {
                for message in messages {
                    self.timeline.insert_sorted(Entry::Msg(message));
                }
            }
            ProviderEvent::StreamInfo(index, info) => {
                if let Some(source) = self.sources.get_mut(index) {
                    source.info = Some(info);
                }
            }
        }
    }


    fn settings_window(&mut self, ctx: &egui::Context) {
        if self.fonts.is_none() {
            self.fonts = Some(crate::settings::available_fonts());
        }
        let fonts = self.fonts.clone().unwrap_or_default();

        let mut appearance = self.appearance.clone();
        let mut updates_check = self.config.updates.check;
        let mut check_now = false;
        let update_running = self.update_state == UpdateState::Checking;
        let mut query = self.font_query.clone();
        let mut open = self.settings_open;
        let mut changed = false;

        egui::Window::new("Настройки")
            .open(&mut open)
            .resizable(false)
            .default_width(340.0)
            .show(ctx, |ui| {
                let size = ui.add(
                    egui::Slider::new(&mut appearance.font_size, 11.0..=24.0)
                        .step_by(0.5)
                        .text("размер шрифта"),
                );
                changed |= size.changed();

                changed |= ui
                    .checkbox(&mut appearance.show_time, "показывать время")
                    .changed();
                ui.add_enabled_ui(appearance.show_time, |ui| {
                    changed |= ui
                        .checkbox(&mut appearance.show_seconds, "с секундами")
                        .changed();
                });
                changed |= ui
                    .add(
                        egui::Slider::new(&mut appearance.emote_scale, 0.5..=3.0)
                            .step_by(0.05)
                            .text("размер эмоутов"),
                    )
                    .changed();
                changed |= ui
                    .add(
                        egui::Slider::new(&mut appearance.emote_offset, -12.0..=12.0)
                            .step_by(0.5)
                            .text("сдвиг эмоутов по вертикали"),
                    )
                    .changed();
                changed |= ui
                    .checkbox(&mut appearance.animate_emotes, "анимация эмоутов")
                    .changed();
                ui.add_enabled_ui(appearance.animate_emotes, |ui| {
                    changed |= ui
                        .add(
                            egui::Slider::new(
                                &mut appearance.emote_fps,
                                crate::images::MIN_FPS..=crate::images::MAX_FPS,
                            )
                            .step_by(1.0)
                            .text("кадров в секунду"),
                        )
                        .changed();
                });
                changed |= ui
                    .add(
                        egui::Slider::new(&mut appearance.row_gap, 0.0..=24.0)
                            .step_by(0.5)
                            .text("расстояние между строками"),
                    )
                    .changed();
                changed |= ui
                    .checkbox(&mut appearance.show_badges, "показывать значки платформ")
                    .changed();
                changed |= ui
                    .checkbox(&mut updates_check, "проверять обновления")
                    .changed();
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!update_running, egui::Button::new("проверить обновления"))
                        .clicked()
                    {
                        check_now = true;
                    }
                    match &self.update_state {
                        UpdateState::Ready(version) => {
                            ui.label(format!("готово: {version}"));
                        }
                        UpdateState::Available(version) => {
                            ui.label(format!("доступно: {version}"));
                        }
                        UpdateState::Error(error) => {
                            ui.label(format!("ошибка: {error}"));
                        }
                        UpdateState::UpToDate => {
                            ui.label("обновлений нет");
                        }
                        UpdateState::Checking => {
                            ui.label("проверяю…");
                        }
                        UpdateState::Disabled => {
                            ui.label("проверка отключена");
                        }
                    }
                });
                if let Some(path) = crate::update::update_log_path() {
                    ui.label(
                        egui::RichText::new(format!("лог: {}", path.display()))
                            .size(10.0)
                            .color(egui::Color32::from_gray(120)),
                    );
                }

                ui.separator();
                ui.label("шрифт");
                ui.add(
                    egui::TextEdit::singleline(&mut query)
                        .hint_text("поиск шрифта")
                        .desired_width(f32::INFINITY),
                );
                egui::ScrollArea::vertical()
                    .max_height(220.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        if ui
                            .selectable_label(
                                appearance.font_family.is_none(),
                                "по умолчанию (Ubuntu)",
                            )
                            .clicked()
                        {
                            appearance.font_family = None;
                            changed = true;
                        }
                        let needle = query.to_lowercase();
                        for family in &fonts {
                            if !needle.is_empty() && !family.to_lowercase().contains(&needle) {
                                continue;
                            }
                            let selected =
                                appearance.font_family.as_deref() == Some(family.as_str());
                            if ui.selectable_label(selected, family).clicked() {
                                appearance.font_family = Some(family.clone());
                                changed = true;
                            }
                        }
                    });

                ui.separator();
                if ui.button("сбросить").clicked() {
                    appearance = Appearance::default();
                    query.clear();
                    changed = true;
                }
                ui.label(
                    egui::RichText::new(format!(
                        "версия {} · настройки сохраняются в config.toml",
                        env!("CARGO_PKG_VERSION")
                    ))
                    .size(11.0)
                    .color(egui::Color32::from_gray(130)),
                );
            });

        self.settings_open = open;
        self.font_query = query;
        if self.config.updates.check != updates_check {
            self.config.updates.check = updates_check;
            changed = true;
        }
        if check_now {
            self.start_update_check();
        }
        if changed {
            self.appearance = appearance;
            self.config.appearance = self.appearance.clone();
            crate::settings::apply(ctx, &self.appearance);
            if let Some(loader) = &self.webp_loader {
                loader.set_animation(self.appearance.animate_emotes, self.appearance.emote_fps);
            }
            if let Err(err) = self.config.save(&self.config_path) {
                tracing::warn!("не удалось сохранить конфиг: {err:#}");
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_events();
        self.gc_images(ui.ctx());
        if let Some(rx) = &mut self.update_rx
            && let Ok(state) = rx.try_recv()
        {
            self.update_state = state;
        }
        if ui.input(|input| input.key_pressed(egui::Key::F5)) {
            self.request_reconnect_all();
        }

        let sources = &self.sources;
        let mut settings_open = self.settings_open;
        let mut refresh = false;
        let mut restart = false;
        let update_state = self.update_state.clone();
        egui::Panel::top("lechat-status").show(ui, |ui| {
            let (gear, reload, relaunch) = status_bar(
                ui,
                sources,
                self.config_error.as_deref(),
                &update_state,
            );
            if gear {
                settings_open = !settings_open;
            }
            refresh = reload;
            restart = relaunch;
        });
        self.settings_open = settings_open;
        if refresh {
            self.request_reconnect_all();
        }
        if restart {
            restart_now();
        }

        if self.settings_open {
            let ctx = ui.ctx().clone();
            self.settings_window(&ctx);
        }

        let timeline = &mut self.timeline;
        let appearance = &self.appearance;
        egui::CentralPanel::default().show(ui, |ui| {
            feed(ui, timeline, appearance);
        });
    }
}

fn status_bar(
    ui: &mut egui::Ui,
    sources: &[SourceState],
    config_error: Option<&str>,
    update_state: &UpdateState,
) -> (bool, bool, bool) {
    let small_size = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Small)
        .map(|font| font.size)
        .unwrap_or(11.0);
    ui.add_space(4.0);
    let mut gear_clicked = false;
    let mut refresh_clicked = false;
    let mut restart_clicked = false;
    ui.horizontal_wrapped(|ui| {
        if ui.button("⚙").on_hover_text("настройки").clicked() {
            gear_clicked = true;
        }
        for source in sources {
            let platform = Platform::from(source.cfg.kind.clone());
            ui::source_badge(
                ui,
                platform,
                &format!("{} #{}", source.cfg.kind.label(), source.cfg.channel),
            );
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
            ui.painter()
                .circle_filled(rect.center(), 4.0, source.status.color());
            let hint = match &source.error {
                Some(error) => format!(
                    "{} #{} · {}: {error}",
                    source.cfg.kind.label(),
                    source.cfg.channel,
                    source.status.label()
                ),
                None => format!(
                    "{} #{} · {}",
                    source.cfg.kind.label(),
                    source.cfg.channel,
                    source.status.label()
                ),
            };
            response.on_hover_text(hint);
            ui.separator();
        }
        // Title and category of the Twitch stream: the chat socket carries no
        // metadata, so the provider fetches it separately.
        if let Some(source) = sources
            .iter()
            .find(|source| source.cfg.kind == PanelKind::Twitch)
        {
            stream_heading(ui, source, update_state);
        }
        if let Some(error) = config_error {
            ui.colored_label(egui::Color32::from_rgb(0xE0, 0x5C, 0x5C), error);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let refresh = ui.button("↻").on_hover_text("переподключить всё (F5)");
            if refresh.clicked() {
                refresh_clicked = true;
            }
            match update_state {
                UpdateState::Ready(version) => {
                    if ui
                        .button(format!("обновление {version} — перезапустить"))
                        .clicked()
                    {
                        restart_clicked = true;
                    }
                }
                UpdateState::Available(version) => {
                    ui.label(
                        egui::RichText::new(format!(
                            "{version} — обнови через пакетный менеджер"
                        ))
                        .size(small_size)
                        .color(egui::Color32::from_gray(150)),
                    );
                }
                UpdateState::Error(error) => {
                    ui.label(
                        egui::RichText::new("⚠ обновление")
                            .size(small_size)
                            .color(egui::Color32::from_rgb(0xE0, 0xB0, 0x4C)),
                    )
                    .on_hover_text(error);
                }
                _ => {}
            }
        });
    });
    ui.add_space(4.0);
    (gear_clicked, refresh_clicked, restart_clicked)
}

/// Space the right end of the header needs: the refresh button plus, when it
/// is shown, the update notice next to it.
fn right_controls_width(update_state: &UpdateState) -> f32 {
    match update_state {
        UpdateState::Ready(_) | UpdateState::Available(_) => 340.0,
        UpdateState::Error(_) => 140.0,
        UpdateState::Checking | UpdateState::UpToDate | UpdateState::Disabled => 44.0,
    }
}

/// Width a vertical separator takes in a horizontal row
/// ([`egui::Separator`] uses `SeparatorStyle::spacing`).
const SEPARATOR_WIDTH: f32 = 6.0;

/// Title and category of the stream, right after the source indicators.
///
/// The halves are truncated rather than wrapped: they must never push the
/// refresh button off the header, and the full text stays in the tooltip. They
/// are separated by the same hairline the source badges use — a text `|` is
/// drawn by the font and looks different in every family.
fn stream_heading(ui: &mut egui::Ui, source: &SourceState, update_state: &UpdateState) {
    let Some(info) = &source.info else {
        return;
    };
    let remaining = ui.max_rect().right() - ui.cursor().min.x;
    let width = remaining - right_controls_width(update_state) - ui.spacing().item_spacing.x;
    if width < 120.0 {
        return;
    }
    let color = if info.live {
        ui.visuals().text_color()
    } else {
        egui::Color32::from_gray(130)
    };
    let title = info.title_text();
    let category = info.category_text();
    let hint = if info.live {
        format!("Twitch #{} · в эфире\n{}", source.cfg.channel, info.headline())
    } else if info.is_blank() {
        format!("Twitch #{} · не в эфире", source.cfg.channel)
    } else {
        format!(
            "Twitch #{} · не в эфире, показана последняя трансляция\n{}",
            source.cfg.channel,
            info.headline()
        )
    };

    if title.is_empty() || category.is_empty() {
        let only = if title.is_empty() { category } else { title };
        let only = if only.is_empty() { info.headline() } else { only };
        let _ = ui.scope(|ui| {
            ui.set_max_width(width);
            ui.add(heading_label(only, color))
                .on_hover_text(hint);
        });
        return;
    }

    // Both halves exist. The category keeps its natural width unless it would
    // eat more than half of the heading; the title takes what is left.
    let spacing = ui.spacing().item_spacing.x;
    let font = egui::TextStyle::Body.resolve(ui.style());
    let natural = ui
        .painter()
        .layout_no_wrap(category.clone(), font, color)
        .size()
        .x;
    let gaps = spacing * 2.0 + SEPARATOR_WIDTH;
    let category_width = natural.min(((width - gaps) * 0.5).max(0.0));
    let title_width = (width - gaps - category_width).max(0.0);

    let _ = ui.scope(|ui| {
        ui.set_max_width(width);
        ui.scope(|ui| {
            ui.set_max_width(title_width);
            ui.add(heading_label(title, color)).on_hover_text(&hint);
        });
        ui.separator();
        ui.scope(|ui| {
            ui.set_max_width(category_width);
            ui.add(heading_label(category, color)).on_hover_text(&hint);
        });
    });
}

/// One half of the heading: truncated, with the label's own elided tooltip off
/// so the caller's hint is the one that shows.
fn heading_label(text: String, color: egui::Color32) -> egui::Label {
    egui::Label::new(egui::RichText::new(text).color(color))
        .truncate()
        .show_tooltip_when_elided(false)
}

fn restart_now() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).spawn();
    }
    std::process::exit(0);
}

fn feed(ui: &mut egui::Ui, timeline: &mut Timeline, appearance: &Appearance) {
    if ui.input(|input| input.smooth_scroll_delta.y > 1.0) {
        timeline.follow = false;
    }

    // Twitch/streamx render chat rows back-to-back; egui's default vertical
    // item spacing makes the feed look airy.
    ui.spacing_mut().item_spacing.y = appearance.row_gap.clamp(0.0, 24.0);
    let spacing = ui.spacing().item_spacing.y;

    let scroll = egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .stick_to_bottom(timeline.follow);
    let output = scroll.show_viewport(ui, |ui, viewport| {
        timeline.apply_layout(appearance, ui.available_width());
        if timeline.entries.is_empty() {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    egui::RichText::new("ждём сообщения…")
                        .italics()
                        .color(egui::Color32::from_gray(130)),
                );
            });
            return;
        }

        // Laying out a row is what a redraw costs, and the feed holds 500 of
        // them while a dozen fit on screen. Rows outside the viewport are
        // replaced by their measured heights, so only the visible slice is
        // laid out.
        let layout = if timeline.needs_full_measure() {
            // Nothing measured yet (startup, history burst, font or width
            // change): one pass over everything fills the cache for good.
            ui::RowLayout {
                total: 0.0,
                prefix: 0.0,
                range: 0..timeline.entries.len(),
            }
        } else {
            let heights: Vec<f32> = timeline
                .entries
                .iter()
                .map(|entry| {
                    let key = entry.key();
                    timeline.height(&key)
                })
                .collect();
            let layout = ui::layout_rows(&heights, spacing, viewport.min.y, viewport.max.y, 1);
            ui.set_height(layout.total);
            ui.add_space(layout.prefix);
            layout
        };

        for index in layout.range {
            let entry = &timeline.entries[index];
            let channel = entry
                .message()
                .map(|message| message.channel.as_str())
                .unwrap_or("");
            let key = entry.key();
            let top = ui.cursor().min.y;
            row::entry_ui(ui, entry, channel, appearance);
            let height = (ui.cursor().min.y - top - spacing).max(0.0);
            timeline.set_height(key, height);
        }
    });

    let from_end = output.content_size.y - (output.state.unclamped_offset().y + output.inner_rect.height());
    if ui::near_bottom(from_end) {
        timeline.follow = true;
        timeline.unread = 0;
    } else if from_end > NEAR_BOTTOM_PX {
        timeline.follow = false;
    }

    if !timeline.follow && timeline.unread > 0 {
        let button = egui::Button::new(format!("↓ {} новых", timeline.unread));
        egui::Area::new(egui::Id::unique("lechat-new-messages"))
            .anchor(egui::Align2::RIGHT_BOTTOM, [-16.0, -16.0])
            .show(ui.ctx(), |ui| {
                if ui.add(button).clicked() {
                    timeline.follow = true;
                    timeline.unread = 0;
                }
            });
    }
}

impl From<PanelKind> for Platform {
    fn from(kind: PanelKind) -> Self {
        match kind {
            PanelKind::Twitch => Platform::Twitch,
            PanelKind::Streamx => Platform::Streamx,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Author, Message, Part};

    fn test_app() -> App {
        let ctx = egui::Context::default();
        App::build(Config::default_config(), ctx)
    }

    fn msg(id: &str) -> Message {
        Message {
            id: id.to_string(),
            platform: Platform::Twitch,
            channel: "test".into(),
            author: Author {
                name: "tester".into(),
                color: None,
            },
            parts: vec![Part::Text("hi".into())],
            ts_ms: 1,
        }
    }

    #[test]
    fn settings_window_shows_the_animation_controls() {
        let ctx = egui::Context::default();
        crate::settings::apply(&ctx, &crate::config::Appearance::default());
        let mut app = App::build(Config::default_config(), ctx.clone());
        app.settings_open = true;

        let mut painted = Vec::new();
        // Two passes: a window lays itself out on the first one and paints on
        // the second one.
        for time in [0.0, 0.1] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 900.0),
                )),
                time: Some(time),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |_ui| app.settings_window(&ctx));
            output.textures_delta.clear();
            painted = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_string()),
                    _ => None,
                })
                .collect();
        }

        assert!(
            painted.iter().any(|text| text == "анимация эмоутов"),
            "no animation checkbox in the settings window: {painted:?}"
        );
        assert!(
            painted.iter().any(|text| text == "кадров в секунду"),
            "no animation rate slider in the settings window"
        );
    }

    #[test]
    fn feed_lays_out_only_the_rows_on_screen() {
        let ctx = egui::Context::default();
        crate::settings::apply(&ctx, &crate::config::Appearance::default());
        let mut app = test_app();
        for i in 0..300 {
            let mut message = msg(&format!("m{i}"));
            message.author.name = format!("user{i}");
            message.ts_ms = i as i64 + 1;
            app.timeline
                .insert_sorted(crate::model::Entry::Msg(message));
        }

        let mut layouts = Vec::new();
        // The first passes settle the scroll offset (the feed sticks to the bottom).
        for time in [0.0, 0.1, 0.2, 0.3] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(time),
                ..Default::default()
            };
            crate::ui::row::ROWS_LAID_OUT.with(|count| count.set(0));
            let mut output = ctx.run_ui(input, |ui| {
                feed(ui, &mut app.timeline, &app.appearance)
            });
            output.textures_delta.clear();
            layouts.push(crate::ui::row::ROWS_LAID_OUT.with(std::cell::Cell::get));
        }

        assert!(
            layouts[0] >= 300,
            "the first pass measures every row once: {layouts:?}"
        );
        let settled = *layouts.last().unwrap();
        assert!(
            settled > 0 && settled < 100,
            "{settled} of 300 rows were laid out after the heights were known: {layouts:?}"
        );
        assert_eq!(
            app.timeline.measured_rows(),
            300,
            "every row keeps its measured height"
        );
    }

    fn painted_texts(
        ctx: &egui::Context,
        timeline: &mut Timeline,
        appearance: &Appearance,
        events: Vec<egui::Event>,
        time: f64,
    ) -> Vec<String> {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| feed(ui, timeline, appearance));
        output.textures_delta.clear();
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_string()),
                _ => None,
            })
            .collect()
    }

    fn authors(painted: &[String]) -> Vec<usize> {
        painted
            .iter()
            .filter_map(|text| text.strip_prefix("user")?.strip_suffix(':'))
            .filter_map(|index| index.parse().ok())
            .collect()
    }

    #[test]
    fn scrolling_up_paints_the_older_rows_in_order() {
        let ctx = egui::Context::default();
        crate::settings::apply(&ctx, &crate::config::Appearance::default());
        let mut app = test_app();
        for i in 0..300 {
            let mut message = msg(&format!("m{i}"));
            message.author.name = format!("user{i}");
            message.ts_ms = i as i64 + 1;
            app.timeline
                .insert_sorted(crate::model::Entry::Msg(message));
        }
        let mut run = |events: Vec<egui::Event>, time: f64| {
            painted_texts(&ctx, &mut app.timeline, &app.appearance, events, time)
        };

        // Settle at the live edge first.
        let mut painted = Vec::new();
        for time in [0.0, 0.1, 0.2] {
            painted = run(Vec::new(), time);
        }
        assert!(
            authors(&painted).contains(&299),
            "the feed does not start at the live edge"
        );

        // Wheel up in the middle of the feed, like a human reading back.
        let pointer = egui::Event::PointerMoved(egui::pos2(400.0, 300.0));
        for (index, time) in [0.3, 0.35, 0.4, 0.45, 0.5, 0.55].iter().enumerate() {
            let events = if index == 0 {
                vec![
                    pointer.clone(),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, 900.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Wheel,
                        modifiers: Default::default(),
                    },
                ]
            } else {
                Vec::new()
            };
            painted = run(events, *time);
        }

        let rows = authors(&painted);
        assert!(!rows.is_empty(), "nothing painted after scrolling up");
        assert!(
            !rows.contains(&299),
            "still stuck at the live edge: {rows:?}"
        );
        assert!(
            rows.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "rows painted out of order: {rows:?}"
        );
        assert!(
            (5..=40).contains(&rows.len()),
            "unexpected number of painted rows: {}",
            rows.len()
        );
    }

    #[test]
    fn apply_event_bumps_unread_when_not_following() {
        let mut app = test_app();
        app.timeline.follow = false;
        app.apply_event(ProviderEvent::Message(msg("m1")));
        assert_eq!(app.timeline.len(), 1);
        assert_eq!(app.timeline.unread, 1);
    }

    #[test]
    fn f5_sets_reconnect_flag_for_every_source() {
        let mut app = test_app();
        app.request_reconnect_all();
        assert_eq!(app.pending_reconnects(), vec![true, true]);
    }

    #[test]
    fn history_does_not_bump_unread() {
        let mut app = test_app();
        app.timeline.follow = true;
        app.apply_event(ProviderEvent::History(vec![msg("h1"), msg("h2")]));
        assert_eq!(app.timeline.len(), 2);
        assert_eq!(app.timeline.unread, 0);
    }

    fn stream_info(title: &str, category: &str) -> StreamInfo {
        StreamInfo {
            live: true,
            title: title.to_string(),
            category: category.to_string(),
        }
    }

    fn app_with_info(info: StreamInfo) -> App {
        let ctx = egui::Context::default();
        crate::settings::apply(&ctx, &crate::config::Appearance::default());
        let mut app = App::build(Config::default_config(), ctx);
        app.sources[0].info = Some(info);
        app
    }

    /// What the header painted: texts with their rectangles and the x of every
    /// vertical hairline.
    #[derive(Default)]
    struct HeaderLayout {
        texts: Vec<(String, egui::Rect)>,
        separators: Vec<f32>,
    }

    impl HeaderLayout {
        fn find(&self, text: &str) -> Option<egui::Rect> {
            self.texts
                .iter()
                .find_map(|(painted, rect)| (painted == text).then_some(*rect))
        }

        fn find_prefix(&self, prefix: &str) -> Option<egui::Rect> {
            self.texts
                .iter()
                .find_map(|(painted, rect)| painted.starts_with(prefix).then_some(*rect))
        }

        fn rect(&self, text: &str) -> egui::Rect {
            self.find(text)
                .unwrap_or_else(|| panic!("нет «{text}» в шапке: {:?}", self.texts))
        }
    }

    fn status_bar_layout(sources: &[SourceState], update_state: &UpdateState) -> HeaderLayout {
        let ctx = egui::Context::default();
        crate::settings::apply(&ctx, &crate::config::Appearance::default());
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 300.0),
            )),
            time: Some(0.0),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            status_bar(ui, sources, None, update_state);
        });
        output.textures_delta.clear();

        let mut layout = HeaderLayout::default();
        for clipped in &output.shapes {
            match &clipped.shape {
                egui::Shape::Text(text) => {
                    let size = text.galley.size();
                    let rect = match text.galley.job.halign {
                        egui::Align::LEFT => egui::Rect::from_min_size(text.pos, size),
                        egui::Align::Center => {
                            egui::Rect::from_center_size(text.pos + egui::vec2(0.0, size.y / 2.0), size)
                        }
                        // Right-aligned galleys are painted leftwards from `pos`.
                        egui::Align::RIGHT => egui::Rect::from_min_max(
                            text.pos - egui::vec2(size.x, 0.0),
                            text.pos + egui::vec2(0.0, size.y),
                        ),
                    };
                    layout.texts.push((text.galley.text().to_string(), rect));
                }
                egui::Shape::LineSegment { points, .. }
                    if (points[0].x - points[1].x).abs() < 0.5 =>
                {
                    layout.separators.push(points[0].x);
                }
                _ => {}
            }
        }
        layout
    }

    #[test]
    fn status_bar_shows_the_twitch_title_and_category() {
        let app = app_with_info(stream_info("Clair Obscur. День 2", "Expedition 33"));
        let header = status_bar_layout(&app.sources, &UpdateState::Disabled);
        let title = header.rect("Clair Obscur. День 2");
        let category = header.rect("Expedition 33");
        assert!(
            header
                .separators
                .iter()
                .any(|x| title.max.x < *x && *x < category.min.x),
            "между названием и категорией нет разделителя: {:?}",
            header.separators
        );
    }

    fn offline_info(title: &str, category: &str) -> StreamInfo {
        StreamInfo {
            live: false,
            title: title.to_string(),
            category: category.to_string(),
        }
    }

    #[test]
    fn status_bar_shows_the_last_broadcast_while_offline() {
        let app = app_with_info(offline_info("киберпук", "Cyberpunk 2077"));
        let header = status_bar_layout(&app.sources, &UpdateState::Disabled);
        assert!(header.find("киберпук").is_some(), "{:?}", header.texts);
        assert!(header.find("Cyberpunk 2077").is_some(), "{:?}", header.texts);
        assert!(
            !header.texts.iter().any(|(text, _)| text == "офлайн"),
            "вне эфира всё ещё пишется «офлайн»: {:?}",
            header.texts
        );
    }

    #[test]
    fn status_bar_marks_a_channel_that_never_streamed() {
        let app = app_with_info(StreamInfo::default());
        let header = status_bar_layout(&app.sources, &UpdateState::Disabled);
        assert!(header.find("офлайн").is_some(), "{:?}", header.texts);
    }

    fn long_title() -> StreamInfo {
        stream_info(&"оченьдлинное название ".repeat(80), "Art")
    }

    #[test]
    fn long_title_does_not_push_the_refresh_button_away() {
        let app = app_with_info(long_title());
        let header = status_bar_layout(&app.sources, &UpdateState::Disabled);
        let title = header
            .find_prefix("оченьдлинное")
            .unwrap_or_else(|| panic!("название не нарисовано: {:?}", header.texts));
        let category = header.rect("Art");
        let refresh = header.rect("↻");
        assert!(
            title.max.x <= category.min.x,
            "название налезло на категорию: {title:?} {category:?}"
        );
        assert!(
            category.max.x <= refresh.min.x,
            "категория налезла на кнопку переподключения: {category:?} {refresh:?}"
        );
    }

    #[test]
    fn update_notice_does_not_cover_the_title() {
        let app = app_with_info(long_title());
        let state = UpdateState::Available("1.0.10".into());
        let header = status_bar_layout(&app.sources, &state);
        let title = header
            .find_prefix("оченьдлинное")
            .unwrap_or_else(|| panic!("название не нарисовано: {:?}", header.texts));
        let category = header.rect("Art");
        let notice = header
            .texts
            .iter()
            .find_map(|(text, rect)| {
                text.contains("обнови через пакетный менеджер")
                    .then_some(*rect)
            })
            .unwrap_or_else(|| panic!("уведомление об обновлении не нарисовано: {:?}", header.texts));
        let refresh = header.rect("↻");
        assert!(
            title.max.x <= notice.min.x,
            "заголовок налез на уведомление: {title:?} {notice:?}"
        );
        assert!(
            category.max.x <= notice.min.x,
            "категория налезла на уведомление: {category:?} {notice:?}"
        );
        assert!(
            notice.max.x <= refresh.min.x,
            "уведомление налезло на кнопку: {notice:?} {refresh:?}"
        );
    }

    #[test]
    fn stream_info_event_fills_the_source() {
        let mut app = test_app();
        app.apply_event(ProviderEvent::StreamInfo(0, stream_info("t", "c")));
        assert_eq!(
            app.sources[0].info.as_ref().map(|info| info.headline()),
            Some("t | c".to_string())
        );
    }
}
