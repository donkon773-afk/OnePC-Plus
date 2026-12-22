//! Минимальная вкладка «Нейросети» для управления профилями нейросетей в 1–2 клика.
//! API-ключи никогда не отображаются после сохранения и не попадают в журнал.
//! CLI по подписке (Claude Code, Codex) обнаруживаются на этом ПК автоматически.

use crate::{
    agent::{
        cli::{self, CliStatus, CliTool},
        profiles::{self, CheckResult, CheckStatus, ProfileInfo, TemplateInfo, templates},
    },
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
    cli_status: HashMap<CliTool, CliStatus>,
    cli_detecting: bool,
    cli_rx: mpsc::Receiver<Vec<CliStatus>>,
    cli_tx: mpsc::Sender<Vec<CliStatus>>,
}

impl Default for ProfilesPanel {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        let (cli_tx, cli_rx) = mpsc::channel();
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
            cli_status: HashMap::new(),
            cli_detecting: false,
            cli_rx,
            cli_tx,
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
                self.notice = crate::i18n::trs(format!("Ошибка чтения профилей: {e:#}"));
            }
        }
    }

    /// Обнаружение CLI в фоне: версия и вход, без запроса к модели.
    fn spawn_cli_detect(&mut self) {
        if self.cli_detecting {
            return;
        }
        self.cli_detecting = true;
        let tx = self.cli_tx.clone();
        thread::spawn(move || {
            let found = CliTool::ALL.iter().map(|t| cli::detect(*t)).collect();
            let _ = tx.send(found);
        });
    }

    fn spawn_check(&mut self, dir: PathBuf, id: String) {
        self.checking.insert(id.clone(), true);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let res = profiles::check(&dir, &id);
            let _ = tx.send((id, res));
        });
    }

    /// Вход «из приложения нейросети»: Claude Code, Codex, Antigravity, Vibe получают инструменты OnePC через MCP.
    fn render_mcp(&mut self, ui: &mut Ui, n: &Node) {
        ui.heading(crate::i18n::tr("Приложения нейросетей (MCP)"));
        ui.label(crate::i18n::tr("Claude Code, Codex, Antigravity, Mistral Vibe и другие клиенты MCP, запущенные на этом ПК, получают инструменты OnePC: файлы, команды, процессы и метрики — здесь и на сопряжённых ПК."));
        let mut enabled = n.agent_mcp_enabled();
        if ui
            .checkbox(&mut enabled, crate::i18n::tr("Разрешить приложениям нейросетей управлять ПК через OnePC"))
            .on_hover_text(crate::i18n::tr("Запреты (антивирус, брандмауэр, UAC) действуют всегда, каждый вызов пишется в журнал. На другом ПК без «доверенной пары» его владелец подтверждает команды."))
            .changed()
        {
            if let Err(e) = n.set_agent_mcp(enabled) {
                self.notice = crate::i18n::trs(format!("Ошибка: {e:#}"));
            }
        }
        if !enabled {
            return;
        }
        ui.small(crate::i18n::tr(
            "Подключите один раз в терминале (OnePC Plus при работе должен быть запущен):",
        ));
        for (app, cmd) in crate::agent::mcp::setup_commands() {
            ui.horizontal_wrapped(|ui| {
                ui.add_sized([110., 20.], egui::Label::new(app));
                ui.monospace(&cmd);
                if ui.small_button(crate::i18n::tr("Копировать")).clicked() {
                    ui.ctx().copy_text(cmd.clone());
                    self.notice = crate::i18n::trs(format!("Команда для {app} скопирована"));
                }
            });
        }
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
        if let Ok(found) = self.cli_rx.try_recv() {
            self.cli_detecting = false;
            for st in found {
                self.cli_status.insert(st.tool, st);
            }
        }
        if self.cli_status.is_empty() && !self.cli_detecting {
            self.spawn_cli_detect();
        }

        ui.heading(crate::i18n::tr("Нейросети"));
        ui.label(crate::i18n::tr("Добавление в 1–2 клика: выберите шаблон, введите ключ или адрес и нажмите «Добавить и проверить». Ключи шифруются через DPAPI и не попадают в журнал и интерфейс."));
        ui.add_space(6.);

        let all_templates = templates();
        ui.strong(crate::i18n::tr("1. Выберите шаблон"));
        ui.horizontal_wrapped(|ui| {
            for (idx, tpl) in all_templates.iter().enumerate() {
                let selected = self.selected_template == idx;
                if ui.selectable_label(selected, crate::i18n::tr(tpl.label)).clicked() {
                    self.apply_template(idx);
                }
            }
        });

        let tpl: &TemplateInfo =
            &all_templates[self.selected_template.min(all_templates.len() - 1)];
        ui.small(crate::i18n::tr(tpl.hint));
        ui.add_space(4.);

        let cli_tool = CliTool::from_kind(tpl.kind);
        if let Some(tool) = cli_tool {
            // CLI: адреса и ключа нет, вместо них — состояние программы на этом ПК.
            ui.horizontal_wrapped(|ui| {
                ui.add_sized([120., 22.], egui::Label::new(crate::i18n::tr("Программа")));
                match self.cli_status.get(&tool) {
                    _ if self.cli_detecting => {
                        ui.spinner();
                        ui.label(crate::i18n::tr("Поиск CLI на этом ПК…"));
                    }
                    Some(st) => {
                        let color = if st.ready() {
                            Color32::LIGHT_GREEN
                        } else {
                            Color32::LIGHT_RED
                        };
                        ui.colored_label(color, st.summary());
                    }
                    None => {
                        ui.label(crate::i18n::tr("Не проверялось"));
                    }
                }
                if ui
                    .add_enabled(
                        !self.cli_detecting,
                        egui::Button::new(crate::i18n::tr("Обнаружить снова")),
                    )
                    .clicked()
                {
                    self.spawn_cli_detect();
                }
            });
        } else {
            ui.horizontal(|ui| {
                ui.add_sized([120., 22.], egui::Label::new(crate::i18n::tr("Адрес API")));
                ui.add(egui::TextEdit::singleline(&mut self.base_url).desired_width(420.));
            });
            ui.horizontal(|ui| {
                ui.add_sized([120., 22.], egui::Label::new(crate::i18n::tr("API-ключ")));
                let hint = if tpl.needs_key {
                    crate::i18n::tr("обязательный ключ (сохранится под DPAPI)")
                } else {
                    crate::i18n::tr("необязательно для локального сервера")
                };
                ui.add(
                    egui::TextEdit::singleline(&mut self.api_key)
                        .password(true)
                        .hint_text(hint)
                        .desired_width(420.),
                );
            });
        }
        ui.horizontal(|ui| {
            ui.add_sized([120., 22.], egui::Label::new(crate::i18n::tr("Модель")));
            ui.add(
                egui::TextEdit::singleline(&mut self.model)
                    .hint_text(if cli_tool.is_some() {
                        crate::i18n::tr("пусто — модель CLI по умолчанию")
                    } else {
                        crate::i18n::tr("оставьте пустым для автоопределения")
                    })
                    .desired_width(260.),
            );
            ui.add_sized([70., 22.], egui::Label::new(crate::i18n::tr("Название")));
            ui.add(
                egui::TextEdit::singleline(&mut self.name)
                    .hint_text(crate::i18n::tr(tpl.label))
                    .desired_width(180.),
            );
        });

        ui.add_space(4.);
        ui.horizontal(|ui| {
            if ui
                .button(crate::i18n::tr("2. Добавить и проверить"))
                .clicked()
            {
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
                        let _ = n.audit(&crate::i18n::trs(format!(
                            "Добавлен профиль нейросети {} ({})",
                            info.name,
                            info.kind.label()
                        )));
                        self.notice = crate::i18n::trs(format!(
                            "Профиль «{}» добавлен, идёт проверка…",
                            info.name
                        ));
                        let id = info.id.clone();
                        self.reload(n);
                        self.spawn_check(n.profile.clone(), id);
                    }
                    Err(e) => {
                        self.notice = crate::i18n::trs(format!("Ошибка: {e:#}"));
                    }
                }
            }
            if !self.notice.is_empty() {
                ui.label(&self.notice);
            }
        });

        ui.separator();
        self.render_mcp(ui, n);

        ui.separator();
        ui.heading(crate::i18n::tr("Сохранённые профили"));
        if self.profiles.is_empty() {
            ui.label(crate::i18n::tr(
                "Профилей пока нет. Выберите шаблон выше, чтобы добавить нейросеть.",
            ));
            return;
        }

        let mut to_check = Vec::new();
        let mut to_delete = Vec::new();
        let mut to_toggle_web = Vec::new();
        let mut to_set_model: Vec<(String, String)> = Vec::new();

        for p in &self.profiles {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(&p.name);
                    if p.kind.is_cli() {
                        ui.label(crate::i18n::trs(format!(
                            "· {} · программа на этом ПК",
                            p.kind.label()
                        )));
                    } else {
                        ui.label(format!("· {} · {}", p.kind.label(), p.base_url));
                    }
                    // Выбор модели из списка, который вернула проверка (CLI и серверы с /models).
                    let models = self
                        .checks
                        .get(&p.id)
                        .map(|c| c.models.clone())
                        .unwrap_or_default();
                    if models.is_empty() {
                        if !p.model.is_empty() {
                            ui.monospace(&p.model);
                        }
                    } else {
                        let default_label = if p.kind.is_cli() {
                            crate::i18n::tr("по умолчанию")
                        } else {
                            crate::i18n::tr("не выбрана")
                        };
                        let shown = if p.model.is_empty() {
                            default_label
                        } else {
                            p.model.as_str()
                        };
                        let mut chosen = p.model.clone();
                        egui::ComboBox::from_id_salt(("profile-model", &p.id))
                            .selected_text(shown)
                            .show_ui(ui, |ui| {
                                if p.kind.is_cli() {
                                    ui.selectable_value(&mut chosen, String::new(), default_label);
                                }
                                for m in &models {
                                    ui.selectable_value(&mut chosen, m.clone(), m);
                                }
                            });
                        if chosen != p.model {
                            to_set_model.push((p.id.clone(), chosen));
                        }
                    }
                    ui.small(if p.kind.is_cli() {
                        crate::i18n::tr("по подписке")
                    } else if p.has_key {
                        crate::i18n::tr("ключ: DPAPI")
                    } else {
                        crate::i18n::tr("без ключа")
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    if self.checking.get(&p.id).copied().unwrap_or(false) {
                        ui.spinner();
                        ui.label(crate::i18n::tr("Проверка подключения…"));
                    } else if let Some(res) = self.checks.get(&p.id) {
                        let color = match res.status {
                            CheckStatus::Connected => Color32::LIGHT_GREEN,
                            CheckStatus::Error => Color32::LIGHT_RED,
                        };
                        ui.colored_label(color, &res.message);
                    } else {
                        ui.small(crate::i18n::tr("Не проверялось"));
                    }
                    if ui.button(crate::i18n::tr("Проверить")).clicked() {
                        to_check.push(p.id.clone());
                    }
                    let mut web = p.allow_web;
                    if ui
                        .checkbox(&mut web, crate::i18n::tr("Разрешить веб-запросы"))
                        .changed()
                    {
                        to_toggle_web.push((p.id.clone(), web));
                    }
                    if ui.button(crate::i18n::tr("Удалить")).clicked() {
                        to_delete.push((p.id.clone(), p.name.clone()));
                    }
                });
            });
            ui.add_space(4.);
        }

        for id in to_check {
            self.spawn_check(n.profile.clone(), id);
        }
        for (id, model) in to_set_model {
            match profiles::update(&n.profile, &id, None, None, Some(&model), None, None) {
                Ok(info) => {
                    let shown = if info.model.is_empty() {
                        crate::i18n::tr("по умолчанию")
                    } else {
                        info.model.as_str()
                    };
                    self.notice =
                        crate::i18n::trs(format!("Профиль «{}»: модель {shown}", info.name));
                    self.reload(n);
                }
                Err(e) => self.notice = crate::i18n::trs(format!("Ошибка обновления: {e:#}")),
            }
        }
        for (id, allow_web) in to_toggle_web {
            if let Err(e) =
                profiles::update(&n.profile, &id, None, None, None, None, Some(allow_web))
            {
                self.notice = crate::i18n::trs(format!("Ошибка обновления: {e:#}"));
            } else {
                self.reload(n);
            }
        }
        for (id, name) in to_delete {
            match profiles::delete(&n.profile, &id) {
                Ok(()) => {
                    self.checks.remove(&id);
                    let _ = n.audit(&crate::i18n::trs(format!(
                        "Удалён профиль нейросети {name}"
                    )));
                    self.notice = crate::i18n::trs(format!("Профиль «{name}» удалён"));
                    self.reload(n);
                }
                Err(e) => self.notice = crate::i18n::trs(format!("Ошибка удаления: {e:#}")),
            }
        }
    }
}
