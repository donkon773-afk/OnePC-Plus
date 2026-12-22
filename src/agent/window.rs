//! Окно агента (этап 6 v2): чат с нейросетью, которая работает с устройствами OnePC.
//! Поверх `agent::Session` (этап 5), `voice` и `attach` (этап 6, часть Mistral).
use super::{AccessMode, AgentEvent, Attachment, Session, profiles};
use crate::node::Node;
use eframe::egui::{self, Color32, RichText, Ui};
use std::{
    path::Path,
    sync::{Arc, mpsc},
    thread,
};


enum Item {
    User(String, Vec<String>),
    Assistant(String),
    Thinking(String),
    Tool {
        id: u64,
        device: String,
        tool: String,
        args: String,
        result: Option<(bool, String)>,
    },
    File {
        device: String,
        path: String,
        diff: String,
        backup: String,
        undone: Option<String>,
    },
    Approval {
        request_id: u64,
        device: String,
        summary: String,
        dangerous: bool,
        answer: Option<bool>,
    },
    Note(String, bool),
}

#[derive(PartialEq, Clone, Copy)]
enum Speech {
    Windows,
    Whisper,
}

enum Voice {
    Idle,
    Recording(crate::voice::Recorder),
    Busy,
}

/// Фоновые результаты для окна.
enum Bg {
    Text(Result<String, String>),
    Rollback(usize, Result<String, String>),
}

pub struct AgentWindow {
    session: Option<Session>,
    events: Option<mpsc::Receiver<AgentEvent>>,
    profile: String,
    mode: AccessMode,
    allow_web: bool,
    items: Vec<Item>,
    input: String,
    attachments: Vec<Attachment>,
    attach_path: String,
    speech: Speech,
    whisper_base: String,
    whisper_model: String,
    whisper_key: String,
    voice: Voice,
    bg_tx: mpsc::Sender<Bg>,
    bg_rx: mpsc::Receiver<Bg>,
    profiles: Vec<profiles::ProfileInfo>,
    loaded: bool,
}

impl Default for AgentWindow {
    fn default() -> Self {
        let (bg_tx, bg_rx) = mpsc::channel();
        Self {
            session: None,
            events: None,
            profile: String::new(),
            mode: AccessMode::default(),
            allow_web: false,
            items: Vec::new(),
            input: String::new(),
            attachments: Vec::new(),
            attach_path: String::new(),
            // WinRT переводит поток в MTA; поток интерфейса должен остаться STA (programs.rs).
            speech: if thread::spawn(|| crate::voice::winrt_language_available("ru"))
                .join()
                .unwrap_or(false)
            {
                Speech::Windows
            } else {
                Speech::Whisper
            },
            whisper_base: "http://127.0.0.1:8080/v1".into(),
            whisper_model: "whisper-1".into(),
            whisper_key: String::new(),
            voice: Voice::Idle,
            bg_tx,
            bg_rx,
            profiles: Vec::new(),
            loaded: false,
        }
    }
}

const UI_STATE_FILE: &str = "agent-ui.json";

/// Выбранный режим доступа запоминается между запусками (в профиле OnePC, без секретов).
fn load_mode(dir: &std::path::Path) -> Option<AccessMode> {
    let raw = std::fs::read(dir.join(UI_STATE_FILE)).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    serde_json::from_value(v.get("mode")?.clone()).ok()
}

fn save_mode(dir: &std::path::Path, mode: AccessMode) {
    let _ = std::fs::write(
        dir.join(UI_STATE_FILE),
        serde_json::json!({ "mode": mode }).to_string(),
    );
}

/// Вложение для `Session` из подготовленного файла: текстовые представления (CSV, XLSX)
/// идут моделям как Markdown, картинки и прочее — как есть.
fn to_attachment(p: crate::attach::Prepared) -> Attachment {
    let image = p.mime.starts_with("image/");
    match p.text {
        Some(text) if !image => Attachment {
            name: p.name,
            mime: if p.mime.starts_with("text/") {
                p.mime.into()
            } else {
                "text/markdown".into()
            },
            bytes: text.into_bytes(),
        },
        _ => Attachment {
            name: p.name,
            mime: p.mime.into(),
            bytes: p.bytes,
        },
    }
}

