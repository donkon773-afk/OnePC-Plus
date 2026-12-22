//! Вкладка «Кластер»: ПК и каналы между ними, задания по частям, шаблоны этого ПК.
use crate::{
    cluster::{self, Metric, PcRow, Snapshot, Spec},
    cluster_tools::{Allowed, Input, Kind, Template, builtin, find},
    i18n::{tr, trs},
    metrics::Stats,
    node::{Access, Node},
    wire::Key,
};
use eframe::egui::{self, Align2, Color32, FontId, RichText, Sense, Stroke, Ui, pos2, vec2};
use std::{
    collections::BTreeMap,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

const ACCENT: Color32 = Color32::from_rgb(91, 222, 193);
const QUIET: Color32 = Color32::from_rgb(120, 130, 140);
const WARNING: Color32 = Color32::from_rgb(230, 190, 110);

enum Event {
    Status(String),
    Checked(Result<Box<cluster::Prepared>, String>),
}
/// Правка шаблона перед разрешением.
#[derive(Default)]
struct Edit {
    id: String,
    exe: String,
    site: BTreeMap<String, String>,
}
pub struct Panel {
    spec: Spec,
    inputs: String,
    params: BTreeMap<String, String>,
    excluded: Vec<Key>,
    without_this: bool,
    file: String,
    /// Проверенное задание ждёт подтверждения.
    ready: Option<Box<cluster::Prepared>>,
    edit: Edit,
    /// Файл собственного шаблона.
    custom: String,
    /// Шаблон из файла: показан владельцу, но ещё не разрешён.
    pending: Option<Template>,
    status: String,
    working: bool,
    tx: mpsc::Sender<Event>,
    rx: mpsc::Receiver<Event>,
    machine: Vec<String>,
    scanned: bool,
}
impl Default for Panel {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            spec: Spec {
                template: "ffmpeg-h264".into(),
                ..Default::default()
            },
            inputs: String::new(),
            params: BTreeMap::new(),
            excluded: vec![],
            without_this: false,
            file: String::new(),
            ready: None,
            edit: Edit::default(),
            custom: String::new(),
            pending: None,
            status: String::new(),
            working: false,
            tx,
            rx,
            machine: vec![],
            scanned: false,
        }
    }
}

struct Pc {
    key: Key,
    name: String,
    stats: Option<Stats>,
    online: bool,
}

fn gib(n: u64) -> f64 {
    n as f64 / 1073741824.
}
fn clock(secs: f64) -> String {
    let s = secs.max(0.).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}
fn age(secs: u64) -> String {
    match secs {
        0..60 => tr("только что").into(),
        60..3600 => trs(format!("{} мин назад", secs / 60)),
        3600..86400 => trs(format!("{} ч назад", secs / 3600)),
        _ => trs(format!("{} дн назад", secs / 86400)),
    }
}
fn speed(m: &Metric) -> String {
    let mbit = |v: f64| format!("{:.0}", v * 8. / 1e6);
    if m.down > 0. {
        trs(format!("⬆ {} · ⬇ {} Мбит/с", mbit(m.up), mbit(m.down)))
    } else {
        trs(format!("⬆ {} Мбит/с", mbit(m.up)))
    }
}
fn delay(m: &Metric) -> String {
    trs(format!("{:.1} мс · {}", m.rtt * 1000., age(m.age())))
}

