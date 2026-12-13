#![windows_subsystem = "windows"]
mod actions;
mod capture;
mod codec;
mod dashboard;
mod desktop;
mod jobs;
mod metrics;
mod node;
mod pool;
mod programs;
#[cfg(test)]
mod tests;
mod tree;
mod view;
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
    Poll(Peer, Option<Stats>),
    Done(Peer, Reply),
    Desktop(desktop::Update),
    Batch(String),
}
type Message = anyhow::Result<Event>;
struct App {
    desk: desktop::Desktop,
    interfaces: Vec<(std::net::Ipv4Addr, u8)>,
    bind: usize,
    port: String,
    profile: String,
    node: Option<Arc<Node>>,
    rx: mpsc::Receiver<Message>,
    tx: mpsc::Sender<Message>,
    last: Instant,
    local: History,
    remotes: Vec<Remote>,
    selected: usize,
    tab: usize,
    addr: String,
    secret: String,
    discovery_port: String,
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
}
impl App {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            desk: Default::default(),
            interfaces: interfaces(),
            bind: 0,
            port: "45331".into(),
            profile: "default".into(),
            node: None,
            rx,
            tx,
            last: Instant::now(),
            local: History::new(),
            remotes: vec![],
            selected: 0,
            tab: 0,
            addr: "127.0.0.1:45332".into(),
            secret: String::new(),
            discovery_port: "45331".into(),
            status: "Выберите интерфейс и запустите узел".into(),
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
        }
    }
    fn background(&mut self, work: impl FnOnce(Arc<Node>) -> Message + Send + 'static) {
        let tx = self.tx.clone();
        let n = self.node.clone().unwrap();
        self.busy = true;
        self.status = "Выполняется · проверьте запросы на втором устройстве".into();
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
                        append(&mut r.history, s);
                    }
                }
                continue;
            }
            self.busy = false;
            self.status = "Готово".into();
            match event {
                Err(e) => self.status = format!("Ошибка · {e:#}"),
                Ok(Event::Pair(peer, access)) => {
                    self.remotes.retain(|r| r.peer.key != peer.key);
                    self.remotes.push(Remote {
                        peer,
                        history: History::new(),
                        online: false,
                        polling: false,
                        worker: access == "Full",
                        access,
                    });
                    self.selected = self.remotes.len() - 1;
                    self.clear_selection();
                    self.secret.clear();
                    self.status = format!("Подключено {}", peer.addr);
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
            for r in &mut self.remotes {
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
    fn start(&mut self, ui: &mut Ui) {
        ui.add_space(35.);
        ui.heading("Запуск узла");
        ui.label("Закрытие окна завершит сеанс и сбросит доверие.");
        ui.add_space(12.);
        for (i, (ip, prefix)) in self.interfaces.iter().enumerate() {
            ui.radio_value(
                &mut self.bind,
                i,
                format!(
                    "{ip}/{prefix}   {}",
                    if i == 0 {
                        "только этот ПК"
                    } else {
                        "локальная сеть"
                    }
                ),
            );
        }
        field(ui, "Порт TCP и UDP", &mut self.port);
        field(ui, "Имя профиля", &mut self.profile);
        ui.label("Для LAN и предоставления полного доступа запустите EXE от имени администратора. Не открывайте порт в интернет.");
        if ui.button("Запустить узел").clicked() {
            let result = (|| -> anyhow::Result<Arc<Node>> {
                anyhow::ensure!(
                    !self.profile.is_empty()
                        && self
                            .profile
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
                    "Профиль: латиница, цифры, - или _"
                );
                let profile = std::env::current_exe()?
                    .with_file_name("profiles-plus")
                    .join(&self.profile);
                Node::start(
                    Addr::new(self.interfaces[self.bind].0, self.port.parse()?),
                    &profile,
                )
            })();
            match result {
                Ok(n) => {
                    self.status = "Узел запущен".into();
                    self.node = Some(n)
                }
                Err(e) => self.status = e.to_string(),
            }
        }
    }
    fn links(&mut self, ui: &mut Ui, n: &Node) {
        ui.heading("Сопряжение");
        ui.label("Передайте код этого сеанса владельцу второго устройства по доверенному каналу.");
        let my = code(&n.id.key());
        ui.horizontal(|ui| {
            ui.monospace(&my);
            if ui.button("Копировать код").clicked() {
                ui.ctx().copy_text(my);
            }
        });
        ui.separator();
        field(ui, "Код второго ПК", &mut self.secret);
        field(ui, "IPv4 и порт", &mut self.addr);
        field(ui, "Порт поиска", &mut self.discovery_port);
        ui.horizontal(|ui| {
            for (find, label) in [
                (false, "Добавить по адресу"),
                (true, "Найти по коду и добавить"),
            ] {
                if ui
                    .add_enabled(!self.busy, egui::Button::new(label))
                    .clicked()
                {
                    let (addr, secret, port) = (
                        self.addr.clone(),
                        self.secret.clone(),
                        self.discovery_port.clone(),
                    );
                    self.background(move |n| {
                        let key = decode(&secret)?;
                        anyhow::ensure!(key != n.id.key(), "Собственный код");
                        let addr = if find {
                            n.id.discover(key, port.parse()?)?
                        } else {
                            addr.trim().parse()?
                        };
                        let p = Peer { addr, key };
                        let Reply::Ok(a) = n.call(p, Request::Pair, "")? else {
                            anyhow::bail!("Отказ")
                        };
                        Ok(Event::Pair(p, a))
                    });
                }
            }
        });
        ui.label("На принимающем ПК сверьте код инициатора. Для обратного управления повторите в другую сторону.");
        ui.separator();
        ui.heading("Входящие разрешения");
        let grants = n.grants.lock().unwrap().clone();
        if grants.is_empty() {
            ui.label("Нет разрешений");
        }
        for (key, (access, ip)) in grants {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("{ip} · {access:?}"));
                ui.monospace(code(&key));
                if ui.button("Отозвать").clicked() {
                    n.revoke(key);
                }
            });
        }
        ui.separator();
        ui.heading("Исходящие подключения");
        let mut forget = None;
        for (i, r) in self.remotes.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.label(format!(
                    "{} · {} · {}",
                    r.peer.addr,
                    r.access,
                    if r.online {
                        "на связи"
                    } else {
                        "нет связи"
                    }
                ));
                if ui
                    .add_enabled(!self.busy, egui::Button::new("Отключить"))
                    .clicked()
                {
                    forget = Some(i);
                }
            });
        }
        if let Some(i) = forget {
            self.remotes.remove(i);
            self.selected = 0;
            self.clear_selection();
        }
    }

    fn browser(&mut self, ui: &mut Ui, p: Peer) {
        field(ui, "На узле", &mut self.remote_path);
        field(ui, "На этом ПК", &mut self.local_path);
        ui.small("Для копирования укажите два полных пути, включая имя файла. Назначение должно быть новым.");
        ui.horizontal_wrapped(|ui| {
            if ui.button("Диски").clicked() {
                self.remote_path.clear();
                self.request(p, Request::List(String::new()));
            }
            if ui.button("Вверх").clicked() {
                self.remote_path = Path::new(&self.remote_path)
                    .parent()
                    .map(|v| v.display().to_string())
                    .unwrap_or_default();
                self.request(p, Request::List(self.remote_path.clone()));
            }
            if ui.button("Открыть папку").clicked() {
                self.request(p, Request::List(self.remote_path.clone()));
            }
            if ui.button("Скачать").clicked() {
                self.request(p, Request::Read(self.remote_path.clone()));
            }
            if ui.button("Отправить").clicked() {
                match checked(&self.local_path).and_then(|p| Ok(p.metadata()?.len())) {
                    Ok(n) => self.request(p, Request::Write(self.remote_path.clone(), n)),
                    Err(e) => self.status = e.to_string(),
                }
            }
            for (upload, label) in [(false, "Скачать папку"), (true, "Отправить папку")]
            {
                if ui.button(label).clicked() {
                    let (local, remote) = (self.local_path.clone(), self.remote_path.clone());
                    self.background(move |n| {
                        Ok(Event::Done(p, tree::copy(&n, p, local, remote, upload)?))
                    });
                }
            }
            if ui.button("Удалить…").clicked() {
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
        field(ui, "Путь к EXE", &mut self.exe);
        ui.label("Аргументы · по одному в строке");
        ui.text_edit_multiline(&mut self.args);
        ui.horizontal(|ui| {
            if ui.button("Запустить…").clicked() {
                self.pending = Some((
                    p,
                    Request::Run(
                        self.exe.clone(),
                        self.args.lines().map(String::from).collect(),
                    ),
                ));
            }
            if ui.button("Обновить список").clicked() {
                self.request(p, Request::Processes);
            }
        });
        field(ui, "Фильтр", &mut self.filter);
        for row in &self.procs {
            if row.2.to_lowercase().contains(&self.filter.to_lowercase()) {
                ui.horizontal(|ui| {
                    if ui.small_button("Остановить…").clicked() {
                        self.pending = Some((p, Request::Stop(row.clone())));
                    }
                    ui.monospace(format!("{:>7}   {}", row.0, row.2));
                });
            }
        }
    }
    fn tasks(&mut self, ui: &mut Ui) {
        ui.collapsing("Внешняя команда на этом исполнителе",|ui|{
            ui.label("Полный путь к доверенному EXE и по одному аргументу в строке. Последним аргументом будет временный input.bin. Подтверждение каждого файла, таймаут 60 с.");
            field(ui,"EXE",&mut self.tool);
            ui.text_edit_multiline(&mut self.tool_args);
            let n=self.node.as_ref().unwrap();
            let mut tool=n.tool.lock().unwrap();
            if ui.button("Назначить на сеанс").clicked(){*tool=Some((self.tool.clone(),self.tool_args.lines().map(String::from).collect()));}
            if ui.button("Сбросить").clicked(){*tool=None;}
            if let Some(t)=tool.as_ref(){ui.monospace(format!("{t:?}"));}
        });
        ui.heading("Исполнители");
        for r in &mut self.remotes {
            ui.checkbox(&mut r.worker, format!("{} · {}", r.peer.addr, r.access));
        }
        ui.label(
            "Локальные файлы · полный путь в каждой строке. Содержимое передаётся выбранным узлам.",
        );
        ui.add(
            egui::TextEdit::multiline(&mut self.files)
                .desired_width(f32::INFINITY)
                .desired_rows(6),
        );
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.job, Job::Sha256, "SHA-256");
            ui.radio_value(&mut self.job, Job::Sha512, "SHA-512");
            ui.radio_value(&mut self.job, Job::Stress, "SHA-256 + 100 000 раундов");
        });
        ui.radio_value(
            &mut self.job,
            Job::External,
            "Внешняя команда исполнителя · вернуть код выхода",
        );
        ui.horizontal(|ui| {
            for (baseline, label) in [
                (false, "Выполнить"),
                (true, "Сравнить с локальным запуском"),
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
fn incoming(ui: &mut Ui, n: &Node) {
    let mut queue = n.prompts.lock().unwrap();
    queue.retain(|q| q.since.elapsed().as_secs() < 75);
    if let Some(q) = queue.front() {
        ui.colored_label(
            Color32::YELLOW,
            format!("Входящий запрос от {} · сверьте код инициатора", q.source),
        );
        ui.monospace(code(&q.key));
        egui::ScrollArea::vertical()
            .max_height(130.)
            .show(ui, |ui| {
                ui.monospace(&q.request);
            });
        let mut decision = None;
        ui.horizontal_wrapped(|ui| {
            if ui.button("Отклонить").clicked() {
                decision = Some(None);
            }
            if q.pairing {
                if ui.button("Только мониторинг").clicked() {
                    decision = Some(Some(Access::Monitor));
                }
                if ui
                    .add_enabled(
                        admin(),
                        egui::Button::new("Полный доступ к файлам и процессам"),
                    )
                    .clicked()
                {
                    decision = Some(Some(Access::Full));
                }
            } else if ui.button("Разрешить один раз").clicked() {
                decision = Some(Some(Access::Full));
            }
        });
        if q.pairing {
            ui.label("Полный доступ разрешает чтение всех доступных файлов. Запись, удаление и управление процессами требуют подтверждения.");
        }
        if let Some(a) = decision {
            let _ = queue.pop_front().unwrap().answer.send(a);
        }
    }
}
impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.render(ctx);
    }
}
impl App {
    fn render(&mut self, ctx: &egui::Context) {
        ctx.request_repaint_after(Duration::from_millis(200));
        self.tick();
        let node = self.node.clone();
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
                if let Some(n) = &node {
                    ui.colored_label(Color32::LIGHT_GREEN, format!("●  {}", n.id.addr));
                    ui.label(if admin() {
                        "Администратор"
                    } else {
                        "Пользователь"
                    });
                    ui.label(format!(
                        "Входящих разрешений  {}",
                        n.grants.lock().unwrap().len()
                    ));
                    if ui
                        .add_enabled(
                            !self.busy && self.pending.is_none(),
                            egui::Button::new("Рабочий стол"),
                        )
                        .clicked()
                    {
                        self.enter_desktop(ctx);
                    }
                    if ui.button("Завершить сеанс").clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            });
            if let Some(n) = &node {
                incoming(ui, n);
            }
            ui.add_space(6.);
        });
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.add_space(4.);
            ui.label(&self.status);
            ui.add_space(4.);
        });
        if node.is_some() {
            egui::SidePanel::left("nav")
                .resizable(false)
                .exact_width(155.)
                .show(ctx, |ui| {
                    ui.add_space(14.);
                    for (i, name) in [
                        "Устройства",
                        "Мониторинг",
                        "Файлы",
                        "Процессы",
                        "Вычисления",
                        "Журнал",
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
            self.start(ui);
            return;
        };
        if let Some((p, r)) = self.pending.clone() {
            ui.heading(format!("Подтверждение · {}", p.addr));
            ui.monospace(format!("{r:?}"));
            ui.horizontal(|ui| {
                if ui.button("Отмена").clicked() {
                    self.pending = None;
                }
                if ui.button("Подтвердить").clicked() {
                    self.pending = None;
                    self.request(p, r);
                }
            });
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
                ui.small(
                    "Сумма показаний. Несколько узлов на одном ПК учитывают одно железо повторно.",
                );
                ui.separator();
                ui.push_id("local", |ui| {
                    ui.heading("Этот ПК");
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
                            ui.label("Нет свежих данных");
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
                    ui.label("Сначала добавьте устройство с полным доступом.");
                }
            }
            4 => self.tasks(ui),
            _ => {
                ui.heading("Журнал · время Unix");
                for line in n.events.lock().unwrap().iter() {
                    ui.monospace(line);
                }
            }
        }
    }
}
fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1080., 740.])
            .with_min_inner_size([840., 540.]),
        ..Default::default()
    };
    eframe::run_native(
        "OnePC Plus",
        options,
        Box::new(|cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            cc.egui_ctx.set_zoom_factor(1.1);
            Ok(Box::new(App::new()))
        }),
    )
}