impl AgentWindow {
    fn running(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.is_running())
    }

    fn reload_profiles(&mut self, n: &Node) {
        if !self.loaded
            && let Some(m) = load_mode(&n.profile)
        {
            self.mode = m;
        }
        self.profiles = profiles::list(&n.profile).unwrap_or_default();
        if !self.profiles.iter().any(|p| p.id == self.profile) {
            self.profile = self
                .profiles
                .first()
                .map(|p| p.id.clone())
                .unwrap_or_default();
        }
        self.loaded = true;
    }

    fn new_dialog(&mut self) {
        if let Some(s) = self.session.take() {
            s.stop();
        }
        self.events = None;
        self.items.clear();
    }

    fn pump(&mut self, ctx: &egui::Context) {
        while let Some(Ok(ev)) = self.events.as_ref().map(|rx| rx.try_recv()) {
            match ev {
                AgentEvent::Text(t) => match self.items.last_mut() {
                    Some(Item::Assistant(s)) => s.push_str(&t),
                    _ => self.items.push(Item::Assistant(t)),
                },
                AgentEvent::Thinking(t) => match self.items.last_mut() {
                    Some(Item::Thinking(s)) => s.push_str(&t),
                    _ => self.items.push(Item::Thinking(t)),
                },
                AgentEvent::ToolCall {
                    id,
                    device,
                    tool,
                    args,
                } => self.items.push(Item::Tool {
                    id,
                    device,
                    tool,
                    args: serde_json::to_string_pretty(&args).unwrap_or_default(),
                    result: None,
                }),
                AgentEvent::ToolResult { id, ok, output } => {
                    let slot = self.items.iter_mut().rev().find_map(|i| match i {
                        Item::Tool { id: x, result, .. } if *x == id => Some(result),
                        _ => None,
                    });
                    if let Some(r) = slot {
                        *r = Some((ok, output));
                    }
                }
                AgentEvent::FileChanged {
                    device,
                    path,
                    diff,
                    backup,
                } => self.items.push(Item::File {
                    device,
                    path,
                    diff,
                    backup,
                    undone: None,
                }),
                AgentEvent::NeedApproval {
                    request_id,
                    device,
                    summary,
                    dangerous,
                } => {
                    self.items.push(Item::Approval {
                        request_id,
                        device,
                        summary,
                        dangerous,
                        answer: None,
                    });
                    ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                        egui::UserAttentionType::Informational,
                    ));
                }
                AgentEvent::Done => {}
                AgentEvent::Stopped => self
                    .items
                    .push(Item::Note(crate::i18n::tr("Остановлено").into(), true)),
                AgentEvent::Error(e) => self.items.push(Item::Note(e, true)),
            }
        }
        while let Ok(bg) = self.bg_rx.try_recv() {
            match bg {
                Bg::Text(Ok(t)) => {
                    if !self.input.is_empty() && !self.input.ends_with(char::is_whitespace) {
                        self.input.push(' ');
                    }
                    self.input.push_str(t.trim());
                    self.voice = Voice::Idle;
                }
                Bg::Text(Err(e)) => {
                    self.items.push(Item::Note(
                        crate::i18n::trs(format!("Голосовой ввод: {e}")),
                        true,
                    ));
                    self.voice = Voice::Idle;
                }
                Bg::Rollback(i, r) => {
                    if let Some(Item::File { undone, .. }) = self.items.get_mut(i) {
                        *undone =
                            Some(r.unwrap_or_else(|e| {
                                crate::i18n::trs(format!("Ошибка отката: {e}"))
                            }));
                    }
                }
            }
        }
    }

    fn add_file(&mut self, path: &Path) {
        let r = (|| -> anyhow::Result<Attachment> {
            let meta = std::fs::metadata(path)?;
            anyhow::ensure!(meta.is_file(), "Не файл");
            anyhow::ensure!(meta.len() as usize <= crate::prefs::get().attach_limit(), "Больше {} МиБ", crate::prefs::get().attach_limit_mib);
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            Ok(to_attachment(crate::attach::prepare(
                &name,
                std::fs::read(path)?,
            )?))
        })();
        match r {
            Ok(a) => self.attachments.push(a),
            Err(e) => self
                .items
                .push(Item::Note(format!("{}: {e}", path.display()), true)),
        }
    }

    fn send(&mut self, node: &Arc<Node>) {
        if self.session.is_none() {
            match Session::new(node.clone(), &self.profile, self.mode) {
                Ok(s) => {
                    s.set_allow_web(self.allow_web);
                    self.events = Some(s.events());
                    self.session = Some(s);
                }
                Err(e) => {
                    self.items.push(Item::Note(e.to_string(), true));
                    return;
                }
            }
        }
        let text = std::mem::take(&mut self.input);
        let files = std::mem::take(&mut self.attachments);
        let names = files.iter().map(|a| a.name.clone()).collect();
        match self.session.as_ref().unwrap().send(text.clone(), files) {
            Ok(()) => self.items.push(Item::User(text, names)),
            Err(e) => {
                self.input = text;
                self.items.push(Item::Note(e.to_string(), true));
            }
        }
    }

    fn voice_button(&mut self, ui: &mut Ui) {
        match &self.voice {
            Voice::Idle => {
                if ui
                    .button(crate::i18n::tr("🎤 Голос"))
                    .on_hover_text(crate::i18n::tr("Надиктовать сообщение"))
                    .clicked()
                {
                    let tx = self.bg_tx.clone();
                    if self.speech == Speech::Windows {
                        self.voice = Voice::Busy;
                        thread::spawn(move || {
                            let r = crate::voice::transcribe_windows_live("ru-RU")
                                .map_err(|e| e.to_string());
                            let _ = tx.send(Bg::Text(r));
                        });
                    } else {
                        match crate::voice::start() {
                            Ok(r) => self.voice = Voice::Recording(r),
                            Err(e) => self
                                .items
                                .push(Item::Note(crate::i18n::trs(format!("Микрофон: {e}")), true)),
                        }
                    }
                }
            }
            Voice::Recording(_) => {
                if ui
                    .button(
                        RichText::new(crate::i18n::tr("⏹ Закончить запись"))
                            .color(Color32::LIGHT_RED),
                    )
                    .clicked()
                    && let Voice::Recording(rec) = std::mem::replace(&mut self.voice, Voice::Busy)
                {
                    let tx = self.bg_tx.clone();
                    let how = crate::voice::Transcriber::Api {
                        base: self.whisper_base.clone(),
                        model: self.whisper_model.clone(),
                        key: (!self.whisper_key.is_empty()).then(|| self.whisper_key.clone()),
                    };
                    thread::spawn(move || {
                        let r = rec
                            .stop()
                            .and_then(|wav| crate::voice::transcribe(&wav, &how))
                            .map_err(|e| e.to_string());
                        let _ = tx.send(Bg::Text(r));
                    });
                }
            }
            Voice::Busy => {
                ui.spinner();
                ui.label(if self.speech == Speech::Windows {
                    crate::i18n::tr("Говорите…")
                } else {
                    crate::i18n::tr("Распознаю…")
                });
            }
        }
    }

    pub fn render(&mut self, ui: &mut Ui, n: &Node, node: Option<Arc<Node>>) {
        if !self.loaded {
            self.reload_profiles(n);
        }
        let ctx = ui.ctx().clone();
        self.pump(&ctx);
        if self.running() || !matches!(self.voice, Voice::Idle) {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        // Перетаскивание файлов из проводника Windows в окно.
        for f in ctx.input(|i| i.raw.dropped_files.clone()) {
            if let Some(p) = f.path {
                self.add_file(&p);
            }
        }

        ui.horizontal_wrapped(|ui| {
            ui.heading(crate::i18n::tr("Агент"));
            let current = self
                .profiles
                .iter()
                .find(|p| p.id == self.profile)
                .map(|p| format!("{} · {}", p.name, p.model))
                .unwrap_or_else(|| crate::i18n::tr("нет профиля").into());
            let before = self.profile.clone();
            egui::ComboBox::from_id_salt("agent-profile")
                .selected_text(current)
                .show_ui(ui, |ui| {
                    for p in &self.profiles {
                        ui.selectable_value(
                            &mut self.profile,
                            p.id.clone(),
                            format!("{} · {}", p.name, p.model),
                        );
                    }
                });
            if before != self.profile {
                self.new_dialog();
            }
            if ui
                .small_button("⟳")
                .on_hover_text(crate::i18n::tr("Обновить список нейросетей"))
                .clicked()
            {
                self.reload_profiles(n);
            }
            let mode = self.mode;
            egui::ComboBox::from_id_salt("agent-mode")
                .selected_text(self.mode.label())
                .show_ui(ui, |ui| {
                    for m in [
                        AccessMode::AskAll,
                        AccessMode::AskDangerous,
                        AccessMode::Full,
                    ] {
                        ui.selectable_value(&mut self.mode, m, m.label());
                    }
                });
            if mode != self.mode {
                save_mode(&n.profile, self.mode);
                if let Some(s) = &self.session {
                    s.set_mode(self.mode);
                }
            }
            if ui
                .checkbox(&mut self.allow_web, crate::i18n::tr("Веб-запросы"))
                .changed()
                && let Some(s) = &self.session
            {
                s.set_allow_web(self.allow_web);
            }
            if ui.button(crate::i18n::tr("Новый диалог")).clicked() {
                self.new_dialog();
            }
        });
        if self.profiles.is_empty() {
            ui.label(crate::i18n::tr(
                "Добавьте нейросеть на вкладке «Нейросети» — затем вернитесь сюда.",
            ));
            return;
        }
        if self.mode == AccessMode::Full {
            ui.colored_label(
                Color32::from_rgb(230, 170, 60),
                crate::i18n::tr("Полный доступ: агент выполняет команды без вопросов на этом ПК. На других ПК без «доверенной пары» (включается на том ПК) их владелец подтверждает каждую команду."),
            );
        }
        ui.separator();

        let input_h = 150.;
        let log_h = (ui.available_height() - input_h).max(160.);
        let node_arc = node.clone();
        let mut rollback: Option<(usize, String, String)> = None;
        let mut answers: Vec<(u64, bool)> = Vec::new();
        egui::ScrollArea::vertical()
            .id_salt("agent-log")
            .max_height(log_h)
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (i, item) in self.items.iter_mut().enumerate() {
                    match item {
                        Item::User(t, files) => {
                            ui.label(RichText::new(crate::i18n::tr("Вы")).strong());
                            ui.label(t.as_str());
                            if !files.is_empty() {
                                ui.small(format!("📎 {}", files.join(", ")));
                            }
                        }
                        Item::Assistant(t) => {
                            ui.label(
                                RichText::new(crate::i18n::tr("Агент"))
                                    .strong()
                                    .color(Color32::LIGHT_BLUE),
                            );
                            ui.label(t.as_str());
                        }
                        Item::Thinking(t) => {
                            egui::CollapsingHeader::new(
                                RichText::new(crate::i18n::tr("Размышления")).weak(),
                            )
                            .id_salt(("think", i))
                            .show(ui, |ui| {
                                ui.small(t.as_str());
                            });
                        }
                        Item::Tool {
                            id,
                            device,
                            tool,
                            args,
                            result,
                        } => {
                            let head = match result {
                                None => format!("⏳ {tool} · {device}"),
                                Some((true, _)) => format!("✔ {tool} · {device}"),
                                Some((false, _)) => format!("✖ {tool} · {device}"),
                            };
                            egui::CollapsingHeader::new(head)
                                .id_salt(("tool", *id))
                                .show(ui, |ui| {
                                    ui.monospace(args.as_str());
                                    if let Some((_, out)) = result {
                                        ui.separator();
                                        egui::ScrollArea::vertical()
                                            .id_salt(("out", *id))
                                            .max_height(220.)
                                            .show(ui, |ui| {
                                                ui.monospace(out.as_str());
                                            });
                                    }
                                });
                        }
                        Item::File {
                            device,
                            path,
                            diff,
                            backup,
                            undone,
                        } => {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(format!("✎ {path} · {device}"));
                                match undone {
                                    None => {
                                        if ui.small_button(crate::i18n::tr("Откатить")).clicked()
                                        {
                                            rollback = Some((i, device.clone(), backup.clone()));
                                        }
                                    }
                                    Some(msg) => {
                                        ui.small(msg.as_str());
                                    }
                                }
                            });
                            egui::CollapsingHeader::new(crate::i18n::tr("Изменения"))
                                .id_salt(("diff", i))
                                .show(ui, |ui| {
                                    for line in diff.lines() {
                                        let c = if line.starts_with('+') {
                                            Color32::from_rgb(120, 200, 120)
                                        } else if line.starts_with('-') {
                                            Color32::from_rgb(220, 120, 120)
                                        } else {
                                            ui.visuals().text_color()
                                        };
                                        ui.label(RichText::new(line).monospace().color(c));
                                    }
                                });
                        }
                        Item::Approval {
                            request_id,
                            device,
                            summary,
                            dangerous,
                            answer,
                        } => {
                            egui::Frame::group(ui.style()).show(ui, |ui| {
                                let title = if *dangerous {
                                    RichText::new(crate::i18n::trs(format!(
                                        "⚠ Опасное действие · {device}"
                                    )))
                                    .color(Color32::from_rgb(240, 140, 60))
                                } else {
                                    RichText::new(crate::i18n::trs(format!(
                                        "Подтверждение · {device}"
                                    )))
                                };
                                ui.label(title.strong());
                                ui.monospace(summary.as_str());
                                match answer {
                                    None => {
                                        ui.horizontal(|ui| {
                                            if ui.button(crate::i18n::tr("Разрешить")).clicked()
                                            {
                                                *answer = Some(true);
                                                answers.push((*request_id, true));
                                            }
                                            if ui.button(crate::i18n::tr("Отклонить")).clicked()
                                            {
                                                *answer = Some(false);
                                                answers.push((*request_id, false));
                                            }
                                        });
                                    }
                                    Some(a) => {
                                        ui.small(if *a {
                                            crate::i18n::tr("Разрешено")
                                        } else {
                                            crate::i18n::tr("Отклонено")
                                        });
                                    }
                                }
                            });
                        }
                        Item::Note(t, err) => {
                            if *err {
                                ui.colored_label(Color32::LIGHT_RED, t.as_str());
                            } else {
                                ui.small(t.as_str());
                            }
                        }
                    }
                    ui.add_space(4.);
                }
                if self.running() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.small(crate::i18n::tr("Агент работает…"));
                    });
                }
            });
        if let Some(s) = &self.session {
            for (id, allow) in answers {
                s.approve(id, allow);
            }
        }
        if let Some((i, device, backup)) = rollback
            && let Some(s) = &self.session
        {
            // Откат — через сессию (локально сразу, на другом ПК — один запрос узла).
            let r = s.rollback_file(&device, &backup).map_err(|e| e.to_string());
            let _ = self.bg_tx.send(Bg::Rollback(i, r));
        }

        ui.separator();
        if !self.attachments.is_empty() {
            let mut remove = None;
            ui.horizontal_wrapped(|ui| {
                for (i, a) in self.attachments.iter().enumerate() {
                    if ui
                        .small_button(format!("📎 {} ✕", a.name))
                        .on_hover_text(crate::i18n::trs(format!(
                            "{} · {} байт",
                            a.mime,
                            a.bytes.len()
                        )))
                        .clicked()
                    {
                        remove = Some(i);
                    }
                }
            });
            if let Some(i) = remove {
                self.attachments.remove(i);
            }
        }
        let running = self.running();
        let edit = ui.add(
            egui::TextEdit::multiline(&mut self.input)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text(crate::i18n::tr(
                    "Задача для агента. Ctrl+Enter — отправить. Файлы можно перетащить в окно.",
                )),
        );
        let ctrl_enter =
            edit.has_focus() && ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::Enter));
        ui.horizontal_wrapped(|ui| {
            let can_send = !running
                && !self.profile.is_empty()
                && (!self.input.trim().is_empty() || !self.attachments.is_empty());
            if (ui
                .add_enabled(can_send, egui::Button::new(crate::i18n::tr("Отправить")))
                .clicked()
                || (ctrl_enter && can_send))
                && let Some(node) = &node_arc
            {
                self.send(node);
            }
            if ui
                .add_enabled(
                    running,
                    egui::Button::new(
                        RichText::new(crate::i18n::tr("■ Стоп")).color(Color32::LIGHT_RED),
                    ),
                )
                .on_hover_text(crate::i18n::tr(
                    "Остановить агента, его команды и начатые в этом диалоге задания кластера на всех устройствах (Ctrl+Alt+F8)",
                ))
                .clicked()
                && let Some(s) = &self.session
            {
                s.stop();
            }
            self.voice_button(ui);
            if ui.button(crate::i18n::tr("Вставить из буфера")).clicked() {
                match crate::attach::from_clipboard() {
                    Ok(Some(p)) if p.mime.starts_with("image/") => {
                        self.attachments.push(to_attachment(p))
                    }
                    Ok(Some(p)) => {
                        if let Some(t) = p.text {
                            self.input.push_str(&t)
                        }
                    }
                    Ok(None) => {}
                    Err(e) => self
                        .items
                        .push(Item::Note(crate::i18n::trs(format!("Буфер: {e}")), true)),
                }
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.attach_path)
                    .desired_width(220.)
                    .hint_text(crate::i18n::tr("Путь к файлу для вложения")),
            );
            if ui.button(crate::i18n::tr("Вложить")).clicked()
                && !self.attach_path.trim().is_empty()
            {
                let p = std::mem::take(&mut self.attach_path);
                self.add_file(Path::new(p.trim().trim_matches('"')));
            }
        });
        egui::CollapsingHeader::new(crate::i18n::tr("Голосовой ввод: настройки"))
            .id_salt("voice-settings")
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.radio_value(
                        &mut self.speech,
                        Speech::Windows,
                        crate::i18n::tr("Распознавание Windows (ru-RU)"),
                    );
                    ui.radio_value(
                        &mut self.speech,
                        Speech::Whisper,
                        crate::i18n::tr("Whisper-совместимый сервер"),
                    );
                });
                if self.speech == Speech::Whisper {
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::tr("Адрес"));
                        ui.text_edit_singleline(&mut self.whisper_base);
                        ui.label(crate::i18n::tr("Модель"));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.whisper_model).desired_width(120.),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::tr("Ключ (если нужен, не сохраняется)"));
                        ui.add(egui::TextEdit::singleline(&mut self.whisper_key).password(true));
                    });
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_text_goes_as_markdown_images_as_bytes() {
        let csv = crate::attach::prepare("t.csv", b"a,b\n1,2\n".to_vec()).unwrap();
        let a = to_attachment(csv);
        assert!(a.mime.starts_with("text/"));
        assert!(String::from_utf8(a.bytes).unwrap().contains('|'));
        let png = crate::attach::prepare(
            "x.png",
            vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0],
        );
        if let Ok(p) = png {
            let bytes = p.bytes.clone();
            let a = to_attachment(p);
            assert!(a.mime.starts_with("image/"));
            assert_eq!(a.bytes, bytes);
        }
    }

    #[test]
    fn events_build_log() {
        let (tx, rx) = mpsc::channel();
        let mut w = AgentWindow {
            events: Some(rx),
            ..Default::default()
        };
        tx.send(AgentEvent::Text("При".into())).unwrap();
        tx.send(AgentEvent::Text("вет".into())).unwrap();
        tx.send(AgentEvent::ToolCall {
            id: 7,
            device: "Этот ПК".into(),
            tool: "run_command".into(),
            args: serde_json::json!({"command": "dir"}),
        })
        .unwrap();
        tx.send(AgentEvent::ToolResult {
            id: 7,
            ok: true,
            output: "ok".into(),
        })
        .unwrap();
        tx.send(AgentEvent::NeedApproval {
            request_id: 3,
            device: "B".into(),
            summary: "del x".into(),
            dangerous: true,
        })
        .unwrap();
        tx.send(AgentEvent::Error("сбой".into())).unwrap();
        w.pump(&egui::Context::default());
        assert!(matches!(&w.items[0], Item::Assistant(t) if t == "Привет"));
        assert!(matches!(&w.items[1], Item::Tool { result: Some((true, o)), .. } if o == "ok"));
        assert!(matches!(
            &w.items[2],
            Item::Approval {
                request_id: 3,
                answer: None,
                ..
            }
        ));
        assert!(matches!(&w.items[3], Item::Note(t, true) if t == "сбой"));
    }
}