impl Panel {
    pub fn render(&mut self, ui: &mut Ui, n: &Arc<Node>, online: &[Key]) {
        while let Ok(e) = self.rx.try_recv() {
            self.working = false;
            match e {
                Event::Status(s) => self.status = s,
                Event::Checked(Ok(p)) => {
                    self.status.clear();
                    self.ready = Some(p);
                }
                Event::Checked(Err(e)) => self.status = trs(format!("Ошибка · {e}")),
            }
        }
        let mut pcs = vec![Pc {
            key: n.id.key(),
            name: tr("Этот ПК").into(),
            stats: Some(n.stats.lock().unwrap().clone()),
            online: true,
        }];
        {
            let stats = n.peer_stats.lock().unwrap();
            pcs.extend(
                n.known()
                    .1
                    .into_iter()
                    .filter(|d| matches!(d.access, Access::Full | Access::Control))
                    .map(|d| Pc {
                        key: d.peer.key,
                        name: d.name,
                        stats: stats.get(&d.peer.key).cloned(),
                        online: online.contains(&d.peer.key),
                    }),
            );
        }
        // Плавность нужна только во время работы; в покое вкладка не просит кадров.
        if n.cluster.active() || self.working {
            ui.ctx().request_repaint_after(Duration::from_millis(40));
        }
        egui::ScrollArea::vertical()
            .id_salt("cluster")
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                ui.heading(tr("Кластер"));
                ui.label(
                    RichText::new(tr(
                        "Каждый ПК получает целую часть работы: файл, кадр, группу тестов. Одну обычную программу или игру на несколько ПК разделить нельзя.",
                    ))
                    .weak(),
                );
                ui.add_space(6.);
                self.network(ui, n, &pcs);
                for (id, text) in n.cluster.guests() {
                    ui.horizontal(|ui| {
                        ui.colored_label(
                            ACCENT,
                            trs(format!("Этот ПК считает для другого: {text}")),
                        );
                        if ui.button(tr("Стоп")).clicked() {
                            n.cluster.stop_guest(id);
                            self.status = tr(
                                "Задания того ПК остановлены. Минуту новые от него не принимаются",
                            )
                            .into();
                        }
                    });
                }
                self.jobs(ui, n);
                ui.add_space(8.);
                self.form(ui, n, &pcs);
                self.templates(ui, n);
            });
    }

    fn network(&mut self, ui: &mut Ui, n: &Arc<Node>, pcs: &[Pc]) {
        graph(ui, n, pcs);
        ui.horizontal(|ui| {
            let measuring = n.cluster.measuring();
            if ui
                .add_enabled(
                    !measuring && pcs.len() > 1,
                    egui::Button::new(tr("Замерить каналы")),
                )
                .clicked()
            {
                let (n, tx) = (n.clone(), self.tx.clone());
                self.working = true;
                self.status = tr("Замер каналов: ПК проверяются по одному…").into();
                thread::spawn(move || {
                    let text = match cluster::measure(&n) {
                        Ok(notes) if notes.is_empty() => tr("Каналы замерены").into(),
                        Ok(notes) => trs(format!("Замер не удался · {}", notes.join(" · "))),
                        Err(e) => trs(format!("Ошибка · {e:#}")),
                    };
                    let _ = tx.send(Event::Status(text));
                });
            }
            if measuring {
                ui.spinner();
            }
            ui.label(&self.status);
        });
        if pcs.len() < 2 {
            ui.label(tr("Добавьте ПК с полным доступом на вкладке «Устройства»."));
        }
    }

    fn jobs(&mut self, ui: &mut Ui, n: &Arc<Node>) {
        let jobs = n.cluster.jobs();
        if jobs.is_empty() {
            return;
        }
        ui.add_space(6.);
        ui.label(RichText::new(tr("Задания")).strong().size(15.));
        for job in jobs.iter().rev() {
            let s = job.snapshot();
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&s.name).strong());
                    ui.label(RichText::new(s.outcome()).color(match s.state {
                        "failed" => Color32::LIGHT_RED,
                        "done" if s.clean() => ACCENT,
                        "done" => WARNING,
                        _ => QUIET,
                    }));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if s.state == "running" {
                            if ui.button(tr("Отменить")).clicked() {
                                job.cancel();
                            }
                        } else if ui.button(tr("Открыть папку")).clicked() {
                            let _ = std::process::Command::new("explorer").arg(&job.out).spawn();
                        }
                    });
                });
                progress(ui, job.id, &s);
                for pc in &s.pcs {
                    pc_row(ui, (job.id, &pc.name), pc, s.total);
                }
                ui.label(RichText::new(verdict(&s)).weak());
                if !s.notes.is_empty() {
                    ui.push_id(("notes", job.id), |ui| {
                        ui.collapsing(
                            trs(format!("Сообщения · {}", s.notes.len())),
                            |ui| {
                                for line in s.notes.iter().rev().take(100) {
                                    ui.label(line);
                                }
                            },
                        );
                    });
                }
            });
        }
    }

    fn form(&mut self, ui: &mut Ui, n: &Arc<Node>, pcs: &[Pc]) {
        egui::CollapsingHeader::new(tr("Новое задание"))
            .default_open(true)
            .show(ui, |ui| {
                if let Some(p) = self.ready.take() {
                    self.confirm(ui, n, p);
                    return;
                }
                ui.add_enabled_ui(!self.working, |ui| self.controls(ui, n, pcs));
            });
    }
    fn confirm(&mut self, ui: &mut Ui, n: &Arc<Node>, p: Box<cluster::Prepared>) {
        ui.label(trs(format!(
            "Частей {} · ПК: {}",
            p.parts(),
            p.pcs().join(", ")
        )));
        for note in p.notes() {
            ui.colored_label(WARNING, note);
        }
        if let Some(command) = p.command() {
            ui.colored_label(
                WARNING,
                tr("Эта программа не разрешена на этом ПК заранее. Кнопка «Запустить» разрешит её только для этого задания:"),
            );
            ui.label(RichText::new(command).monospace());
        }
        let (go, stop) = ui
            .horizontal(|ui| {
                let go = ui.button(tr("Запустить")).clicked();
                (go, ui.button(tr("Отмена")).clicked())
            })
            .inner;
        if go {
            self.status = match cluster::start(n, *p) {
                Ok(_) => tr("Задание запущено").into(),
                Err(e) => trs(format!("Ошибка · {e:#}")),
            };
        } else if stop {
            self.status = tr("Задание не запущено").into();
        } else {
            self.ready = Some(p);
        }
    }
    fn controls(&mut self, ui: &mut Ui, n: &Arc<Node>, pcs: &[Pc]) {
        ui.horizontal(|ui| {
            crate::field(ui, tr("Файл задания (JSON)"), &mut self.file);
            if ui.button(tr("Загрузить")).clicked() {
                let read = crate::actions::checked(self.file.trim().trim_matches('"'))
                    .and_then(|p| Ok(std::fs::read_to_string(p)?))
                    .and_then(|s| Spec::parse(&s));
                match read {
                    Ok(s) => self.load(s),
                    Err(e) => self.status = trs(format!("Ошибка · {e:#}")),
                }
            }
        });
        let all = templates(n);
        let chosen = self
            .spec
            .tool
            .clone()
            .or_else(|| all.iter().find(|t| t.id == self.spec.template).cloned());
        ui.horizontal(|ui| {
            ui.add_sized([130., 24.], egui::Label::new(tr("Программа")));
            egui::ComboBox::from_id_salt("cluster_template")
                .width(480.)
                .selected_text(
                    chosen
                        .as_ref()
                        .map_or(tr("не выбрана").into(), Template::name),
                )
                .show_ui(ui, |ui| {
                    for t in &all {
                        let on = self.spec.tool.is_none() && self.spec.template == t.id;
                        if ui.selectable_label(on, t.name()).clicked() {
                            self.spec.tool = None;
                            self.spec.template = t.id.clone();
                            self.spec.count = 0;
                            self.params.clear();
                        }
                    }
                });
        });
        let Some(t) = chosen else { return };
        if self.spec.tool.is_some() {
            // Название и пояснение написал автор файла, они ничего не доказывают.
            ui.colored_label(WARNING, tr("Программа описана в файле задания:"));
            ui.label(RichText::new(t.describe()).small().monospace());
        }
        if !t.note.is_empty() {
            ui.label(RichText::new(trs(t.note.as_str())).weak());
        }
        if t.input != Input::None {
            ui.label(match t.input {
                Input::Folder => tr("Папки · полный путь в каждой строке, в конце можно * и ?"),
                _ => tr("Файлы · полный путь в каждой строке, в конце можно * и ?"),
            });
            ui.add(
                egui::TextEdit::multiline(&mut self.inputs)
                    .desired_width(f32::INFINITY)
                    .desired_rows(3),
            );
        }
        let numbered = t.args.iter().any(|a| a.contains("{i}"));
        if numbered {
            ui.horizontal(|ui| {
                ui.label(tr("Первый номер"));
                ui.add(egui::DragValue::new(&mut self.spec.first));
                ui.label(tr("Количество"));
                ui.add(egui::DragValue::new(&mut self.spec.count).range(0..=10_000));
            });
        }
        for p in &t.params {
            let v = self
                .params
                .entry(p.name.clone())
                .or_insert_with(|| p.default.clone());
            ui.horizontal(|ui| {
                ui.add_sized([130., 24.], egui::Label::new(&p.name));
                match &p.kind {
                    Kind::Int { min, max } => {
                        let mut x = v.parse::<i64>().unwrap_or(*min);
                        if ui
                            .add(egui::DragValue::new(&mut x).range(*min..=*max))
                            .changed()
                        {
                            *v = x.to_string();
                        }
                    }
                    Kind::Choice(list) => {
                        egui::ComboBox::from_id_salt(("cluster_param", &p.name))
                            .selected_text(v.as_str())
                            .show_ui(ui, |ui| {
                                for x in list {
                                    ui.selectable_value(v, x.clone(), x);
                                }
                            });
                    }
                }
            });
        }
        crate::field(ui, tr("Папка результата"), &mut self.spec.out_dir);
        ui.horizontal_wrapped(|ui| {
            let mut on = !self.without_this;
            ui.checkbox(&mut on, tr("Этот ПК"));
            self.without_this = !on;
            for pc in &pcs[1..] {
                let mut on = !self.excluded.contains(&pc.key);
                if ui.checkbox(&mut on, &pc.name).changed() {
                    self.excluded.retain(|k| *k != pc.key);
                    if !on {
                        self.excluded.push(pc.key);
                    }
                }
            }
        });
        ui.collapsing(tr("Дополнительно"), |ui| {
            ui.horizontal(|ui| {
                ui.label(tr("Нужно потоков"));
                ui.add(egui::DragValue::new(&mut self.spec.needs.cores).range(0..=256));
                ui.label(tr("ОЗУ, ГиБ"));
                ui.add(egui::DragValue::new(&mut self.spec.needs.ram_gib).range(0.0..=1024.0));
                ui.label(tr("Видеопамять, ГиБ"));
                ui.add(egui::DragValue::new(&mut self.spec.needs.vram_gib).range(0.0..=256.0));
            });
            ui.horizontal(|ui| {
                ui.label(tr("Время части, с"));
                ui.add(egui::DragValue::new(&mut self.spec.timeout_sec).range(1..=86400));
                ui.label(tr("Повторов при ошибке"));
                ui.add(egui::DragValue::new(&mut self.spec.retries).range(0..=20));
                ui.label(tr("Предел передачи, МиБ (0 — без предела)"));
                ui.add(egui::DragValue::new(&mut self.spec.budget_mib));
            });
            ui.checkbox(
                &mut self.spec.duplicate,
                tr("Повторять затянувшуюся часть на свободном ПК"),
            );
            ui.checkbox(
                &mut self.spec.resume,
                tr("Пропускать части, результат которых уже есть"),
            );
            ui.checkbox(
                &mut self.spec.ask,
                tr("Спросить владельца там, где программа не разрешена заранее"),
            );
        });
        ui.horizontal(|ui| {
            let anyone =
                !self.without_this || pcs[1..].iter().any(|p| !self.excluded.contains(&p.key));
            if ui
                .add_enabled(anyone, egui::Button::new(tr("Проверить и запустить…")))
                .clicked()
            {
                let spec = self.build(&t, n, pcs);
                let (n, tx) = (n.clone(), self.tx.clone());
                self.working = true;
                self.status = tr("Проверка ПК…").into();
                thread::spawn(move || {
                    let r = cluster::prepare(&n, &spec)
                        .map(Box::new)
                        .map_err(|e| format!("{e:#}"));
                    let _ = tx.send(Event::Checked(r));
                });
            }
            if ui.button(tr("Скопировать как JSON")).clicked() {
                let spec = self.build(&t, n, pcs);
                ui.ctx()
                    .copy_text(serde_json::to_string_pretty(&spec).unwrap_or_default());
                self.status = tr("Скопировано").into();
            }
        });
    }
    fn load(&mut self, s: Spec) {
        self.inputs = s.inputs.join("\n");
        self.params = s
            .params
            .iter()
            .map(|(k, v)| {
                let v = v.as_str().map_or_else(|| v.to_string(), String::from);
                (k.clone(), v)
            })
            .collect();
        self.spec = s;
        self.status = tr("Файл задания загружен").into();
    }
    fn build(&self, t: &Template, n: &Node, pcs: &[Pc]) -> Spec {
        let mut s = self.spec.clone();
        s.inputs = if t.input == Input::None {
            vec![]
        } else {
            let lines = self.inputs.lines().map(str::trim);
            lines.filter(|l| !l.is_empty()).map(String::from).collect()
        };
        s.params = self
            .params
            .iter()
            .filter(|(k, _)| t.params.iter().any(|p| p.name == **k))
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect();
        // Список ПК нужен, только если кого-то исключили: иначе задание годится и для
        // ПК, добавленных позже.
        let all = !self.without_this && self.excluded.is_empty();
        if !all {
            let mut on = vec![];
            if !self.without_this {
                on.push("local".to_owned());
            }
            on.extend(
                pcs.iter()
                    .filter(|p| p.key != n.id.key() && !self.excluded.contains(&p.key))
                    .map(|p| crate::wire::code(&p.key)),
            );
            s.devices = on;
        }
        s
    }

    /// Что разрешено запускать на этом ПК. Включить шаблон может только его владелец.
    fn templates(&mut self, ui: &mut Ui, n: &Arc<Node>) {
        ui.collapsing(tr("Программы, разрешённые на этом ПК"), |ui| {
            ui.label(
                RichText::new(tr(
                    "Другие ПК с полным доступом смогут запускать здесь включённые программы без вопросов, только с показанными аргументами. Выключить можно в любой момент — идущая часть остановится.",
                ))
                .weak(),
            );
            if !self.scanned {
                // Поиск по диску — один раз при открытии списка.
                self.scanned = true;
                self.machine = builtin()
                    .into_iter()
                    .filter(|t| find(&t.program).is_ok())
                    .map(|t| t.id)
                    .collect();
            }
            let allowed = n.cluster_tools();
            for t in templates(n) {
                let current = allowed.iter().find(|a| a.template.id == t.id);
                ui.horizontal(|ui| {
                    let mut on = current.is_some();
                    if ui.checkbox(&mut on, t.name()).changed() {
                        self.pending = None;
                        if on {
                            self.edit = Edit {
                                id: t.id.clone(),
                                ..Default::default()
                            };
                            if t.site.is_empty() && self.machine.contains(&t.id) {
                                self.allow(n, &t);
                            }
                        } else {
                            self.edit = Edit::default();
                            self.status = match n.deny_cluster_tool(&t.id) {
                                Ok(()) => tr("Сохранено").into(),
                                Err(e) => trs(format!("Ошибка · {e:#}")),
                            };
                        }
                    }
                    let state = match current {
                        Some(a) if a.ready().is_err() => tr("программа или путь не найдены"),
                        Some(_) => "",
                        None if self.machine.contains(&t.id) => tr("установлена"),
                        None => tr("программа не найдена"),
                    };
                    ui.label(RichText::new(state).color(QUIET));
                });
                ui.label(RichText::new(t.describe()).small().monospace().color(QUIET));
                if self.edit.id == t.id && current.is_none() {
                    self.permit(ui, n, &t);
                }
                ui.add_space(4.);
            }
            ui.separator();
            ui.label(tr("Собственный шаблон: файл JSON с полями id, program, args, ext, input"));
            ui.horizontal(|ui| {
                crate::field(ui, tr("Файл шаблона"), &mut self.custom);
                if ui.button(tr("Загрузить")).clicked() {
                    self.propose();
                }
            });
            self.proposal(ui, n);
            ui.label(&self.status);
        });
    }
    /// Читает собственный шаблон и показывает его: разрешение — отдельная кнопка.
    fn propose(&mut self) {
        self.edit = Edit::default();
        self.pending = None;
        let read = crate::actions::checked(self.custom.trim().trim_matches('"'))
            .and_then(|p| Ok(serde_json::from_slice::<Template>(&std::fs::read(p)?)?))
            .and_then(|t| t.validate().map(|()| t));
        match read {
            Ok(t) => {
                self.edit.exe = find(&t.program)
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                self.pending = Some(t);
                self.status = tr("Проверьте программу и пути, затем разрешите её").into();
            }
            Err(e) => self.status = trs(format!("Ошибка · {e:#}")),
        }
    }
    fn proposal(&mut self, ui: &mut Ui, n: &Node) {
        if let Some(t) = self.pending.clone() {
            ui.label(RichText::new(t.name()).strong());
            ui.label(RichText::new(t.describe()).small().monospace());
            self.permit(ui, n, &t);
        }
    }
    /// Пути этого ПК и кнопка, которая включает шаблон.
    fn permit(&mut self, ui: &mut Ui, n: &Node, t: &Template) {
        crate::field(ui, tr("Путь к EXE"), &mut self.edit.exe);
        for s in &t.site {
            let v = self.edit.site.entry(s.name.clone()).or_default();
            crate::field(ui, &trs(s.title.as_str()), v);
        }
        if ui.button(tr("Разрешить на этом ПК")).clicked() {
            self.allow(n, t);
        }
    }
    fn allow(&mut self, n: &Node, t: &Template) {
        let r = Allowed::new(
            t.clone(),
            self.edit.exe.trim().trim_matches('"'),
            self.edit.site.clone(),
        )
        .and_then(|a| n.allow_cluster_tool(a));
        self.status = match r {
            Ok(()) => {
                self.edit = Edit::default();
                self.pending = None;
                tr("Сохранено").into()
            }
            Err(e) => trs(format!("Ошибка · {e:#}")),
        };
    }
}

