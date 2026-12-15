//! Минимальная вкладка «Нейросети» для управления профилями нейросетей в 1–2 клика.
//! API-ключи никогда не отображаются после сохранения и не попадают в журнал.

use crate::{
    agent::profiles::{self, CheckResult, CheckStatus, ProfileInfo, TemplateInfo, templates},
    node::Node,
};
use eframe::egui::{self, Color32, Ui};
use std::{collections::HashMap, path::PathBuf, sync::mpsc, thread};

pub struct ProfilesPanel {
    selected_template: usize,
    name: String,
    base_url: String,
    model: String,
    api_key: String,
    loaded_profile_dir: Option<PathBuf>,
    profiles: Vec<ProfileInfo>,
    checks: HashMap<String, CheckResult>,
    checking: HashMap<String, bool>,
    rx: mpsc::Receiver<(String, CheckResult)>,
    tx: mpsc::Sender<(String, CheckResult)>,
    notice: String,
}

impl Default for ProfilesPanel {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        let tpl = &templates()[0];
        Self {
            selected_template: 0,
            name: String::new(),
            base_url: tpl.default_base_url.to_string(),
            model: tpl.default_model.to_string(),
            api_key: String::new(),
            loaded_profile_dir: None,
            profiles: Vec::new(),
            checks: HashMap::new(),
            checking: HashMap::new(),
            rx,
            tx,
            notice: String::new(),
        }
    }
}

impl ProfilesPanel {
    fn apply_template(&mut self, idx: usize) {
        let list = templates();
        if let Some(tpl) = list.get(idx) {
            self.selected_template = idx;
            self.base_url = tpl.default_base_url.to_string();
            self.model = tpl.default_model.to_string();
            self.name.clear();
            self.api_key.clear();
        }
    }

    fn reload(&mut self, n: &Node) {
        match profiles::list(&n.profile) {
            Ok(list) => {
                self.profiles = list;
                self.loaded_profile_dir = Some(n.profile.clone());
            }
            Err(e) => {
                self.notice = format!("Ошибка чтения профилей: {e:#}");
            }
        }
    }

