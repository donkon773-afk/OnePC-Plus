#![windows_subsystem = "windows"]
mod actions;
mod agent;
mod approval;
// Модули этапа 6 (голос/вложения) пока не подключены к GUI — GUI делает отдельная часть.
#[allow(dead_code)]
mod attach;
mod audit;
mod capture;
mod cas;
mod cas_net;
#[cfg(test)]
mod copy_tests;
mod cluster;
mod cluster_tools;
mod cluster_ui;
mod codec;
mod dashboard;
mod desktop;
mod discovery;
mod easy;
mod i18n;
mod prefs;
mod settings;
mod integration;
mod integration_http;
mod jobs;
mod lan;
mod metrics;
mod node;
mod pool;
mod profile;
#[cfg(test)]
mod profile_tests;
mod programs;
mod release;
mod restart;
// Клиент брокера прав не подключён: программы запускает сам узел, после вопроса владельцу.
#[allow(dead_code)]
mod service;
#[cfg(test)]
mod service_model;
#[cfg(test)]
mod stage6_tests;
#[cfg(test)]
mod stage7_tests;
mod store;
#[cfg(test)]
mod tests;
mod tree;
mod unified;
mod update;
mod update_v2;
mod video;
mod view;
#[allow(dead_code)]
mod voice;
mod wgc;
mod wire;

use actions::*;
use dashboard::*;
use eframe::egui::{self, Color32, Ui};
use metrics::*;
use node::*;
use std::{
    path::Path,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};
use wire::*;

