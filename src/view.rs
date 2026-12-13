use super::*;
use anyhow::{Context, Result, bail, ensure};
use capture::{Frame, Input, MAX, Window};
use std::sync::Mutex;

pub fn frame(
    c: &mut Channel,
    events: Vec<Input>,
    hardware: bool,
) -> Result<(egui::ColorImage, usize, bool)> {
    c.put(&Some((hardware, events)))?;
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Update {
        Image(Frame),
        Status(Box<Reply>),
    }
    let Frame(w, h, len, nvenc) = match c.get::<Update>(4096)? {
        Update::Image(f) => f,
        Update::Status(reply) => match *reply {
            Reply::Error(e) => bail!("{e}"),
            _ => bail!("Передача завершена"),
        },
    };
    ensure!((1..=4096).contains(&w) && (1..=2160).contains(&h) && len <= MAX + 1024 * 1024);
    let mut data = Vec::with_capacity(len);
    while data.len() < len {
        let b = c.recv()?;
        ensure!(!b.is_empty() && data.len() + b.len() <= len);
        data.extend(b);
    }
    let mut raw = if nvenc {
        ensure!(hardware);
        codec::convert(data, w, h, false)?
    } else {
        miniz_oxide::inflate::decompress_to_vec_with_limit(&data, w * h * 4)
            .map_err(|_| anyhow::anyhow!("Повреждён кадр"))?
    };
    ensure!(raw.len() == w * h * 4);
    for p in raw.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
        p[3] = 255
    }
    Ok((
        egui::ColorImage::from_rgba_unmultiplied([w, h], &raw),
        len,
        nvenc,
    ))
}
#[derive(Default)]
struct State {
    list: Vec<Window>,
    latest: Option<egui::ColorImage>,
    status: String,
    busy: bool,
    events: Vec<Input>,
    stop: bool,
}
#[derive(Default)]
pub struct Viewer {
    peer: Option<Peer>,
    exe: String,
    hardware: bool,
    state: Arc<Mutex<State>>,
    texture: Option<egui::TextureHandle>,
}
enum Task {
    List,
    Start(String),
    Control(Window),
}
impl Viewer {
    pub fn stop(&mut self) {
        self.state.lock().unwrap().stop = true;
        self.state = Default::default();
        self.texture = None
    }
    fn start(&mut self, n: Arc<Node>, p: Peer, task: Task) {
        self.stop();
        let hardware = self.hardware && pool::binary("ffmpeg.exe").is_ok();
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
                c.put(&Request::Control(w))?;
                match c.get::<Reply>(4096)? {
                    Reply::Ready => (),
                    Reply::Error(e) => bail!("{e}"),
                    _ => bail!("Нет разрешения"),
                }
                c.read_timeout(4)?;
                let start = Instant::now();
                let mut bytes = 0;
                let mut frames = 0;
                loop {
                    let events = {
                        let mut s = shared.lock().unwrap();
                        if s.stop {
                            break;
                        }
                        std::mem::take(&mut s.events)
                    };
                    let now = Instant::now();
                    let (image, len, nvenc) = frame(&mut c, events, hardware)?;
                    bytes += len;
                    frames += 1;
                    let t = start.elapsed().as_secs_f64();
                    {
                        let mut s = shared.lock().unwrap();
                        s.latest = Some(image);
                        s.status = format!(
                            "{} · {:.1} кадр/с · цикл {} мс · {:.2} Мбит/с",
                            if nvenc { "NVENC" } else { "DEFLATE" },
                            frames as f64 / t,
                            now.elapsed().as_millis(),
                            bytes as f64 * 8e-6 / t
                        );
                    }
                    thread::sleep(Duration::from_millis(33).saturating_sub(now.elapsed()));
                }
                c.put(&Option::<(bool, Vec<Input>)>::None)?;
                Ok(())
            })();
            let mut s = shared.lock().unwrap();
            s.busy = false;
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
            ui.ctx().request_repaint_after(Duration::from_millis(16));
            if ui.button("Отключиться").clicked() {
                drop(state);
                self.stop();
                return;
            }
            if let Some(image) = state.latest.take() {
                if let Some(t) = &mut self.texture {
                    t.set(image, Default::default())
                } else {
                    self.texture = Some(ui.ctx().load_texture("window", image, Default::default()))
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
                &mut self.hardware,
                "NVENC H.264 · нужен FFmpeg на обоих ПК, выше задержка",
            );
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
            ui.label("Щёлкните по изображению для ввода · Esc завершает просмотр");
            let size = t.size_vec2();
            let scale = (ui.available_width() / size.x)
                .min((ui.ctx().screen_rect().height() - 230.).max(120.) / size.y)
                .min(1.);
            let r = ui.add(egui::Image::new((t.id(), size * scale)).sense(egui::Sense::click()));
            if let Some(pos) = r.hover_pos() {
                let delta = (pos - r.rect.min) / r.rect.size() * 65535.;
                let (x, y) = (delta.x as u16, delta.y as u16);
                if r.clicked() || r.secondary_clicked() {
                    r.request_focus();
                    state.events.push(Input::Click(x, y, r.secondary_clicked()))
                } else if ui.input(|i| i.pointer.delta() != egui::Vec2::ZERO) {
                    state.events.push(Input::Move(x, y))
                }
            }
            if r.has_focus() {
                ui.input(|i| {
                    for e in &i.events {
                        use egui::Key::*;
                        match e {
                            egui::Event::Text(text) if text.len() <= 1024 => {
                                state.events.push(Input::Text(text.clone()))
                            }
                            egui::Event::Key {
                                key, pressed: true, ..
                            } => {
                                let k = match key {
                                    Backspace => 8,
                                    Enter => 13,
                                    End => 35,
                                    Home => 36,
                                    ArrowLeft => 37,
                                    ArrowUp => 38,
                                    ArrowRight => 39,
                                    ArrowDown => 40,
                                    Delete => 46,
                                    _ => continue,
                                };
                                state.events.push(Input::Key(k))
                            }
                            _ => (),
                        }
                    }
                });
            }
            state.events.truncate(64);
        }
        drop(state);
        if let Some(task) = task {
            self.start(n.clone(), p, task)
        }
    }
}