    fn spawn_check(&mut self, dir: PathBuf, id: String) {
        self.checking.insert(id.clone(), true);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let res = profiles::check(&dir, &id);
            let _ = tx.send((id, res));
        });
    }

    pub fn render(&mut self, ui: &mut Ui, n: &Node) {
        if self.loaded_profile_dir.as_deref() != Some(n.profile.as_path()) {
            self.reload(n);
        }

        let mut need_reload = false;
        while let Ok((id, res)) = self.rx.try_recv() {
            self.checking.remove(&id);
            if res.ok && res.model.is_some() {
                need_reload = true;
            }
            self.checks.insert(id, res);
        }
        if need_reload {
            self.reload(n);
        }

        ui.heading("Нейросети");
        ui.label("Добавление в 1–2 клика: выберите шаблон, введите ключ или адрес и нажмите «Добавить и проверить». Ключи шифруются через DPAPI и не попадают в журнал и интерфейс.");
        ui.add_space(6.);

        let all_templates = templates();
        ui.strong("1. Выберите шаблон");
        ui.horizontal_wrapped(|ui| {
            for (idx, tpl) in all_templates.iter().enumerate() {
                let selected = self.selected_template == idx;
                if ui.selectable_label(selected, tpl.label).clicked() {
                    self.apply_template(idx);
                }
            }
        });

        let tpl: &TemplateInfo =
            &all_templates[self.selected_template.min(all_templates.len() - 1)];
        ui.small(tpl.hint);
        ui.add_space(4.);

        ui.horizontal(|ui| {
            ui.add_sized([120., 22.], egui::Label::new("Адрес API"));
            ui.add(egui::TextEdit::singleline(&mut self.base_url).desired_width(420.));
        });
        ui.horizontal(|ui| {
            ui.add_sized([120., 22.], egui::Label::new("API-ключ"));
            let hint = if tpl.needs_key {
                "обязательный ключ (сохранится под DPAPI)"
            } else {
                "необязательно для локального сервера"
            };
            ui.add(
                egui::TextEdit::singleline(&mut self.api_key)
                    .password(true)
                    .hint_text(hint)
                    .desired_width(420.),
            );
        });
        ui.horizontal(|ui| {
            ui.add_sized([120., 22.], egui::Label::new("Модель"));
            ui.add(
                egui::TextEdit::singleline(&mut self.model)
                    .hint_text("оставьте пустым для автоопределения")
                    .desired_width(260.),
            );
            ui.add_sized([70., 22.], egui::Label::new("Название"));
            ui.add(
                egui::TextEdit::singleline(&mut self.name)
                    .hint_text(tpl.label)
                    .desired_width(180.),
            );
        });

        ui.add_space(4.);
        ui.horizontal(|ui| {
            if ui.button("2. Добавить и проверить").clicked() {
                let key_opt = (!self.api_key.trim().is_empty()).then_some(self.api_key.as_str());
                let name_opt = (!self.name.trim().is_empty()).then_some(self.name.as_str());
                let model_opt = (!self.model.trim().is_empty()).then_some(self.model.as_str());
                match profiles::create_from_template(
                    &n.profile,
                    tpl.id,
                    name_opt,
                    Some(&self.base_url),
                    model_opt,
                    key_opt,
                ) {
                    Ok(info) => {
                        self.api_key.clear();
                        self.name.clear();
                        let _ = n.audit(&format!(
                            "Добавлен профиль нейросети {} ({})",
                            info.name,
                            info.kind.label()
                        ));
                        self.notice = format!("Профиль «{}» добавлен, идёт проверка…", info.name);
                        let id = info.id.clone();
                        self.reload(n);
                        self.spawn_check(n.profile.clone(), id);
                    }
                    Err(e) => {
                        self.notice = format!("Ошибка: {e:#}");
                    }
                }
            }
            if !self.notice.is_empty() {
                ui.label(&self.notice);
            }
        });

        ui.separator();
        ui.heading("Сохранённые профили");
        if self.profiles.is_empty() {
            ui.label("Профилей пока нет. Выберите шаблон выше, чтобы добавить нейросеть.");
            return;
        }

        let mut to_check = Vec::new();
        let mut to_delete = Vec::new();
        let mut to_toggle_web = Vec::new();

        for p in &self.profiles {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(&p.name);
                    ui.label(format!("· {} · {}", p.kind.label(), p.base_url));
                    if !p.model.is_empty() {
                        ui.monospace(&p.model);
                    }
                    ui.small(if p.has_key {
                        "ключ: DPAPI"
                    } else {
                        "без ключа"
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    if self.checking.get(&p.id).copied().unwrap_or(false) {
                        ui.spinner();
                        ui.label("Проверка подключения…");
                    } else if let Some(res) = self.checks.get(&p.id) {
                        let color = match res.status {
                            CheckStatus::Connected => Color32::LIGHT_GREEN,
                            CheckStatus::Error => Color32::LIGHT_RED,
                        };
                        ui.colored_label(color, &res.message);
                    } else {
                        ui.small("Не проверялось");
                    }
                    if ui.button("Проверить").clicked() {
                        to_check.push(p.id.clone());
                    }
                    let mut web = p.allow_web;
                    if ui.checkbox(&mut web, "Разрешить веб-запросы").changed() {
                        to_toggle_web.push((p.id.clone(), web));
                    }
                    if ui.button("Удалить").clicked() {
                        to_delete.push((p.id.clone(), p.name.clone()));
                    }
                });
            });
            ui.add_space(4.);
        }

        for id in to_check {
            self.spawn_check(n.profile.clone(), id);
        }
        for (id, allow_web) in to_toggle_web {
            if let Err(e) =
                profiles::update(&n.profile, &id, None, None, None, None, Some(allow_web))
            {
                self.notice = format!("Ошибка обновления: {e:#}");
            } else {
                self.reload(n);
            }
        }
        for (id, name) in to_delete {
            match profiles::delete(&n.profile, &id) {
                Ok(()) => {
                    self.checks.remove(&id);
                    let _ = n.audit(&format!("Удалён профиль нейросети {name}"));
                    self.notice = format!("Профиль «{name}» удалён");
                    self.reload(n);
                }
                Err(e) => self.notice = format!("Ошибка удаления: {e:#}"),
            }
        }
    }
}