struct Remote {
    peer: Peer,
    history: History,
    online: bool,
    polling: bool,
    worker: bool,
    access: String,
}
enum Event {
    Pair(Peer, String),
    Found,
    Poll(Peer, Option<Stats>),
    Done(Peer, Reply),
    Desktop(desktop::Update),
    Batch(String),
}
type Message = anyhow::Result<Event>;
struct App {
    mode_ui: unified::Panel,
    ai_ui: agent::ui::ProfilesPanel,
    agent_win: agent::window::AgentWindow,
    first_frame: bool,
    desk: desktop::Desktop,
    interfaces: Vec<(std::net::Ipv4Addr, u8)>,
    bind: usize,
    port: String,
    profile: String,
    node: Option<Arc<Node>>,
    restart: Option<(std::sync::Weak<Node>, Instant)>,
    rx: mpsc::Receiver<Message>,
    tx: mpsc::Sender<Message>,
    last: Instant,
    local: History,
    remotes: Vec<Remote>,
    selected: usize,
    tab: usize,
    addr: String,
    waiting: Option<Peer>,
    confirm: Option<(Peer, String)>,
    status: String,
    remote_path: String,
    local_path: String,
    entries: Vec<(String, bool)>,
    procs: Vec<Process>,
    filter: String,
    exe: String,
    args: String,
    pending: Option<(Peer, Request)>,
    files: String,
    job: Job,
    tool: String,
    tool_args: String,
    output: String,
    busy: bool,
    settings_status: String,
    cluster_ui: cluster_ui::Panel,
}
impl App {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            mode_ui: Default::default(),
            ai_ui: Default::default(),
            agent_win: Default::default(),
            first_frame: true,
            desk: Default::default(),
            interfaces: interfaces(),
            bind: 0,
            port: crate::prefs::get().port.to_string(),
            profile: "default".into(),
            node: None,
            restart: None,
            rx,
            tx,
            last: Instant::now(),
            local: History::new(),
            remotes: vec![],
            selected: 0,
            tab: 0,
            addr: String::new(),
            waiting: None,
            confirm: None,
            status: crate::i18n::tr("Запуск узла").into(),
            remote_path: String::new(),
            local_path: String::new(),
            entries: vec![],
            procs: vec![],
            filter: String::new(),
            exe: String::new(),
            args: String::new(),
            pending: None,
            files: String::new(),
            job: Job::Sha256,
            tool: String::new(),
            tool_args: String::new(),
            output: String::new(),
            busy: false,
            settings_status: String::new(),
            cluster_ui: Default::default(),
        }
    }
    fn background(&mut self, work: impl FnOnce(Arc<Node>) -> Message + Send + 'static) {
        let tx = self.tx.clone();
        let n = self.node.clone().unwrap();
        self.busy = true;
        self.status =
            crate::i18n::tr("Выполняется · проверьте запросы на втором устройстве").into();
        thread::spawn(move || {
            let _ = tx.send(work(n));
        });
    }
    fn request(&mut self, p: Peer, r: Request) {
        let path = self.local_path.clone();
        self.background(move |n| Ok(Event::Done(p, n.call(p, r, &path)?)));
    }
    fn tick(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            if let Ok(Event::Poll(p, data)) = event {
                if let Some(r) = self.remotes.iter_mut().find(|r| r.peer == p) {
                    r.polling = false;
                    r.online = data.is_some();
                    if let Some(s) = data {
                        if let Some(n) = &self.node {
                            n.peer_stats.lock().unwrap().insert(p.key, s.clone());
                        }
                        append(&mut r.history, s);
                    }
                }
                continue;
            }
            self.waiting = None;
            self.busy = false;
            self.status = crate::i18n::tr("Готово").into();
            match event {
                Err(e) => self.status = crate::i18n::trs(format!("Ошибка · {e:#}")),
                Ok(Event::Pair(peer, access)) => {
                    if !self
                        .node
                        .as_ref()
                        .is_some_and(|n| n.known().1.iter().any(|d| d.peer.key == peer.key))
                    {
                        continue;
                    }
                    self.remotes.retain(|r| r.peer.key != peer.key);
                    self.remotes.push(Remote {
                        peer,
                        history: History::new(),
                        online: false,
                        polling: false,
                        worker: matches!(access.as_str(), "Full" | "Control"),
                        access,
                    });
                    self.selected = self.remotes.len() - 1;
                    self.clear_selection();

                    self.status = crate::i18n::trs(format!("Подключено {}", peer.addr));
                }
                Ok(Event::Done(p, v))
                    if self.remotes.get(self.selected).is_some_and(|r| r.peer == p) =>
                {
                    match v {
                        Reply::Entries(rows) => self.entries = rows,
                        Reply::Processes(rows) => self.procs = rows,
                        Reply::Ok(msg) => self.status = msg,
                        _ => {}
                    }
                }
                Ok(Event::Desktop(v)) => self.desk.apply(v, &mut self.status),
                Ok(Event::Batch(report)) => self.output = report,
                _ => {}
            }
        }
        if let Some(n) = &self.node
            && self.last.elapsed() >= Duration::from_secs(1)
        {
            self.last = Instant::now();
            append(&mut self.local, n.stats.lock().unwrap().clone());
            let seen = n.devices();
            for r in &mut self.remotes {
                if !r.online
                    && !r.polling
                    && let Some(d) = seen.iter().find(|d| d.peer.key == r.peer.key)
                {
                    r.peer = d.peer;
                }

                if r.polling {
                    continue;
                }
                r.polling = true;
                let p = r.peer;
                let n = n.clone();
                let tx = self.tx.clone();
                thread::spawn(move || {
                    let data = match n.call(p, Request::Monitor, "") {
                        Ok(Reply::Stats(s)) => Some(s),
                        _ => None,
                    };
                    n.integration.update_remote_stats(p.key, data.clone());
                    if data.is_some() {
                        n.poll_peer_link_state(p);
                    }
                    let _ = tx.send(Ok(Event::Poll(p, data)));
                });
            }
        }
    }
    fn clear_selection(&mut self) {
        self.remote_path.clear();
        self.entries.clear();
        self.procs.clear();
        self.pending = None;
    }
    fn browser(&mut self, ui: &mut Ui, p: Peer) {
        field(ui, crate::i18n::tr("На узле"), &mut self.remote_path);
        field(ui, crate::i18n::tr("На этом ПК"), &mut self.local_path);
        ui.small(crate::i18n::tr("Для копирования укажите два полных пути, включая имя файла. Назначение должно быть новым."));
        ui.horizontal_wrapped(|ui| {
            if ui.button(crate::i18n::tr("Диски")).clicked() {
                self.remote_path.clear();
                self.request(p, Request::List(String::new()));
            }
            if ui.button(crate::i18n::tr("Вверх")).clicked() {
                self.remote_path = Path::new(&self.remote_path)
                    .parent()
                    .map(|v| v.display().to_string())
                    .unwrap_or_default();
                self.request(p, Request::List(self.remote_path.clone()));
            }
            if ui.button(crate::i18n::tr("Открыть папку")).clicked() {
                self.request(p, Request::List(self.remote_path.clone()));
            }
            if ui.button(crate::i18n::tr("Скачать")).clicked() {
                self.request(p, Request::Read(self.remote_path.clone()));
            }
            if ui.button(crate::i18n::tr("Отправить")).clicked() {
                match checked(&self.local_path).and_then(|p| Ok(p.metadata()?.len())) {
                    Ok(n) => self.request(p, Request::Write(self.remote_path.clone(), n)),
                    Err(e) => self.status = e.to_string(),
                }
            }
            if self
                .node
                .as_ref()
                .is_some_and(|n| n.mode.permit(p.key, &Request::Windows).is_some())
                && ui.button(crate::i18n::tr("Отправить в Inbox")).clicked()
            {
                let file = checked(&self.local_path).and_then(|path| {
                    anyhow::ensure!(path.is_file(), "Укажите локальный файл");
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    Ok(Request::Inbox(name, path.metadata()?.len()))
                });
                match file {
                    Ok(r) => self.request(p, r),
                    Err(e) => self.status = e.to_string(),
                }
            }
            for (upload, label) in [
                (false, crate::i18n::tr("Скачать папку")),
                (true, crate::i18n::tr("Отправить папку")),
            ] {
                if ui.button(label).clicked() {
                    let (local, remote) = (self.local_path.clone(), self.remote_path.clone());
                    self.background(move |n| {
                        Ok(Event::Done(p, tree::copy(&n, p, local, remote, upload)?))
                    });
                }
            }
            if ui.button(crate::i18n::tr("Удалить…")).clicked() {
                self.pending = Some((p, Request::Delete(self.remote_path.clone())));
            }
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("ls")
            .max_height(420.)
            .show_rows(ui, 23., self.entries.len(), |ui, range| {
                for i in range {
                    let (name, dir) = self.entries[i].clone();
                    if ui
                        .selectable_label(
                            self.remote_path == name,
                            format!("{}  {name}", if dir { "▸" } else { "·" }),
                        )
                        .clicked()
                    {
                        self.remote_path = name.clone();
                        if dir {
                            self.request(p, Request::List(name));
                        }
                    }
                }
            });
    }
    fn processes(&mut self, ui: &mut Ui, p: Peer) {
        field(ui, crate::i18n::tr("Путь к EXE"), &mut self.exe);
        ui.label(crate::i18n::tr("Аргументы · по одному в строке"));
        ui.text_edit_multiline(&mut self.args);
        ui.horizontal(|ui| {
            if ui.button(crate::i18n::tr("Запустить…")).clicked() {
                self.pending = Some((
                    p,
                    Request::Run(
                        self.exe.clone(),
                        self.args.lines().map(String::from).collect(),
                    ),
                ));
            }
            if ui.button(crate::i18n::tr("Обновить список")).clicked() {
                self.request(p, Request::Processes);
            }
        });
        field(ui, crate::i18n::tr("Фильтр"), &mut self.filter);
        for row in &self.procs {
            if row.2.to_lowercase().contains(&self.filter.to_lowercase()) {
                ui.horizontal(|ui| {
                    if ui.small_button(crate::i18n::tr("Остановить…")).clicked() {
                        self.pending = Some((p, Request::Stop(row.clone())));
                    }
                    ui.monospace(format!("{:>7}   {}", row.0, row.2));
                });
            }
        }
    }
    fn tasks(&mut self, ui: &mut Ui) {
        ui.collapsing(crate::i18n::tr("Внешняя команда на этом исполнителе"),|ui|{
            ui.label(crate::i18n::tr("Полный путь к доверенному EXE и по одному аргументу в строке. Последним аргументом будет временный input.bin. Подтверждение каждого файла, таймаут 60 с."));
            field(ui,"EXE",&mut self.tool);
            ui.text_edit_multiline(&mut self.tool_args);
            let n=self.node.as_ref().unwrap();
            let mut tool=n.tool.lock().unwrap();
            if ui.button(crate::i18n::tr("Назначить на сеанс")).clicked(){*tool=Some((self.tool.clone(),self.tool_args.lines().map(String::from).collect()));}
            if ui.button(crate::i18n::tr("Сбросить")).clicked(){*tool=None;}
            if let Some(t)=tool.as_ref(){ui.monospace(format!("{t:?}"));}
        });
        ui.heading(crate::i18n::tr("Исполнители"));
        for r in &mut self.remotes {
            ui.checkbox(&mut r.worker, format!("{} · {}", r.peer.addr, r.access));
        }
        ui.label(crate::i18n::tr(
            "Локальные файлы · полный путь в каждой строке. Содержимое передаётся выбранным узлам.",
        ));
        ui.add(
            egui::TextEdit::multiline(&mut self.files)
                .desired_width(f32::INFINITY)
                .desired_rows(6),
        );
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.job, Job::Sha256, "SHA-256");
            ui.radio_value(&mut self.job, Job::Sha512, "SHA-512");
            ui.radio_value(
                &mut self.job,
                Job::Stress,
                crate::i18n::tr("SHA-256 + 100 000 раундов"),
            );
        });
        ui.radio_value(
            &mut self.job,
            Job::External,
            crate::i18n::tr("Внешняя команда исполнителя · вернуть код выхода"),
        );
        ui.horizontal(|ui| {
            for (baseline, label) in [
                (false, crate::i18n::tr("Выполнить")),
                (true, crate::i18n::tr("Сравнить с локальным запуском")),
            ] {
                if ui
                    .add_enabled(
                        !self.busy && (!baseline || self.job != Job::External),
                        egui::Button::new(label),
                    )
                    .clicked()
                {
                    let peers = self
                        .remotes
                        .iter()
                        .filter(|r| r.worker)
                        .map(|r| r.peer)
                        .collect();
                    let files = self
                        .files
                        .lines()
                        .filter(|l| !l.is_empty())
                        .map(|s| s.trim_matches('"').to_owned())
                        .collect();
                    let job = self.job;
                    self.output.clear();
                    self.background(move |n| {
                        Ok(Event::Batch(jobs::batch(n, peers, job, files, baseline)?))
                    });
                }
            }
        });
        ui.monospace(&self.output);
    }
}
fn field(ui: &mut Ui, label: &str, value: &mut String) {
    ui.horizontal(|ui| {
        ui.add_sized([130., 24.], egui::Label::new(label));
        ui.add(egui::TextEdit::singleline(value).desired_width(480.));
    });
}
fn append(h: &mut History, s: Stats) {
    h.push_back(s);
    if h.len() > 60 {
        h.pop_front();
    }
}
/// Сколько запрос виден, прежде чем его можно разрешить: он мог появиться под курсором на месте
/// другого, снятого отправителем, и владелец его ещё не прочёл.
const READING: f64 = 0.7;
/// Показан ли этот запрос достаточно долго. Отсчёт начинается заново с каждым новым запросом.
fn readable(ctx: &egui::Context, q: &Prompt) -> bool {
    let now = ctx.input(|i| i.time);
    let shown = ctx.data_mut(|d| {
        let first = d.get_temp_mut_or_insert_with(egui::Id::new("incoming-shown"), || {
            (q.key, q.since, now)
        });
        if (first.0, first.1) != (q.key, q.since) {
            *first = (q.key, q.since, now);
        }
        now - first.2
    });
    if shown < READING {
        ctx.request_repaint_after(Duration::from_secs_f64(READING - shown));
    }
    shown >= READING
}
fn incoming(ui: &mut Ui, n: &Node) {
    let mut queue = n.prompts.lock().unwrap();
    queue.retain(|q| q.since.elapsed().as_secs() < 75);
    if let Some(q) = queue.front() {
        let ready = readable(ui.ctx(), q);
        if q.since.elapsed() < Duration::from_millis(300) {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                    egui::UserAttentionType::Critical,
                ));
        }
        let mut decision = None;
        egui::Modal::new(egui::Id::new(("incoming",q.key,q.since))).show(ui.ctx(),|ui|{
        ui.set_max_width(530.);
        ui.heading(if q.pairing {crate::i18n::tr("Запрос подключения")} else {crate::i18n::tr("Запрос действия")});
        ui.label(crate::i18n::trs(format!("От {} · ждёт подтверждения",q.source)));
        egui::ScrollArea::vertical()
            .max_height(240.)
            .show(ui, |ui| {
                ui.monospace(&q.request);
            });

        ui.horizontal_wrapped(|ui| {
            if ui.button(crate::i18n::tr("Отклонить")).clicked() {
                decision = Some(None);
            }
            if q.pairing {
                if ui
                    .add_enabled(
                        ready,
                        egui::Button::new(crate::i18n::tr("Разрешить · мониторинг")),
                    )
                    .clicked()
                {
                    decision = Some(Some(Access::Monitor));
                }
                if ui
                    .add_enabled(
                        ready && admin(),
                        egui::Button::new(crate::i18n::tr("Разрешить · полный")),
                    )
                    .clicked()
                {
                    decision = Some(Some(Access::Full));
                }
                if ui.add_enabled(ready && admin(),egui::Button::new(crate::i18n::tr("Разрешить · полный + управление окнами"))).clicked(){
                    decision=Some(Some(Access::Control));
                }
            } else if ui
                .add_enabled(
                    ready,
                    egui::Button::new(crate::i18n::tr("Разрешить один раз")),
                )
                .clicked()
            {
                decision = Some(Some(Access::Full));
            }
        });
        if q.pairing {
            if !admin(){ui.label(crate::i18n::tr("Для выдачи полного доступа запустите принимающий узел от администратора."));}
            ui.label(crate::i18n::tr("Полный доступ разрешает чтение всех доступных файлов. Запись, удаление и управление процессами требуют подтверждения."));
        }
        });
        if let Some(a) = decision {
            let _ = queue.pop_front().unwrap().answer.send(a);
        }
    }
}
impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.desk.attach(frame);
        self.render(ctx);
    }
}
impl App {
    fn render(&mut self, ctx: &egui::Context) {
        ctx.request_repaint_after(Duration::from_millis(200));
        if let Some((old, since)) = &self.restart {
            // Let the previous UI frame and UDP receive timeout release their sockets.
            if since.elapsed() >= Duration::from_millis(350)
                && (old.strong_count() == 0 || since.elapsed().as_secs() >= 5)
            {
                self.restart = None;
                self.launch();
            }
        }
        self.tick();
        let node = self.node.clone();
        if self.first_frame {
            self.first_frame = false;
            if let Some(n) = &node {
                if let Err(e) = restart::ready(n) {
                    self.status = e.to_string();
                }
            } else if std::env::var_os("ONEPC_RESTART_TOKEN").is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
        }
        if let Some(n) = &node {
            n.poll_updates();
            if !self.busy
                && !self.desk.active
                && !self.desk.transferring()
                && !n.occupied()
                && let Some(pkg) = n.take_update()
            {
                restart::schedule(n, pkg);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
        }
        if self.desk.active
            && let Some(n) = &node
        {
            self.desktop(ctx, n);
            return;
        }
        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.add_space(7.);
            ui.horizontal_wrapped(|ui| {
                ui.heading("OnePC Plus");
                i18n::picker(ui);
                if let Some(n) = &node {
                    ui.colored_label(Color32::LIGHT_GREEN, format!("●  {}", n.id.current()));
                    ui.label(if admin() {
                        crate::i18n::tr("Администратор")
                    } else {
                        crate::i18n::tr("Пользователь")
                    });
                    ui.label(crate::i18n::trs(format!(
                        "Входящих разрешений  {}",
                        n.grants.lock().unwrap().len()
                    )));
                    if ui
                        .add_enabled(
                            !self.busy && self.pending.is_none(),
                            egui::Button::new(crate::i18n::tr("Рабочий стол")),
                        )
                        .clicked()
                    {
                        self.enter_desktop(ctx);
                    }
                    if ui.button(crate::i18n::tr("Завершить сеанс")).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            });
            if let Some(n) = &node {
                let self_workload = n.integration.active_workload(n.id.key());
                let managed = n.integration.managed_agent_running();
                if self_workload.is_some() || managed.is_some() {
                    ui.add_space(4.);
                    egui::Frame::group(ui.style())
                        .fill(Color32::from_rgb(78, 44, 12))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                if let Some(w) = &self_workload {
                                    let model = if w.model_label.is_empty() {
                                        crate::i18n::tr("нейросеть")
                                    } else {
                                        &w.model_label
                                    };
                                    let layers = if w.layers.is_empty() {
                                        String::new()
                                    } else {
                                        crate::i18n::trs(format!(" · слои {}", w.layers))
                                    };
                                    ui.colored_label(
                                        Color32::from_rgb(255, 200, 90),
                                        crate::i18n::trs(format!(
                                            "● BlackFox Link нагружает это устройство: {} · {model}{layers}",
                                            if w.engine.is_empty() { "Link" } else { &w.engine }
                                        )),
                                    );
                                }
                                if let Some((pid, _, port)) = managed {
                                    ui.colored_label(
                                        Color32::from_rgb(255, 220, 140),
                                        crate::i18n::trs(format!(
                                            "Агент BlackFox Link запущен через OnePC (PID {pid}, порт {port})"
                                        )),
                                    );
                                    if ui.button(crate::i18n::tr("Остановить агент Link")).clicked()
                                        && n.integration.stop_managed_agent()
                                    {
                                        let _ = n.audit(
                                            crate::i18n::tr("Агент BlackFox Link остановлен пользователем из панели OnePC"),
                                        );
                                        self.status = crate::i18n::tr("Агент BlackFox Link остановлен").into();
                                    }
                                }
                            });
                        });
                }
                if let Some(agent_label) = n.agent.active_summary() {
                    ui.add_space(4.);
                    egui::Frame::group(ui.style())
                        .fill(Color32::from_rgb(18, 62, 74))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.colored_label(
                                    Color32::from_rgb(130, 235, 255),
                                    crate::i18n::trs(if n.agent.only_cluster() {
                                        format!("● {agent_label} · горячая клавиша Ctrl+Alt+F8")
                                    } else {
                                        format!(
                                            "● Действует агент OnePC: {agent_label} · горячая клавиша Ctrl+Alt+F8"
                                        )
                                    }),
                                );
                                if ui.button(crate::i18n::tr("Стоп")).clicked() {
                                    n.agent.stop_all();
                                    let _ = n.audit(crate::i18n::tr("Агент остановлен пользователем с плашки OnePC"));
                                    self.status = crate::i18n::tr("Агент остановлен").into();
                                }
                            });
                        });
                }
                incoming(ui, n);
            }
            ui.add_space(6.);
        });
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.add_space(4.);
            // Пока другой ПК ждёт своего владельца, это важнее прежнего сообщения.
            let waiting = node.as_ref().and_then(|n| n.waiting_text());
            ui.label(waiting.as_deref().unwrap_or(&self.status));
            ui.add_space(4.);
        });
        if node.is_some() {
            egui::SidePanel::left("nav")
                .resizable(false)
                .exact_width(155.)
                .show(ctx, |ui| {
                    ui.add_space(14.);
                    for (i, name) in [
                        crate::i18n::tr("Устройства"),
                        crate::i18n::tr("Мониторинг"),
                        crate::i18n::tr("Файлы"),
                        crate::i18n::tr("Процессы"),
                        crate::i18n::tr("Вычисления"),
                        crate::i18n::tr("Нейросети"),
                        crate::i18n::tr("Журнал"),
                        crate::i18n::tr("Агент"),
                        crate::i18n::tr("Настройки"),
                        crate::i18n::tr("Кластер"),
                    ]
                    .iter()
                    .enumerate()
                    {
                        ui.selectable_value(&mut self.tab, i, *name);
                        ui.add_space(6.);
                    }
                });
        }
        egui::CentralPanel::default().show(ctx, |ui| self.panel(ui, node));
    }
    fn panel(&mut self, ui: &mut Ui, node: Option<Arc<Node>>) {
        ui.add_space(10.);
        let Some(n) = node else {
            if self.restart.is_some() {
                ui.spinner();
            } else {
                self.advanced(ui);
            }
            return;
        };
        if let Some((p, r)) = self.pending.clone() {
            ui.heading(crate::i18n::trs(format!("Подтверждение · {}", p.addr)));
            ui.monospace(format!("{r:?}"));
            ui.horizontal(|ui| {
                if ui.button(crate::i18n::tr("Отмена")).clicked() {
                    self.pending = None;
                }
                if ui.button(crate::i18n::tr("Подтвердить")).clicked() {
                    self.pending = None;
                    self.request(p, r);
                }
            });
            return;
        }
        if self.tab == 7 {
            // Окно агента ведёт собственную прокрутку журнала и поле ввода внизу.
            self.agent_win.render(ui, &n, Some(n.clone()));
            return;
        }
        if self.tab == 9 {
            let online: Vec<_> = self
                .remotes
                .iter()
                .filter(|r| r.online)
                .map(|r| r.peer.key)
                .collect();
            self.cluster_ui.render(ui, &n, &online);
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt(self.tab)
            .show(ui, |ui| self.content(ui, &n));
    }
    fn content(&mut self, ui: &mut Ui, n: &Node) {
        match self.tab {
            0 => self.links(ui, n),
            1 => {
                summary(
                    ui,
                    self.local
                        .back()
                        .into_iter()
                        .chain(
                            self.remotes
                                .iter()
                                .filter(|r| r.online)
                                .filter_map(|r| r.history.back()),
                        )
                        .cloned(),
                );
                ui.small(crate::i18n::tr(
                    "Сумма показаний. Несколько узлов на одном ПК учитывают одно железо повторно.",
                ));
                ui.separator();
                ui.push_id("local", |ui| {
                    ui.heading(crate::i18n::tr("Этот ПК"));
                    details(ui, &self.local);
                });
                for r in &self.remotes {
                    ui.separator();
                    ui.push_id(r.peer.addr, |ui| {
                        ui.heading(format!(
                            "{}  {}",
                            r.peer.addr,
                            r.history.back().map_or("", |s| &s.host)
                        ));
                        if r.online {
                            details(ui, &r.history);
                        } else {
                            ui.label(crate::i18n::tr("Нет свежих данных"));
                        }
                    });
                }
            }
            2 | 3 => {
                let old = self.selected;
                ui.horizontal_wrapped(|ui| {
                    for (i, r) in self.remotes.iter().enumerate() {
                        ui.selectable_value(&mut self.selected, i, r.peer.addr.to_string());
                    }
                });
                if self.selected != old {
                    self.clear_selection();
                }
                if let Some(p) = self.remotes.get(self.selected).map(|r| r.peer) {
                    ui.add_enabled_ui(!self.busy, |ui| {
                        if self.tab == 2 {
                            self.browser(ui, p);
                        } else {
                            self.processes(ui, p);
                        }
                    });
                } else {
                    ui.label(crate::i18n::tr(
                        "Сначала добавьте устройство с полным доступом.",
                    ));
                }
            }
            4 => self.tasks(ui),
            5 => self.ai_ui.render(ui, n),
            8 => settings::page(ui, n, &mut self.settings_status),
            _ => {
                ui.heading(crate::i18n::tr("Журнал · время Unix"));
                for line in n.events.lock().unwrap().iter() {
                    ui.monospace(line);
                }
            }
        }
    }
}
/// Иконка окна и панели задач (у EXE своя, из ресурсов — см. build.rs). Без неё eframe ставит значок egui.
fn window_icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../assets/onepc-plus-64.png"))
        .expect("assets/onepc-plus-64.png")
}
#[test]
fn window_icon_is_readable() {
    let icon = window_icon();
    assert_eq!((icon.width, icon.height), (64, 64));
}

fn main() -> eframe::Result {
    i18n::init();
    prefs::load();
    // `onepc-plus.exe mcp` — stdio-сервер MCP для приложений нейросетей, без окна.
    if std::env::args().nth(1).as_deref() == Some("mcp") {
        let code = match agent::mcp::serve_stdio() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("onepc-plus mcp: {e:#}");
                1
            }
        };
        std::process::exit(code);
    }
    release::cli();
    service::cli();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(window_icon())
            .with_drag_and_drop(false)
            .with_inner_size([1080., 740.])
            .with_min_inner_size([840., 540.]),
        ..Default::default()
    };
    eframe::run_native(
        "OnePC Plus",
        options,
        Box::new(|cc| {
            settings::add_symbols(&cc.egui_ctx);
            settings::apply_look(&cc.egui_ctx);
            let mut app = App::new();
            restart::restore(&mut app)?;
            app.launch();
            Ok(Box::new(app))
        }),
    )?;
    restart::finish().map_err(|e| eframe::Error::AppCreation(e.into()))
}
