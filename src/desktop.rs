mod commands;
mod model;
mod ole;
mod recycle;
pub(crate) mod shell;
mod surface;
mod work;
use super::*;
use anyhow::{Result, bail, ensure};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
};
use tree::{Target, query};

type Entries = Vec<(String, bool)>;
type Progress = Arc<Mutex<(usize, usize, u64, u64)>>;
#[derive(Default)]
pub(super) struct Snapshot {
    programs: Vec<(String, String)>,
    drives: Entries,
    processes: Vec<Process>,
}
struct Host {
    id: Target,
    label: String,
    load: f32,
    free: f32,
    profile: crate::profile::Profile,
}
impl Host {
    fn new(id: Target, s: &Stats) -> Self {
        let label = match id {
            None => crate::i18n::tr("Этот ПК").into(),
            Some(p) => format!("{} · {}", s.host, p.addr),
        };
        Self {
            id,
            label,
            load: s.load,
            free: s.ram.1.saturating_sub(s.ram.0) as f32 / 1073741824.,
            profile: s.profile.clone(),
        }
    }
    /// Оценка из профиля узла; недоступный узел (батарея/игра) — минимум.
    fn score(&self) -> f32 {
        self.profile.score(self.load, self.free).unwrap_or(f32::MIN)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Item {
    host: Target,
    path: String,
    dir: bool,
}
#[derive(Clone)]
enum Action {
    Command(Target, Request),
    Paste(Item, Target, String),
}
pub(super) enum Update {
    Snapshot(HashMap<Target, Snapshot>, String),
    Folder(Target, String, Entries),
    Output(String),
    Status(String),
}
#[derive(Default)]
pub(super) struct Desktop {
    space: work::Workspace,
    view: view::Viewer,
    pool: pool::Panel,
    pub active: bool,
    tab: usize,
    data: HashMap<Target, Snapshot>,
    search: String,
    selected: String,
    manual: Option<(Target, String)>,
    pins: HashMap<String, Target>,
    args: String,
    console: bool,
    output: String,
    filter: String,
    sort: usize,
    reverse: bool,
    folder: Option<(Target, String, Entries)>,
    address: String,
    clipboard: Option<Item>,
    pending: Option<Action>,
    progress: Progress,
}

fn parse_path(s: &str) -> Result<(&str, &str)> {
    // The label can itself contain a TCP port. Split at the drive suffix.
    let (left, tail) = s
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("Нужен путь ПК:C:\\"))?;
    let (host, drive) = left
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("Нет устройства"))?;
    ensure!(
        !host.trim().is_empty()
            && !host.contains(['\\', '/'])
            && drive.len() == 1
            && drive.as_bytes()[0].is_ascii_alphabetic()
            && tail.starts_with('\\')
            && !tail.contains(['/', '\0'])
            && !tail.split('\\').any(|x| matches!(x, "." | "..")),
        "Нужен путь ПК:C:\\папка"
    );
    Ok((host, &s[host.len() + 1..]))
}