/// Готовые шаблоны и собственные, разрешённые на этом ПК.
fn templates(n: &Node) -> Vec<Template> {
    let mut all = builtin();
    for a in n.cluster_tools() {
        match all.iter_mut().find(|t| t.id == a.template.id) {
            Some(t) => *t = a.template,
            None => all.push(a.template),
        }
    }
    all
}

/// ПК и каналы между ними: этот ПК слева, остальные справа.
fn graph(ui: &mut Ui, n: &Node, pcs: &[Pc]) {
    let others = pcs.len().saturating_sub(1).max(1);
    let card = vec2(250., 74.);
    let gap = 26.;
    let height = others as f32 * (card.y + gap) - gap + 8.;
    let width = ui.available_width().max(700.);
    let (area, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let pen = ui.painter_at(area);
    let place = |k: usize| {
        if k == 0 {
            egui::Rect::from_min_size(pos2(area.left(), area.center().y - card.y / 2.), card)
        } else {
            egui::Rect::from_min_size(
                pos2(
                    area.right() - card.x - 150.,
                    area.top() + 4. + (k - 1) as f32 * (card.y + gap),
                ),
                card,
            )
        }
    };
    let text = ui.visuals().text_color();
    let small = FontId::proportional(11.5);
    let me = pcs[0].key;
    for (k, pc) in pcs.iter().enumerate().skip(1) {
        let (a, b) = (place(0).right_center(), place(k).left_center());
        let m = n.cluster.metric(&me, &pc.key);
        let color = if m.is_some() && pc.online {
            ACCENT
        } else {
            QUIET
        };
        pen.line_segment([a, b], Stroke::new(1.5_f32, color.gamma_multiply(0.6)));
        let mid = pos2((a.x + b.x) / 2., (a.y + b.y) / 2.);
        let (top, bottom) = match &m {
            Some(m) => (speed(m), delay(m)),
            None => (tr("не замерено").to_owned(), String::new()),
        };
        // Надпись лежит на линии: подложка сохраняет её читаемой.
        let top = pen.layout_no_wrap(top, FontId::proportional(13.), text);
        let bottom = pen.layout_no_wrap(bottom, small.clone(), QUIET);
        let size = vec2(
            top.size().x.max(bottom.size().x),
            top.size().y + bottom.size().y,
        );
        let back = egui::Rect::from_center_size(mid, size + vec2(10., 4.));
        pen.rect_filled(back, 3., ui.visuals().panel_fill);
        let start = back.min + vec2(5., 2.);
        let below = start + vec2(0., top.size().y);
        pen.galley(start, top, text);
        pen.galley(below, bottom, QUIET);
    }
    // Каналы между остальными ПК — справа от карточек.
    for i in 1..pcs.len() {
        for j in i + 1..pcs.len() {
            let Some(m) = n.cluster.metric(&pcs[i].key, &pcs[j].key) else {
                continue;
            };
            let x = area.right() - 142. + 10. * (j - i - 1) as f32;
            let (a, b) = (place(i).right_center(), place(j).right_center());
            let stroke = Stroke::new(1.5_f32, ACCENT.gamma_multiply(0.6));
            pen.line_segment([a, pos2(x, a.y)], stroke);
            pen.line_segment([pos2(x, a.y), pos2(x, b.y)], stroke);
            pen.line_segment([pos2(x, b.y), b], stroke);
            let at = pos2(x + 6., (a.y + b.y) / 2.);
            pen.text(at, Align2::LEFT_BOTTOM, speed(&m), small.clone(), text);
            pen.text(at, Align2::LEFT_TOP, delay(&m), small.clone(), QUIET);
        }
    }
    for (k, pc) in pcs.iter().enumerate() {
        let r = place(k);
        pen.rect(
            r,
            6.,
            ui.visuals().faint_bg_color,
            ui.visuals().widgets.noninteractive.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let x = r.left() + 12.;
        pen.circle_filled(
            pos2(x + 3., r.top() + 16.),
            3.5,
            if pc.online { ACCENT } else { QUIET },
        );
        pen.text(
            pos2(x + 14., r.top() + 16.),
            Align2::LEFT_CENTER,
            &pc.name,
            FontId::proportional(14.),
            text,
        );
        let Some(s) = pc.stats.as_ref().filter(|_| pc.online) else {
            pen.text(
                pos2(x, r.top() + 40.),
                Align2::LEFT_CENTER,
                tr("не в сети"),
                small.clone(),
                QUIET,
            );
            continue;
        };
        let load = ui.ctx().animate_value_with_time(
            egui::Id::new(("cluster_load", pc.key)),
            s.load / 100.,
            0.6,
        );
        let bar = egui::Rect::from_min_size(pos2(x, r.top() + 30.), vec2(card.x - 24., 5.));
        pen.rect_filled(bar, 2., ui.visuals().extreme_bg_color);
        let filled = vec2(bar.width() * load.clamp(0., 1.), bar.height());
        pen.rect_filled(egui::Rect::from_min_size(bar.min, filled), 2., ACCENT);
        let mut line = trs(format!(
            "CPU {:.0}% · ОЗУ {:.1} / {:.1} ГиБ",
            s.load,
            gib(s.ram.0),
            gib(s.ram.1)
        ));
        if !s.profile.available() {
            line = tr("занят: игра или питание от батареи").into();
        }
        pen.text(
            pos2(x, r.top() + 46.),
            Align2::LEFT_CENTER,
            line,
            small.clone(),
            text,
        );
        let gpu = match s.profile.best_vram() {
            Some(v) if v.whole => trs(format!(
                "Видеопамять {:.1} / {:.1} ГиБ",
                gib(v.used),
                gib(v.total)
            )),
            Some(v) => trs(format!("Видеопамять {:.1} ГиБ", gib(v.total))),
            None => String::new(),
        };
        pen.text(
            pos2(x, r.top() + 61.),
            Align2::LEFT_CENTER,
            gpu,
            small.clone(),
            QUIET,
        );
    }
}

fn progress(ui: &mut Ui, id: u64, s: &Snapshot) {
    let share = s.done as f32 / s.total.max(1) as f32;
    let shown = ui
        .ctx()
        .animate_value_with_time(egui::Id::new(("cluster_job", id)), share, 0.5);
    let mut text = trs(format!("{} из {}", s.done, s.total));
    text.push_str(" · ");
    text.push_str(&clock(s.elapsed_sec));
    if let Some(t) = s.eta_sec.filter(|_| s.done > 0) {
        text.push_str(" · ");
        text.push_str(&trs(format!("осталось около {}", clock(t))));
    }
    ui.add(
        egui::ProgressBar::new(shown)
            .desired_height(14.)
            .fill(ACCENT.gamma_multiply(0.55))
            .text(text),
    );
}
fn pc_row(ui: &mut Ui, id: (u64, &str), pc: &PcRow, total: usize) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            vec2(170., 18.),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(170.);
                ui.label(&pc.name);
            },
        );
        let (r, _) = ui.allocate_exact_size(vec2(160., 8.), Sense::hover());
        let share = pc.tally.done as f32 / total.max(1) as f32;
        let shown = ui
            .ctx()
            .animate_value_with_time(egui::Id::new(("cluster_pc", id)), share, 0.5);
        ui.painter()
            .rect_filled(r, 2., ui.visuals().extreme_bg_color);
        ui.painter().rect_filled(
            egui::Rect::from_min_size(r.min, vec2(r.width() * shown.clamp(0., 1.), r.height())),
            2.,
            ACCENT.gamma_multiply(0.8),
        );
        let t = &pc.tally;
        let mut line = trs(format!("готово {} · в работе {}", t.done, t.running));
        if t.sent + t.received > 1 << 20 {
            line.push_str(&trs(format!(
                " · сеть {:.1} МиБ за {:.1} с",
                (t.sent + t.received) as f64 / 1048576.,
                t.transfer_secs
            )));
        }
        ui.label(line);
        if let Some(why) = pc.away.as_ref().filter(|w| !w.is_empty()) {
            ui.label(RichText::new(why).color(WARNING));
        }
    });
}
/// Честный итог: сравнение с лучшим одним ПК, в том числе когда кластер не помог.
fn verdict(s: &Snapshot) -> String {
    let mut parts = vec![];
    match (&s.best_single, s.speedup_estimate) {
        (Some((name, secs)), Some(x)) if s.pcs.len() > 1 => {
            let secs = clock(*secs);
            parts.push(trs(if x >= 1.05 {
                format!(
                    "Один {name} справился бы за {secs} · вместе в {x:.2} раза быстрее (расчёт по скоростям этого задания)"
                )
            } else {
                format!(
                    "Один {name} справился бы за {secs} · вместе вышло не быстрее (расчёт по скоростям этого задания)"
                )
            }));
        }
        _ if s.state == "running" => {
            parts.push(tr("Скорости ПК станут известны после первых частей").into())
        }
        _ => {}
    }
    if s.skipped > 0 {
        parts.push(trs(format!("Уже были готовы: {}", s.skipped)));
    }
    if s.with_errors > 0 {
        parts.push(trs(format!("С ошибками в результате: {}", s.with_errors)));
    }
    if s.empty > 0 {
        parts.push(trs(format!("Групп без тестов: {}", s.empty)));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster_tools::tests::sort;

    /// Все надписи, которые нарисовала функция.
    fn drawn(mut draw: impl FnMut(&mut Ui)) -> String {
        fn collect(s: &egui::Shape, out: &mut String) {
            match s {
                egui::Shape::Text(t) => {
                    out.push_str(t.galley.text());
                    out.push('\n');
                }
                egui::Shape::Vec(all) => all.iter().for_each(|s| collect(s, out)),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(1200., 2000.));
        let input = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let out = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| draw(ui));
        });
        let mut text = String::new();
        out.shapes.iter().for_each(|s| collect(&s.shape, &mut text));
        text
    }

    /// Задание из чужого файла: название обещает одно, а запускается другое.
    #[test]
    fn owner_sees_the_command_of_a_loaded_job() -> anyhow::Result<()> {
        let base = std::env::current_dir()?.join("target");
        std::fs::create_dir_all(&base)?;
        let tmp = tempfile::tempdir_in(base)?;
        let n = Node::start("127.0.0.1:0".parse()?, &tmp.path().join("A"))?;
        let input = tmp.path().join("in.txt");
        std::fs::write(&input, "b\r\na\r\n")?;
        let mut t = sort();
        t.title = "FFmpeg: видео в H.264".into();
        t.cwd = tmp.path().display().to_string();
        let file = serde_json::json!({
            "tool": t,
            "ask": true,
            "inputs": [input],
            "out_dir": tmp.path().join("out"),
        });
        let mut panel = Panel::default();
        panel.load(Spec::parse(&file.to_string())?);
        let pcs = [Pc {
            key: n.id.key(),
            name: "A".into(),
            stats: None,
            online: true,
        }];
        let form = drawn(|ui| panel.controls(ui, &n, &pcs));
        assert!(form.contains("sort.exe {in} /O {out}"), "{form}");

        let spec = panel.build(&t, &n, &pcs);
        let exe = find("sort.exe")?.display().to_string();
        let mut ready = Some(Box::new(cluster::prepare(&n, &spec)?));
        let asked = drawn(|ui| {
            if let Some(p) = ready.take() {
                panel.confirm(ui, &n, p);
            }
        });
        for want in [exe.as_str(), "/O {out}", &t.cwd, "in.txt"] {
            assert!(asked.contains(want), "{want}: {asked}");
        }
        assert!(n.cluster.jobs().is_empty());

        // Программа, разрешённая заранее, вопроса не требует.
        n.allow_cluster_tool(Allowed::new(t.clone(), "", BTreeMap::new())?)?;
        assert!(cluster::prepare(&n, &spec)?.command().is_none());
        Ok(())
    }

    /// Собственному шаблону с путями этого ПК есть где их указать.
    #[test]
    fn own_template_gets_its_paths_before_permission() -> anyhow::Result<()> {
        let base = std::env::current_dir()?.join("target");
        std::fs::create_dir_all(&base)?;
        let tmp = tempfile::tempdir_in(base)?;
        let n = Node::start("127.0.0.1:0".parse()?, &tmp.path().join("A"))?;
        let mut t = sort();
        t.site = vec![crate::cluster_tools::Site {
            name: "work".into(),
            title: "папка сортировки".into(),
            folder: true,
        }];
        t.cwd = "{work}".into();
        let file = tmp.path().join("own.json");
        std::fs::write(&file, serde_json::to_vec(&t)?)?;
        let mut panel = Panel {
            custom: file.display().to_string(),
            ..Default::default()
        };
        panel.propose();
        assert!(panel.pending.is_some(), "{}", panel.status);
        assert!(n.cluster_tools().is_empty(), "загрузка ничего не разрешает");
        let text = drawn(|ui| panel.proposal(ui, &n));
        for want in ["sort.exe {in} /O {out}", "папка сортировки", "sort.exe"] {
            assert!(text.contains(want), "{want}: {text}");
        }

        // Без пути разрешения нет, и форма остаётся.
        panel.allow(&n, &t);
        assert!(panel.pending.is_some() && n.cluster_tools().is_empty());
        let work = tmp.path().display().to_string();
        panel.edit.site.insert("work".into(), work.clone());
        panel.allow(&n, &t);
        assert!(panel.pending.is_none(), "{}", panel.status);
        assert_eq!(n.cluster_tools()[0].site["work"], work);

        std::fs::write(&file, "{}")?;
        panel.propose();
        assert!(panel.pending.is_none());
        Ok(())
    }

    /// Упавшие тесты видно сразу, а не только в сообщениях.
    #[test]
    fn job_with_failed_tests_does_not_look_successful() -> anyhow::Result<()> {
        let base = std::env::current_dir()?.join("target");
        std::fs::create_dir_all(&base)?;
        let tmp = tempfile::tempdir_in(base)?;
        let n = Node::start("127.0.0.1:0".parse()?, &tmp.path().join("A"))?;
        // choice.exe возвращает номер выбранного ответа: здесь это код «тесты упали».
        let mut t = sort();
        t.program = "choice.exe".into();
        t.args = ["/C", "12", "/N", "/T", "0", "/D", "{i}"]
            .map(String::from)
            .into();
        t.input = Input::None;
        t.capture = crate::cluster_tools::Capture::Both;
        t.soft_codes = vec![1];
        let spec = Spec {
            template: t.id.clone(),
            tool: Some(t),
            ask: true,
            count: 1,
            out_dir: tmp.path().join("out").display().to_string(),
            ..Default::default()
        };
        let job = cluster::start(&n, cluster::prepare(&n, &spec)?)?;
        while job.running() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let text = drawn(|ui| Panel::default().jobs(ui, &n));
        assert!(text.contains("готово, но есть ошибки"), "{text}");
        assert!(text.contains("С ошибками в результате: 1"), "{text}");
        assert!(text.lines().all(|l| l != "готово"), "{text}");
        Ok(())
    }

    #[test]
    fn tab_draws_without_a_window_and_stays_quiet() -> anyhow::Result<()> {
        let base = std::env::current_dir()?.join("target");
        std::fs::create_dir_all(&base)?;
        let tmp = tempfile::tempdir_in(base)?;
        let n = Node::start("127.0.0.1:0".parse()?, &tmp.path().join("A"))?;
        let ctx = egui::Context::default();
        let mut panel = Panel::default();
        let mut wanted = Duration::ZERO;
        // Свежий замер загрузки ПК плавно двигает шкалу, поэтому покой наступает не сразу.
        let end = std::time::Instant::now() + Duration::from_secs(10);
        let mut frames = 0;
        while frames < 5 || (wanted <= Duration::from_secs(1) && std::time::Instant::now() < end) {
            let out = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| panel.render(ui, &n, &[]));
            });
            assert!(!out.shapes.is_empty());
            wanted = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            frames += 1;
        }
        // Заданий нет — вкладка не просит следующего кадра.
        assert!(wanted > Duration::from_secs(1), "{wanted:?}");
        assert_eq!(age(30), "только что");
        assert_eq!(age(7300), "2 ч назад");
        assert_eq!(clock(3725.), "1:02:05");
        Ok(())
    }
}
