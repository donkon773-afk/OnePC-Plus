use super::*;
use anyhow::{Context, Result, bail, ensure};
use capture::{Frame, Input, MAX, Window};
use std::sync::Mutex;

use capture::{Button, Options, micros};
#[derive(Default)]
pub struct Reader {
    pipe: Option<codec::Pipe>,
}
pub struct Sample {
    pub image: egui::ColorImage,
    pub meta: Frame,
    pub decode: u64,
    pub end: u64,
}
impl Reader {
    pub fn frame(&mut self, c: &mut Channel, hardware: bool) -> Result<Sample> {
        let (f, mut raw, decode) = loop {
            if let Some(p) = &mut self.pipe {
                if let Some(packet) = p.pop(true)? {
                    break packet;
                }
                if !p.ready() {
                    continue;
                }
            }
            #[derive(serde::Deserialize)]
            #[serde(untagged)]
            enum Update {
                Image(Frame),
                Status(Box<Reply>),
            }
            let f = match c.get::<Update>(4096)? {
                Update::Image(f) => f,
                Update::Status(r) => match *r {
                    Reply::Error(e) => bail!("{e}"),
                    _ => bail!("Передача завершена"),
                },
            };
            let (w, h, len) = (f.w, f.h, f.len);
            ensure!(
                (1..=4096).contains(&w)
                    && (1..=2160).contains(&h)
                    && (1..=MAX + 1024 * 1024).contains(&len)
            );
            let mut data = Vec::with_capacity(len);
            while data.len() < len {
                let b = c.recv()?;
                ensure!(!b.is_empty() && data.len() + b.len() <= len);
                data.extend(b)
            }
            if f.nvenc {
                ensure!(hardware);
                if !self.pipe.as_ref().is_some_and(|p| p.matches(&f)) {
                    drop(self.pipe.take());
                    self.pipe = Some(codec::Pipe::new(w, h, None)?)
                }
                // Complete the AU locally: FFmpeg's raw parser needs lookahead.
                // A delimiter plus Annex B trailing_zero_8bits avoids waiting one network frame.
                data.extend_from_slice(&[0, 0, 0, 1, 9, 0xf0]);
                data.extend_from_slice(&[0; 32]);
                self.pipe.as_mut().unwrap().push(f, data, false)?;
            } else {
                self.pipe = None;
                let t = Instant::now();
                let raw = miniz_oxide::inflate::decompress_to_vec_with_limit(&data, w * h * 4)
                    .map_err(|_| anyhow::anyhow!("Повреждён кадр"))?;
                break (f, raw, t.elapsed().as_micros() as u64);
            }
        };
        let end = micros();
        ensure!(raw.len() == f.w * f.h * 4);
        for p in raw.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
            p[3] = 255
        }
        Ok(Sample {
            image: egui::ColorImage::from_rgba_premultiplied([f.w, f.h], &raw),
            meta: f,
            decode,
            end,
        })
    }
}
#[derive(Default)]
struct State {
    list: Vec<Window>,
    latest: Option<egui::ColorImage>,
    status: String,
    busy: bool,
    events: Vec<Input>,
    stop: bool,
    mods: egui::Modifiers,
    active: bool,
    lags: std::collections::VecDeque<u64>,
    csv: Option<String>,
    end: u64,
    record: Option<Recording>,
}
#[derive(Default)]
pub struct Viewer {
    grabbed: Option<egui::Context>,
    peer: Option<Peer>,
    exe: String,
    options: Options,
    state: Arc<Mutex<State>>,
    texture: Option<egui::TextureHandle>,
}
enum Task {
    List,
    Start(String),
    Control(Window),
}
impl Viewer {
    pub fn typing(&self) -> bool {
        self.state.lock().unwrap().active
    }
    pub fn stop(&mut self) {
        self.ungrab();
        self.state.lock().unwrap().stop = true;
        self.state = Default::default();
        self.texture = None
    }
    fn ungrab(&mut self) {
        if let Some(ctx) = self.grabbed.take() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorGrab(egui::CursorGrab::None));
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(true));
        }
    }
    fn start(&mut self, n: Arc<Node>, p: Peer, task: Task, ctx: egui::Context) {
        self.stop();
        let mut options = self.options;
        options.hardware &= pool::binary("ffmpeg.exe").is_ok();
        let shared = self.state.clone();
        {
            let mut s = shared.lock().unwrap();
            s.busy = true;
            s.status = "Ожидание разрешения на другом ПК…".into();
        }
        thread::spawn(move || {
            let result = (|| -> Result<()> {
                let w = match task {
                    Task::List => {
                        let Reply::Windows(list) = n.call(p, Request::Windows, "")? else {
                            bail!("Нет списка")
                        };
                        shared.lock().unwrap().list = list;
                        return Ok(());
                    }
                    Task::Control(w) => w,
                    Task::Start(exe) => {
                        let Reply::Ok(pid) = n.call(p, Request::Run(exe, vec![]), "")? else {
                            bail!("Ошибка запуска")
                        };
                        let pid = pid.trim_start_matches("PID ").parse::<u32>()?;
                        thread::sleep(Duration::from_millis(1500));
                        ensure!(!shared.lock().unwrap().stop);
                        let Reply::Windows(list) = n.call(p, Request::Windows, "")? else {
                            bail!("Нет списка")
                        };
                        list.into_iter()
                            .find(|w| w.pid == pid)
                            .context("У PID пока нет доступного окна. Обновите список вручную.")?
                    }
                };
                ensure!(!shared.lock().unwrap().stop);
                n.audit(&format!("Управление · {} · PID {}", p.addr, w.pid))?;
                let mut c = n.id.connect(p.addr, p.key)?;
                c.put(&Request::Control(w, options))?;
                match c.get::<Reply>(4096)? {
                    Reply::Ready => (),
                    Reply::Error(e) => bail!("{e}"),
                    _ => bail!("Нет разрешения"),
                }
                c.read_timeout(5)?;
                let mut writer = c.opposite()?;
                let send = shared.clone();
                thread::spawn(move || {
                    let mut pulse = Instant::now() - Duration::from_secs(1);
                    loop {
                        let (mut events, stop) = {
                            let mut s = send.lock().unwrap();
                            (std::mem::take(&mut s.events), s.stop || !s.busy)
                        };
                        if stop {
                            let _ = writer.put(&(micros(), vec![Input::ReleaseAll]));
                            break;
                        }
                        if pulse.elapsed() >= Duration::from_millis(140) {
                            events.push(Input::Heartbeat);
                            pulse = Instant::now()
                        }
                        if !events.is_empty() && writer.put(&(micros(), events)).is_err() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(4))
                    }
                    writer.shutdown();
                });
                let start = Instant::now();
                let mut reader = Reader::default();
                let mut bytes = 0usize;
                let mut frames = 0usize;
                let mut history = std::collections::VecDeque::new();
                let local = p.addr.ip().is_loopback();
                let mut last_echo = 0;
                let mut half = 0;
                loop {
                    let sample = reader.frame(&mut c, options.hardware)?;
                    let f = sample.meta;
                    let end = sample.end;
                    let dec = sample.decode;
                    if f.echo != 0 && f.echo != last_echo {
                        half = end.saturating_sub(dec).saturating_sub(f.echo) / 2;
                        last_echo = f.echo
                    }
                    let net = if local {
                        end.saturating_sub(dec).saturating_sub(f.sent)
                    } else {
                        half
                    };
                    let total = if local {
                        end.saturating_sub(f.start)
                    } else {
                        f.sent
                            .saturating_sub(f.start)
                            .saturating_add(net)
                            .saturating_add(dec)
                    };
                    bytes += f.len;
                    frames += 1;
                    let t = start.elapsed().as_secs_f64();
                    let mut s = shared.lock().unwrap();
                    if s.stop {
                        break;
                    }
                    s.latest = Some(sample.image);
                    s.end = end;
                    history.push_back([f.capture, f.encode, net, dec, total]);
                    if history.len() > 240 {
                        history.pop_front();
                    }
                    if frames % 10 == 1 || !f.focus {
                        let stage = |i: usize| summary(history.iter().map(|row| row[i]));
                        s.status = format!(
                            "{} · {} · {:.1} кадр/с · {:.2} Мбит/с · пропущено {} {}\nмс p50/p95 · захват {} · кодер {} · сеть и очередь {} · декодер {} · до текстуры {} · до декодирования {} {}",
                            if f.wgc { "WGC" } else { "PrintWindow" },
                            if f.nvenc { "NVENC" } else { "DEFLATE" },
                            frames as f64 / t,
                            bytes as f64 * 8e-6 / t,
                            f.dropped,
                            if f.focus {
                                ""
                            } else {
                                "Окно не в фокусе на удалённом ПК"
                            },
                            stage(0),
                            stage(1),
                            stage(2),
                            stage(3),
                            summary(s.lags.iter().copied()),
                            stage(4),
                            if local { "" } else { "(оценка RTT/2)" }
                        );
                    }
                    // A superseded image never reached the texture. Leave that cell empty.
                    s.flush_frame(None)?;
                    if s.record.is_some() {
                        s.csv = Some(format!(
                            "{},{end},{},{},{},{},{},{},{},{},{net},{dec},{total},{}",
                            f.number,
                            f.w,
                            f.h,
                            f.wgc,
                            f.nvenc,
                            f.len,
                            f.dropped,
                            f.capture,
                            f.encode,
                            !local
                        ));
                    }
                    drop(s);
                    ctx.request_repaint()
                }
                Ok(())
            })();
            let mut s = shared.lock().unwrap();
            let _ = s.flush_frame(None);
            s.record = None;
            s.busy = false;
            s.active = false;
            s.latest = None;
            s.status = match result {
                Ok(()) => format!("Доступных окон · {}", s.list.len()),
                Err(e) => format!("Сеанс завершён · {e:#}"),
            };
        });
    }
    pub fn ui(&mut self, ui: &mut Ui, n: &Arc<Node>, peers: &[Peer]) {
        if !self.peer.is_some_and(|p| peers.contains(&p)) {
            self.stop();
            self.peer = peers.first().copied()
        }
        let Some(p) = self.peer else {
            ui.label("Нужен подключённый узел с полным доступом.");
            return;
        };
        let mut task = None;
        let mut state = self.state.lock().unwrap();
        if state.busy {
            ui.ctx().request_repaint_after(Duration::from_millis(200));
            if ui.button("Отключиться").clicked() {
                drop(state);
                self.stop();
                return;
            }
            if state.record.is_some() {
                ui.label("Идёт запись CSV в профиль…");
            } else if self.texture.is_some() && ui.button("Записать замер 30 с").clicked()
            {
                match Recording::new(n) {
                    Ok(v) => state.record = Some(v),
                    Err(e) => state.status = e.to_string(),
                }
            }
            if let Some(image) = state.latest.take() {
                if let Some(t) = &mut self.texture {
                    t.set(image, Default::default())
                } else {
                    self.texture = Some(ui.ctx().load_texture("window", image, Default::default()))
                }
                let lag = micros().saturating_sub(state.end);
                state.lags.push_back(lag);
                if state.lags.len() > 240 {
                    state.lags.pop_front();
                }
                if let Err(e) = state.flush_frame(Some(lag)) {
                    state.record = None;
                    state.status = e.to_string()
                }
            }
        } else {
            self.texture = None;
            ui.horizontal_wrapped(|ui| {
                for peer in peers {
                    ui.selectable_value(&mut self.peer, Some(*peer), peer.addr.to_string());
                }
                if ui.button("Получить список окон").clicked() {
                    task = Some(Task::List)
                }
            });
            if self.peer != Some(p) {
                drop(state);
                self.stop();
                return;
            }
            ui.checkbox(
                &mut self.options.hardware,
                "NVENC H.264 · нужен FFmpeg на обоих ПК",
            );
            ui.horizontal_wrapped(|ui| {
                for fps in [30, 60, 120, 144] {
                    ui.radio_value(&mut self.options.fps, fps, format!("{fps} кадр/с"));
                }
                ui.add(
                    egui::DragValue::new(&mut self.options.mbps)
                        .range(1..=120)
                        .suffix(" Мбит/с"),
                );
            });
            ui.checkbox(
                &mut self.options.print,
                "Принудительно PrintWindow (по умолчанию WGC с откатом)",
            );
            ui.checkbox(
                &mut self.options.full,
                "Полное управление · системные мышь и клавиатура (только в фокусе)",
            );
            if self.options.full {
                ui.checkbox(
                    &mut self.options.game,
                    "Игровой режим · выход F12. Античит может отклонить ввод.",
                );
            } else {
                self.options.game = false;
            }
            field(ui, "Путь к EXE на узле", &mut self.exe);
            if ui.button("Запустить там и показать здесь").clicked() {
                task = Some(Task::Start(self.exe.clone()))
            }
            ui.label(
                "Окно останется видимым на удалённом ПК. Владелец отдельно разрешает управление.",
            );
            for w in &state.list {
                if ui.button(format!("{} · PID {}", w.title, w.pid)).clicked() {
                    task = Some(Task::Control(w.clone()))
                }
            }
        }
        ui.label(&state.status);
        if let Some(t) = &self.texture {
            ui.label("Щёлкните по изображению для ввода · для выхода нажмите «Отключиться»");
            let size = t.size_vec2();
            let scale = (ui.available_width() / size.x)
                .min((ui.ctx().screen_rect().height() - 230.).max(120.) / size.y)
                .min(1.);
            let r = ui.add(egui::Image::new((t.id(), size * scale)).sense(egui::Sense::click()));
            if self.options.game {
                ui.label("F12 — освободить мышь");
            }
            ui.input(|i| state.inputs(&r, i, self.options.game));
        }
        let grab = self.options.game && state.active && state.busy;
        drop(state);
        if grab && self.grabbed.is_none() {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::CursorGrab(egui::CursorGrab::Locked));
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::CursorVisible(false));
            self.grabbed = Some(ui.ctx().clone());
        } else if !grab {
            self.ungrab();
        }
        if let Some(task) = task {
            self.start(n.clone(), p, task, ui.ctx().clone())
        }
    }
}
fn key_code(k: egui::Key) -> Option<u16> {
    use egui::Key::*;
    Some(match k {
        Backspace => 8,
        Tab => 9,
        Enter => 13,
        Escape => 27,
        Space => 32,
        PageUp => 33,
        PageDown => 34,
        End => 35,
        Home => 36,
        ArrowLeft => 37,
        ArrowUp => 38,
        ArrowRight => 39,
        ArrowDown => 40,
        Insert => 45,
        Delete => 46,
        k if (A..=Z).contains(&k) => 65 + k as u16 - A as u16,
        k if (Num0..=Num9).contains(&k) => 48 + k as u16 - Num0 as u16,
        k if (F1..=F12).contains(&k) => 112 + k as u16 - F1 as u16,
        _ => return None,
    })
}
fn key(vk: u16, down: bool) -> Input {
    Input::Key {
        vk,
        down,
        scan: 0,
        extended: matches!(vk, 33..=40 | 45 | 46),
    }
}
impl State {
    fn flush_frame(&mut self, lag: Option<u64>) -> Result<()> {
        use std::io::Write;
        if let (Some(rec), Some(row)) = (&mut self.record, self.csv.take()) {
            writeln!(
                rec.file,
                "{row},{}",
                lag.map(|v| v.to_string()).unwrap_or_default()
            )?;
            if rec.start.elapsed().as_secs() >= 30 {
                self.record = None;
            }
        }
        Ok(())
    }
    fn modifiers(&mut self, m: egui::Modifiers) {
        for (vk, old, new) in [
            (17, self.mods.ctrl, m.ctrl),
            (18, self.mods.alt, m.alt),
            (16, self.mods.shift, m.shift),
        ] {
            if old != new {
                self.events.push(key(vk, new))
            }
        }
        self.mods = m;
    }
    fn inputs(&mut self, r: &egui::Response, i: &egui::InputState, game: bool) {
        use egui::{Event::*, MouseWheelUnit::*, PointerButton as B};
        let point = |pos: egui::Pos2| {
            let d = (pos - r.rect.min) / r.rect.size() * 65535.;
            Input::MouseAbs {
                x: d.x as u16,
                y: d.y as u16,
            }
        };
        if !i.focused || game && i.key_pressed(egui::Key::F12) {
            self.unfocus();
            return;
        }
        for e in &i.raw.events {
            match e {
                MouseMoved(d) if game && self.active => {
                    self.events.push(Input::MouseRel {
                        dx: d.x.round() as i32,
                        dy: d.y.round() as i32,
                    });
                }
                PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } => {
                    if *pressed {
                        if !r.rect.contains(*pos) || !r.contains_pointer() {
                            self.unfocus();
                            continue;
                        }
                        if game && !self.active {
                            self.events.push(point(*pos));
                        }
                        self.active = true;
                    }
                    if self.active {
                        self.modifiers(*modifiers);
                        if !game {
                            self.events.push(point(*pos));
                        }
                        let btn = match button {
                            B::Primary => Button::L,
                            B::Secondary => Button::R,
                            B::Middle => Button::M,
                            B::Extra1 => Button::X1,
                            B::Extra2 => Button::X2,
                        };
                        self.events.push(Input::Button {
                            btn,
                            down: *pressed,
                        });
                    }
                }
                PointerMoved(pos)
                    if !game && (r.contains_pointer() || self.active && i.pointer.any_down()) =>
                {
                    self.events.push(point(*pos))
                }
                MouseWheel {
                    unit,
                    delta,
                    modifiers,
                } if r.contains_pointer() => {
                    if self.active {
                        self.modifiers(*modifiers);
                    }
                    let scale = match unit {
                        Point => 3.,
                        Line => 120.,
                        Page => 1200.,
                    };
                    self.events.push(Input::Wheel {
                        dx: (delta.x * scale).round() as i32,
                        dy: (delta.y * scale).round() as i32,
                    })
                }
                Key {
                    key: k,
                    physical_key,
                    pressed,
                    modifiers,
                    ..
                } if self.active => {
                    self.modifiers(*modifiers);
                    if let Some(vk) = key_code(physical_key.unwrap_or(*k))
                        && (game
                            || !*pressed
                            || modifiers.ctrl
                            || modifiers.alt
                            || !matches!(vk,32|48..=57|65..=90))
                    {
                        self.events.push(key(vk, *pressed))
                    }
                }
                Text(t)
                    if !game
                        && self.active
                        && t.len() <= 1024
                        && !i.modifiers.ctrl
                        && !i.modifiers.alt =>
                {
                    self.events.push(Input::Text(t.clone()))
                }
                _ => (),
            }
        }
        if self.active {
            self.modifiers(i.modifiers)
        }
        if self.events.len() > 60
            || serde_json::to_vec(&self.events).map_or(true, |v| v.len() > 7800)
        {
            self.events.clear();
            self.unfocus();
            self.events.push(Input::ReleaseAll)
        }
    }
    fn unfocus(&mut self) {
        if self.active || self.mods != Default::default() {
            self.events.push(Input::ReleaseAll)
        }
        self.mods = Default::default();
        self.active = false;
    }
}
fn summary(values: impl Iterator<Item = u64>) -> String {
    let mut v: Vec<_> = values.collect();
    v.sort_unstable();
    if v.is_empty() {
        return "—".into();
    }
    format!(
        "{:.1}/{:.1}",
        v[v.len() / 2] as f64 / 1000.,
        v[v.len() * 95 / 100] as f64 / 1000.
    )
}
struct Recording {
    file: std::fs::File,
    start: Instant,
}
impl Recording {
    fn new(n: &Node) -> Result<Self> {
        use std::io::Write;
        let mut file =
            std::fs::File::create_new(n.profile.join(format!("stream-{}.csv", micros())))?;
        writeln!(
            file,
            "frame,time_us,w,h,wgc,nvenc,bytes,dropped,capture_us,encode_us,network_queue_us,decode_us,total_us,estimated,texture_lag_us"
        )?;
        Ok(Self {
            file,
            start: Instant::now(),
        })
    }
}

#[test]
fn raw_keys() {
    use egui::{Event, Key};
    let ctx = egui::Context::default();
    let mut state = State {
        active: true,
        ..Default::default()
    };
    let mut input = egui::RawInput::default();
    for k in [Key::Tab, Key::ArrowUp, Key::A] {
        input.events.push(Event::Key {
            key: k,
            physical_key: Some(k),
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        });
    }
    input.events.push(Event::Text("ф".into()));
    let _ = ctx.run(input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let r = ui.button("viewer");
            ui.input(|i| state.inputs(&r, i, false));
        });
    });
    assert_eq!(
        state.events,
        [key(9, true), key(38, true), Input::Text("ф".into())]
    );
}