struct Program<'a> {
    name: &'a str,
    locations: Vec<(&'a Host, &'a str)>,
}
fn catalog<'a>(
    hosts: &'a [Host],
    data: &'a HashMap<Target, Snapshot>,
) -> BTreeMap<String, Program<'a>> {
    let mut result = BTreeMap::new();
    for h in hosts {
        if let Some(s) = data.get(&h.id) {
            for (name, path) in &s.programs {
                let key = format!(
                    "{} · {}",
                    name,
                    Path::new(path)
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                )
                .to_lowercase();
                let app = result.entry(key).or_insert_with(|| Program {
                    name,
                    locations: vec![],
                });
                if !app
                    .locations
                    .iter()
                    .any(|(host, p)| host.id == h.id && p.eq_ignore_ascii_case(path))
                {
                    app.locations.push((h, path));
                }
            }
        }
    }
    result
}
fn choose<'a>(app: &Program<'a>, wanted: Option<Target>) -> Option<(&'a Host, &'a str)> {
    let all: Vec<(&'a Host, &'a str)> = app
        .locations
        .iter()
        .copied()
        .filter(|(h, _)| wanted.is_none_or(|id| id == h.id))
        .collect();
    // Сначала доступные узлы (не от батареи, без полноэкранной игры); если таких
    // нет — любой, чтобы действие не зависало совсем.
    let available: Vec<(&'a Host, &'a str)> = all
        .iter()
        .copied()
        .filter(|(h, _)| h.profile.available())
        .collect();
    let pool = if available.is_empty() {
        &all
    } else {
        &available
    };
    pool.iter()
        .copied()
        .max_by(|(a, _), (b, _)| a.score().total_cmp(&b.score()))
}
fn processes<'a>(
    hosts: &'a [Host],
    data: &'a HashMap<Target, Snapshot>,
    filter: &str,
    sort: usize,
    reverse: bool,
) -> Vec<(&'a Host, &'a Process)> {
    let mut rows = vec![];
    let filter = filter.to_lowercase();
    for h in hosts {
        if let Some(s) = data.get(&h.id) {
            for p in &s.processes {
                if format!("{} {} {}", h.label, p.0, p.2)
                    .to_lowercase()
                    .contains(&filter)
                {
                    rows.push((h, p))
                }
            }
        }
    }
    rows.sort_by(|(a, p), (b, q)| match sort {
        0 => a.label.cmp(&b.label),
        1 => p.0.cmp(&q.0),
        _ => p.2.cmp(&q.2),
    });
    if reverse {
        rows.reverse()
    }
    rows
}
fn snapshot(n: &Node, ids: Vec<Target>) -> Update {
    let mut data = HashMap::new();
    let mut errors = vec![];
    for id in ids {
        let load = || -> Result<Snapshot> {
            let Reply::Programs(programs) = query(n, id, Request::Programs)? else {
                bail!("Нет программ")
            };
            let Reply::Entries(drives) = query(n, id, Request::List(String::new()))? else {
                bail!("Нет дисков")
            };
            let Reply::Processes(processes) = query(n, id, Request::Processes)? else {
                bail!("Нет процессов")
            };
            Ok(Snapshot {
                programs,
                drives,
                processes,
            })
        };
        match load() {
            Ok(s) => {
                data.insert(id, s);
            }
            Err(e) => errors.push(format!(
                "{} · {e}",
                id.map_or(crate::i18n::tr("Этот ПК").into(), |p| p
                    .addr
                    .to_string())
            )),
        }
    }
    Update::Snapshot(data, errors.join(" · "))
}
fn open_folder(n: &Node, id: Target, path: String) -> Result<Update> {
    let Reply::Entries(rows) = query(n, id, Request::List(path.clone()))? else {
        bail!("Нет каталога")
    };
    Ok(Update::Folder(id, path, rows))
}
impl Desktop {
    pub(super) fn transferring(&self) -> bool {
        self.space.transferring()
    }
    pub(super) fn attach(&mut self, frame: &eframe::Frame) {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if self.active
            && self.tab == 6
            && self.space.bridge.is_none()
            && let Ok(handle) = frame.window_handle()
            && let RawWindowHandle::Win32(w) = handle.as_raw()
        {
            match ole::Bridge::new(w.hwnd.get()) {
                Ok(bridge) => self.space.bridge = Some(bridge),
                Err(e) => self.space.message = crate::i18n::trs(format!("OLE недоступен · {e}")),
            }
        }
    }

    pub fn apply(&mut self, v: Update, status: &mut String) {
        match v {
            Update::Snapshot(data, errors) => {
                self.data = data;
                if !errors.is_empty() {
                    *status = errors
                }
            }
            Update::Folder(id, path, rows) => self.folder = Some((id, path, rows)),
            Update::Output(s) => self.output = s,
            Update::Status(s) => *status = s,
        }
    }
    fn launcher(&mut self, ui: &mut Ui, hosts: &[Host]) {
        field(ui, crate::i18n::tr("Поиск программ"), &mut self.search);
        let apps = catalog(hosts, &self.data);
        let needle = self.search.to_lowercase();
        let matches: Vec<_> = apps
            .iter()
            .filter(|(key, _)| key.contains(&needle))
            .collect();
        egui::ScrollArea::vertical()
            .id_salt("apps")
            .max_height(185.)
            .show_rows(ui, 24., matches.len(), |ui, range| {
                for i in range {
                    let (key, app) = matches[i];
                    let names = app
                        .locations
                        .iter()
                        .map(|(h, _)| h.label.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    if ui
                        .selectable_label(
                            self.selected == *key,
                            format!("{}   ·   {names}", app.name),
                        )
                        .clicked()
                    {
                        self.selected = key.clone();
                        self.manual = None;
                        self.args.clear();
                    }
                }
            });
        ui.separator();
        if let Some(app) = apps
            .get(&self.selected)
            .filter(|_| self.selected.contains(&needle))
        {
            ui.heading(app.name);
            let pin = self.pins.get(&self.selected).copied();
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(
                    &mut self.manual,
                    None,
                    if pin.is_some() {
                        crate::i18n::tr("По закреплению")
                    } else {
                        crate::i18n::tr("Авто")
                    },
                );
                for (h, path) in &app.locations {
                    let duplicate = app
                        .locations
                        .iter()
                        .filter(|(other, _)| other.id == h.id)
                        .count()
                        > 1;
                    let label = if duplicate {
                        format!("{} · {path}", h.label)
                    } else {
                        h.label.clone()
                    };
                    ui.selectable_value(&mut self.manual, Some((h.id, path.to_string())), label)
                        .on_hover_text(*path);
                }
                if pin.is_some() && ui.button(crate::i18n::tr("Снять закрепление")).clicked()
                {
                    self.pins.remove(&self.selected);
                    self.manual = None;
                }
            });
            let chosen = match &self.manual {
                Some((id, exe)) => app
                    .locations
                    .iter()
                    .copied()
                    .find(|(h, path)| h.id == *id && *path == exe),
                None => choose(app, pin),
            };
            if let Some((h, path)) = chosen {
                let reason = if self.manual.is_some() {
                    crate::i18n::tr("Вручную")
                } else if pin.is_some() {
                    crate::i18n::tr("Закреплено")
                } else {
                    crate::i18n::tr("Лучший балл по профилю узла")
                };
                ui.label(crate::i18n::trs(format!(
                    "{reason} · {} · CPU {:.0}% · свободно {:.1} ГиБ",
                    h.label, h.load, h.free
                )));
                ui.monospace(path);
                if ui
                    .button(crate::i18n::tr("Закрепить этот узел на сеанс"))
                    .clicked()
                {
                    self.pins.insert(self.selected.clone(), h.id);
                    self.manual = None;
                }
                ui.checkbox(
                    &mut self.console,
                    crate::i18n::tr("Консоль · получить вывод и код завершения (до 60 с)"),
                );
                ui.label(crate::i18n::tr("Аргументы по одному в строке"));
                ui.text_edit_multiline(&mut self.args);
                if h.id.is_some() {
                    ui.colored_label(
                        Color32::YELLOW,
                        crate::i18n::trs(format!("Окно появится на удалённом экране {}.", h.label)),
                    );
                }
                if ui.button(crate::i18n::tr("Запустить…")).clicked() {
                    let args = self.args.lines().map(String::from).collect();
                    let r = if self.console {
                        Request::Console(path.into(), args)
                    } else {
                        Request::Run(path.into(), args)
                    };
                    self.pending = Some(Action::Command(h.id, r));
                }
            } else {
                ui.label(crate::i18n::tr(
                    "Выбранный узел недоступен. Снимите закрепление или выберите другой.",
                ));
            }
        } else {
            ui.label(crate::i18n::tr(
                "Выберите программу из списка. Для новых узлов обновите данные.",
            ));
        }
        if !self.output.is_empty() {
            ui.separator();
            ui.monospace(&self.output);
        }
    }
    fn processes(&mut self, ui: &mut Ui, hosts: &[Host]) {
        field(ui, crate::i18n::tr("Фильтр"), &mut self.filter);
        ui.horizontal(|ui| {
            for (i, title) in [
                crate::i18n::tr("Устройство"),
                "PID",
                crate::i18n::tr("Процесс"),
            ]
            .into_iter()
            .enumerate()
            {
                if ui
                    .selectable_label(
                        self.sort == i,
                        format!(
                            "{title} {}",
                            if self.sort != i {
                                ""
                            } else if self.reverse {
                                "↓"
                            } else {
                                "↑"
                            }
                        ),
                    )
                    .clicked()
                {
                    self.reverse = self.sort == i && !self.reverse;
                    self.sort = i;
                }
            }
        });
        let rows = processes(hosts, &self.data, &self.filter, self.sort, self.reverse);
        egui::Grid::new("proc").striped(true).show(ui, |ui| {
            ui.strong(crate::i18n::tr("Устройство"));
            ui.strong("PID");
            ui.strong(crate::i18n::tr("Процесс"));
            ui.end_row();
            for (h, p) in rows {
                ui.label(&h.label);
                ui.monospace(p.0.to_string());
                ui.label(&p.2);
                if ui.small_button(crate::i18n::tr("Остановить…")).clicked() {
                    self.pending = Some(Action::Command(h.id, Request::Stop(p.clone())))
                }
                ui.end_row();
            }
        });
    }

    fn files(
        &mut self,
        ui: &mut Ui,
        hosts: &[Host],
        status: &mut String,
    ) -> Option<(Target, String)> {
        let mut open = None;
        ui.horizontal_wrapped(|ui| {
            for h in hosts {
                if let Some(s) = self.data.get(&h.id) {
                    ui.push_id(h.id, |ui| {
                        ui.collapsing(&h.label, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                for (drive, _) in &s.drives {
                                    if ui.button(drive).clicked() {
                                        open = Some((h.id, drive.clone()))
                                    }
                                }
                            });
                        })
                    });
                }
            }
        });
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut self.address);
            if ui.button(crate::i18n::tr("Открыть")).clicked() {
                match parse_path(&self.address) {
                    Ok((host, path)) => {
                        if let Some(h) = hosts.iter().find(|h| h.label == host) {
                            open = Some((h.id, path.into()))
                        } else {
                            *status = crate::i18n::tr("Устройство недоступно").into()
                        }
                    }
                    Err(e) => *status = e.to_string(),
                }
            }
        });
        if let Some(item) = &self.clipboard {
            let label = hosts
                .iter()
                .find(|h| h.id == item.host)
                .map_or(crate::i18n::tr("нет связи"), |h| h.label.as_str());
            ui.label(crate::i18n::trs(format!(
                "В буфере · {label}:{}",
                item.path
            )));
        }
        if let Some((id, path, rows)) = &self.folder
            && let Some(h) = hosts.iter().find(|h| h.id == *id)
        {
            ui.monospace(format!("{}:{path}", h.label));
            ui.horizontal(|ui| {
                if let Some(parent) = Path::new(path).parent()
                    && ui.button(crate::i18n::tr("Вверх")).clicked()
                {
                    open = Some((*id, parent.display().to_string()));
                }
                if ui.button(crate::i18n::tr("Обновить папку")).clicked() {
                    open = Some((*id, path.clone()));
                }
                if let Some(item) = &self.clipboard
                    && hosts.iter().any(|h| h.id == item.host)
                    && let Some(name) = Path::new(&item.path).file_name()
                    && !name.to_string_lossy().contains(':')
                    && ui.button(crate::i18n::tr("Вставить сюда…")).clicked()
                {
                    self.pending = Some(Action::Paste(
                        item.clone(),
                        *id,
                        Path::new(path).join(name).display().to_string(),
                    ));
                }
            });
            egui::ScrollArea::vertical()
                .id_salt("folder")
                .max_height(500.)
                .show_rows(ui, 24., rows.len(), |ui, range| {
                    for i in range {
                        let (child, dir) = &rows[i];
                        if Path::new(child).parent() != Some(Path::new(path)) {
                            continue;
                        }
                        ui.horizontal(|ui| {
                            if ui.small_button(crate::i18n::tr("Копировать")).clicked() {
                                self.clipboard = Some(Item {
                                    host: *id,
                                    path: child.clone(),
                                    dir: *dir,
                                });
                            }
                            if ui.small_button(crate::i18n::tr("В корзину…")).clicked() {
                                self.pending =
                                    Some(Action::Command(*id, Request::Recycle(child.clone())))
                            }
                            let name = Path::new(child)
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy();
                            if *dir {
                                if ui.link(format!("▸ {name}")).clicked() {
                                    open = Some((*id, child.clone()))
                                }
                            } else {
                                ui.label(name);
                            }
                        });
                    }
                });
        }
        if let Some((id, path)) = &open
            && let Some(h) = hosts.iter().find(|h| h.id == *id)
        {
            self.address = format!("{}:{path}", h.label);
        }
        open
    }
}
impl App {
    fn hosts(&self) -> Vec<Host> {
        let mut hosts = vec![Host::new(
            None,
            self.local.back().unwrap_or(&Stats::default()),
        )];
        for r in &self.remotes {
            if r.online
                && matches!(r.access.as_str(), "Full" | "Control")
                && let Some(s) = r.history.back()
            {
                hosts.push(Host::new(Some(r.peer), s))
            }
        }
        hosts
    }
    fn refresh_desktop(&mut self) {
        let ids = self.hosts().iter().map(|h| h.id).collect();
        self.background(move |n| Ok(Event::Desktop(snapshot(&n, ids))));
        self.status = crate::i18n::tr("Обновляю программы, диски и процессы…").into();
    }
    pub(super) fn enter_desktop(&mut self, ctx: &egui::Context) {
        self.desk.active = true;
        self.desk.tab = 6;
        self.desk.space.windowed = false;
        self.desk.space.refresh = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
        self.refresh_desktop();
    }
    fn confirm_desktop(&mut self, ui: &mut Ui, hosts: &[Host], action: Action) {
        let label = |id| hosts.iter().find(|h| h.id == id).map(|h| h.label.as_str());
        ui.heading(crate::i18n::tr("Подтверждение"));
        if ui.button(crate::i18n::tr("Отмена")).clicked() {
            self.desk.pending = None;
            return;
        }
        let id = match &action {
            Action::Command(id, _) | Action::Paste(_, id, _) => *id,
        };
        let Some(name) = label(id) else {
            ui.label(crate::i18n::tr("Узел недоступен"));
            return;
        };
        ui.strong(name);
        match &action {
            Action::Command(_, r) => {
                if id.is_some() && matches!(r, Request::Run(..) | Request::Console(..)) {
                    ui.colored_label(
                        Color32::YELLOW,
                        crate::i18n::tr("Окно программы будет на удалённом ПК."),
                    );
                }
                ui.monospace(format!("{r:?}"));
            }
            Action::Paste(item, _, dst) => {
                let Some(src) = label(item.host) else {
                    ui.label(crate::i18n::tr("Источник недоступен"));
                    return;
                };
                ui.label(crate::i18n::trs(format!(
                    "Скопировать без перезаписи\n{src}:{}\n→ {name}:{dst}",
                    item.path
                )));
            }
        }
        if ui.button(crate::i18n::tr("Подтвердить")).clicked() {
            self.desk.pending = None;
            let progress = self.desk.progress.clone();
            *progress.lock().unwrap() = Default::default();
            if matches!(action, Action::Command(_, Request::Console(..))) {
                self.desk.output.clear();
            }
            self.background(move |n| {
                let reply = match action {
                    Action::Command(id, r) => query(&n, id, r)?,
                    Action::Paste(item, id, dst) => tree::transfer(
                        &n,
                        (item.host, item.path),
                        (id, dst),
                        item.dir,
                        |i, total, n, size| *progress.lock().unwrap() = (i, total, n, size),
                    )?,
                };
                Ok(Event::Desktop(match reply {
                    Reply::Ok(s) => Update::Status(s),
                    Reply::Output(s) => Update::Output(format!(
                        "{id_label}\n{s}",
                        id_label = id.map_or(crate::i18n::tr("Этот ПК").into(), |p| p
                            .addr
                            .to_string())
                    )),
                    _ => bail!("Неожиданный ответ"),
                }))
            });
        }
    }
    pub(super) fn desktop(&mut self, ctx: &egui::Context, n: &Node) {
        let mut exit = !self.desk.view.typing()
            && ctx.input(|i| i.key_pressed(egui::Key::Escape))
            && (self.desk.tab != 6 || self.desk.space.escape());
        let hosts = self.hosts();
        let online = self.remotes.iter().filter(|r| r.online).count();
        egui::TopBottomPanel::bottom("taskbar").show(ctx, |ui| {
            ui.add_space(5.);
            ui.horizontal_wrapped(|ui| {
                if ui.button(crate::i18n::tr("В окно · Esc")).clicked() {
                    exit = true
                }
                self.desk.space.bar(ui, &mut self.desk.tab, &hosts);
                ui.menu_button(format!("●  {online}/{}", self.remotes.len()), |ui| {
                    ui.colored_label(
                        Color32::LIGHT_GREEN,
                        crate::i18n::trs(format!("Этот ПК · {}", n.name)),
                    );
                    for r in &self.remotes {
                        ui.colored_label(
                            if r.online {
                                Color32::LIGHT_GREEN
                            } else {
                                Color32::GRAY
                            },
                            format!(
                                "{} · {} · {}",
                                r.peer.addr,
                                if r.online {
                                    crate::i18n::tr("на связи")
                                } else {
                                    crate::i18n::tr("нет связи")
                                },
                                r.access
                            ),
                        );
                    }
                });
                let mut t = windows_sys::Win32::Foundation::SYSTEMTIME::default();
                unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
                ui.monospace(format!("{:02}:{:02}", t.wHour, t.wMinute));
            });
            ui.add_space(5.);
        });
        if exit || self.desk.tab != 4 {
            self.desk.view.stop()
        }
        if exit {
            self.desk.space.leave();
            self.desk.active = false;
            self.desk.pending = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            return;
        }
        if self.desk.tab != 6 {
            self.desk.space.suspend();
            self.desk.space.bridge = None;
        }
        egui::TopBottomPanel::top("desktop_header").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.heading("OnePC Plus");
                crate::i18n::picker(ui);
                if ui
                    .add_enabled(
                        !self.busy && self.desk.pending.is_none(),
                        egui::Button::new(crate::i18n::tr("Обновить данные")),
                    )
                    .clicked()
                {
                    self.desk.space.refresh = true;
                    self.refresh_desktop()
                }
                ui.label(&self.status);
            });
            if self.busy {
                let (i, total, done, size) = *self.desk.progress.lock().unwrap();
                if total > 0 && i < total {
                    ui.add(
                        egui::ProgressBar::new(
                            (i as f32 + done as f32 / size.max(1) as f32) / total as f32,
                        )
                        .text(crate::i18n::trs(format!(
                            "Объект {} из {total} · {done} / {size} байт",
                            i + 1
                        ))),
                    );
                } else {
                    ui.spinner();
                }
            } else {
                *self.desk.progress.lock().unwrap() = Default::default()
            }
            if self.desk.tab == 6 {
                self.desk.space.status(ui)
            }
            incoming(ui, n);
        });
        egui::CentralPanel::default().show(ctx, |ui| {
            if self.desk.tab == 6 && self.desk.pending.is_none() {
                let env = work::Env {
                    ctx,
                    node: self.node.as_ref().unwrap(),
                    hosts: &hosts,
                    data: &self.desk.data,
                };
                self.desk.space.show(ui, &env);
                return;
            }
            egui::ScrollArea::vertical()
                .id_salt(("workspace", self.desk.tab))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    if let Some(action) = self.desk.pending.clone() {
                        self.confirm_desktop(ui, &hosts, action);
                        return;
                    }
                    if self.desk.tab >= 4 {
                        let peers = hosts.iter().filter_map(|h| h.id).collect::<Vec<_>>();
                        let node = self.node.as_ref().unwrap();
                        if self.desk.tab == 4 {
                            self.desk.view.ui(ui, node, &peers)
                        } else {
                            self.desk.pool.ui(ui, node, &peers)
                        }
                        return;
                    }
                    if self.desk.tab == 3 {
                        ui.strong(crate::i18n::tr(
                            "Суммарные ресурсы отдельных машин. У каждой свои CPU и память.",
                        ));
                        let tab = self.tab;
                        self.tab = 1;
                        self.content(ui, n);
                        self.tab = tab;
                        return;
                    }
                    ui.add_enabled_ui(!self.busy, |ui| match self.desk.tab {
                        0 => self.desk.launcher(ui, &hosts),
                        1 => {
                            if let Some((id, path)) = self.desk.files(ui, &hosts, &mut self.status)
                            {
                                self.background(move |n| {
                                    Ok(Event::Desktop(open_folder(&n, id, path)?))
                                });
                            }
                        }
                        _ => self.desk.processes(ui, &hosts),
                    });
                });
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[test]
    fn paths() {
        assert_eq!(
            parse_path(r"ПК · 127.0.0.1:45322:G:\Моя папка").unwrap(),
            ("ПК · 127.0.0.1:45322", r"G:\Моя папка")
        );
        assert_eq!(parse_path(r"Этот ПК:C:\").unwrap(), ("Этот ПК", r"C:\"));
        for bad in [
            r"C:\",
            r"A:\\server\x",
            r"ПК:C:foo",
            r"ПК:D:\..\bad",
            r"ПК:C:\x:ads",
            r":C:\",
        ] {
            assert!(parse_path(bad).is_err())
        }
    }
    #[test]
    fn merge_and_route() {
        let remote = Some(Peer {
            addr: "127.0.0.1:45325".parse().unwrap(),
            key: [1; 32],
        });
        let mut hosts = [
            Host {
                id: None,
                label: "A".into(),
                load: 50.,
                free: 4.,
                profile: Default::default(),
            },
            Host {
                id: remote,
                label: "B".into(),
                load: 50.,
                free: 12.,
                profile: Default::default(),
            },
        ];
        let snap = |name: &str, path: &str| Snapshot {
            programs: vec![(name.into(), path.into()); 2],
            processes: vec![(123, 55, name.into())],
            ..Default::default()
        };
        let data = HashMap::from([
            (None, snap("Editor", r"C:\editor.exe")),
            (remote, snap("EDITOR", r"D:\EDITOR.EXE")),
        ]);
        let apps = catalog(&hosts, &data);
        assert_eq!(apps.len(), 1);
        let app = apps.values().next().unwrap();
        assert_eq!(app.locations.len(), 2);
        assert_eq!(choose(app, None).unwrap().0.id, remote);
        assert_eq!(choose(app, Some(None)).unwrap().0.id, None);
        assert_eq!(processes(&hosts, &data, "123", 1, false).len(), 2);
        assert_eq!(processes(&hosts, &data, "b 123", 0, false)[0].0.id, remote);
        assert_eq!(processes(&hosts, &data, "", 0, true)[0].0.id, remote);
        hosts[1].load = 99.;
        let apps = catalog(&hosts, &data);
        assert_eq!(
            choose(apps.values().next().unwrap(), None).unwrap().0.id,
            None
        );
        let apps = catalog(&hosts[..1], &data);
        assert!(choose(apps.values().next().unwrap(), Some(remote)).is_none());
    }
    pub(crate) fn render_all(app: &mut App, ctx: &egui::Context) -> Result<()> {
        let Update::Snapshot(data, errors) = snapshot(
            app.node.as_ref().unwrap(),
            app.hosts().iter().map(|h| h.id).collect(),
        ) else {
            unreachable!()
        };
        assert!(errors.is_empty(), "{errors}");
        assert_eq!(data.len(), 2);
        for s in data.values() {
            assert!(!s.programs.is_empty() && !s.drives.is_empty() && !s.processes.is_empty());
        }
        println!("Desktop: {} programs", data[&None].programs.len());
        app.desk.data = data;
        app.desk.active = true;
        app.desk.selected = catalog(&app.hosts(), &app.desk.data)
            .keys()
            .next()
            .unwrap()
            .clone();
        for tab in 0..7 {
            app.desk.tab = tab;
            let output = ctx.run(Default::default(), |ctx| app.render(ctx));
            assert!(!output.shapes.is_empty());
        }
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        });
        let output = ctx.run(input, |ctx| app.render(ctx));
        assert!(!app.desk.active);
        assert!(output.viewport_output.values().any(|v| {
            v.commands
                .iter()
                .any(|cmd| matches!(cmd, egui::ViewportCommand::Fullscreen(false)))
        }));
        app.remotes[0].online = false;
        assert_eq!(app.hosts().len(), 1);
        app.remotes[0].online = true;
        app.remotes[0].access = "Monitor".into();
        assert_eq!(app.hosts().len(), 1);
        Ok(())
    }
}
