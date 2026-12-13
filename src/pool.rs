use super::*;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File},
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::Mutex,
};

const LIMIT: u64 = 1024 * 1024 * 1024;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Mode {
    Video,
    Render {
        exe: String,
        args: Vec<String>,
        ext: String,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    mode: Mode,
    first: u32,
    count: u32,
}
impl Plan {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=10000).contains(&self.count) && self.first.checked_add(self.count).is_some(),
            "От 1 до 10000 частей"
        );
        match &self.mode {
            Mode::Video => tools(),
            Mode::Render { exe, args, ext } => {
                ensure!(
                    checked(exe)?.is_file() && exe.to_ascii_lowercase().ends_with(".exe"),
                    "Нужен локальный EXE"
                );
                ensure!(
                    (1..=10).contains(&ext.len()) && ext.bytes().all(|x| x.is_ascii_alphanumeric()),
                    "Расширение без точки"
                );
                ensure!(
                    args.iter().any(|a| a.contains("{frame}"))
                        && args.iter().any(|a| a.contains("{out}")),
                    "Нужны {{frame}} и {{out}}"
                );
                Ok(())
            }
        }
    }
    fn result(&self, i: u32) -> String {
        match &self.mode {
            Mode::Video => format!("{i}.mp4"),
            Mode::Render { ext, .. } => format!("frame-{i:06}.{ext}"),
        }
    }
}
pub(crate) fn binary(name: &str) -> Result<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|p| p.join(name))
        .find(|p| p.is_absolute() && p.is_file())
        .with_context(|| format!("Нет {name} в PATH"))
}
pub fn tools() -> Result<()> {
    binary("ffmpeg.exe")?;
    binary("ffprobe.exe")?;
    Ok(())
}
fn ff() -> Result<Command> {
    let mut c = Command::new(binary("ffmpeg.exe")?);
    c.args(["-nostdin", "-v", "error", "-n"]);
    Ok(c)
}
fn run(c: &mut Command, check: &dyn Fn() -> Result<()>) -> Result<()> {
    check()?;
    let mut child = c
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let now = Instant::now();
    loop {
        if let Some(s) = child.try_wait()? {
            ensure!(s.success(), "{} · {s}", c.get_program().to_string_lossy());
            return check();
        }
        if check().is_err() || now.elapsed().as_secs() > 600 {
            let _ = child.kill();
            child.wait()?;
            bail!("Отзыв или лимит 600 с")
        }
        thread::sleep(Duration::from_millis(15));
    }
}
fn process(plan: &Plan, i: u32, dir: &Path, check: &dyn Fn() -> Result<()>) -> Result<PathBuf> {
    let out = dir.join(plan.result(i));
    match &plan.mode {
        Mode::Video => run(
            ff()?
                .args(["-protocol_whitelist", "file", "-f", "nut", "-i"])
                .arg(dir.join(format!("{i}.nut")))
                .args([
                    "-an", "-c:v", "libx264", "-preset", "medium", "-crf", "20", "-pix_fmt",
                    "yuv420p", "-threads", "4", "-bf", "0",
                ])
                .arg(&out),
            check,
        )?,
        Mode::Render { exe, args, .. } => run(
            Command::new(checked(exe)?).args(args.iter().map(|a| {
                a.replace("{frame}", &i.to_string())
                    .replace("{out}", &out.to_string_lossy())
            })),
            check,
        )?,
    }
    ensure!(
        (1..=LIMIT).contains(&fs::metadata(checked(out.to_str().context("Путь")?)?)?.len()),
        "Результат пуст или больше 1 ГиБ"
    );
    Ok(out)
}
pub fn serve(
    n: &Node,
    c: &mut Channel,
    plan: Plan,
    check: impl Fn() -> Result<()>,
) -> Result<Reply> {
    plan.validate()?;
    let mut used = std::collections::HashSet::new();
    c.read_timeout(720)?;
    c.put(&Reply::Ready)?;
    while let Some((i, size)) = c.get::<Option<(u32, u64)>>(128)? {
        check()?;
        ensure!(
            (plan.first..plan.first + plan.count).contains(&i) && used.insert(i) && size <= LIMIT
        );
        let tmp = tempfile::tempdir_in(&n.profile)?;
        if matches!(plan.mode, Mode::Video) {
            ensure!(size > 0);
            save(
                c,
                tmp.path()
                    .join(format!("{i}.nut"))
                    .to_str()
                    .context("Путь")?,
                size,
                &check,
                |_, _| {},
            )?;
        } else {
            ensure!(size == 0)
        }
        n.audit(&format!("{} · часть {i}", code(&c.peer)))?;
        let mut f = File::open(process(&plan, i, tmp.path(), &check)?)?;
        let len = f.metadata()?.len();
        c.put(&Reply::Size(len))?;
        send_file(c, &mut f, len, &check, |_, _| {})?;
    }
    Ok(Reply::Ok("Очередь завершена".into()))
}
fn expect(c: &mut Channel) -> Result<Reply> {
    match c.get(65536)? {
        Reply::Error(s) => bail!("{s}"),
        v => Ok(v),
    }
}
fn remote(c: &mut Channel, plan: &Plan, i: u32, dir: &Path) -> Result<()> {
    if matches!(plan.mode, Mode::Video) {
        let mut f = File::open(dir.join(format!("{i}.nut")))?;
        let len = f.metadata()?.len();
        ensure!(len <= LIMIT, "Фрагмент больше 1 ГиБ");
        c.put(&Some((i, len)))?;
        send_file(c, &mut f, len, || Ok(()), |_, _| {})?;
    } else {
        c.put(&Some((i, 0)))?
    }
    let Reply::Size(len) = expect(c)? else {
        bail!("Нет результата")
    };
    ensure!((1..=LIMIT).contains(&len));
    save(
        c,
        dir.join(plan.result(i)).to_str().context("Путь")?,
        len,
        || Ok(()),
        |_, _| {},
    )
}

#[derive(Default, Debug)]
pub struct Progress {
    pending: VecDeque<u32>,
    total: u32,
    done: u32,
    contributions: BTreeMap<String, (u32, f32)>,
    notes: Vec<String>,
    finished: bool,
}
type Shared = Arc<Mutex<Progress>>;
impl Progress {
    fn split(&mut self, p: &Plan) {
        self.total = p.count;
        self.pending = (p.first..p.first + p.count).collect()
    }
    fn finish(&mut self, name: &str, i: u32, t: f32, r: Result<()>) -> bool {
        if let Err(e) = r {
            self.pending.push_front(i);
            self.notes
                .push(format!("{name} отключён · часть {i} в очереди · {e:#}"));
            return false;
        }
        self.done += 1;
        let entry = self.contributions.entry(name.into()).or_default();
        entry.0 += 1;
        entry.1 += t;
        true
    }
}
fn note(s: &Shared, msg: impl Into<String>) {
    s.lock().unwrap().notes.push(msg.into())
}
fn dispatch(n: &Node, peers: &[Option<Peer>], p: &Plan, dir: &Path, s: &Shared) -> Result<()> {
    s.lock().unwrap().split(p);
    // One outstanding chunk per worker. Idle workers remain available for failed leases.
    let ready = std::sync::Barrier::new(peers.len());
    note(s, "Подключение и подтверждение на выбранных узлах…");
    thread::scope(|scope| {
        for &peer in peers {
            let ready = &ready;
            scope.spawn(move || {
                let name = peer.map_or("Этот ПК".into(), |x| x.addr.to_string());
                let connect = || -> Result<Option<Channel>> {
                    let Some(x) = peer else { return Ok(None) };
                    if matches!(p.mode, Mode::Video) {
                        ensure!(matches!(n.call(x, Request::VideoTools, "")?, Reply::Ready))
                    }
                    let mut c = n.id.connect(x.addr, x.key)?;
                    c.put(&Request::Batch(p.clone()))?;
                    ensure!(matches!(expect(&mut c)?, Reply::Ready));
                    c.read_timeout(630)?;
                    Ok(Some(c))
                };
                let mut channel = match connect() {
                    Ok(v) => v,
                    Err(e) => {
                        note(s, format!("{name} пропущен · {e:#}"));
                        ready.wait();
                        return;
                    }
                };
                note(s, format!("{name} готов"));
                ready.wait();
                loop {
                    let next = {
                        let mut state = s.lock().unwrap();
                        if state.done == state.total {
                            break;
                        }
                        state.pending.pop_front()
                    };
                    let Some(i) = next else {
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    };
                    let t = Instant::now();
                    let r = match &mut channel {
                        Some(c) => remote(c, p, i, dir),
                        None => (|| -> Result<()> {
                            let tmp = tempfile::tempdir_in(dir)?;
                            if matches!(p.mode, Mode::Video) {
                                let file = format!("{i}.nut");
                                fs::hard_link(dir.join(&file), tmp.path().join(file))?;
                            }
                            let result = process(p, i, tmp.path(), &|| Ok(()))?;
                            fs::hard_link(result, dir.join(p.result(i)))?;
                            Ok(())
                        })(),
                    };
                    if !s
                        .lock()
                        .unwrap()
                        .finish(&name, i, t.elapsed().as_secs_f32(), r)
                    {
                        return;
                    }
                }
                if let Some(mut c) = channel {
                    let _ = c.put(&Option::<(u32, u64)>::None);
                }
            });
        }
    });
    ensure!(
        s.lock().unwrap().done == p.count,
        "Не осталось исполнителей"
    );
    Ok(())
}
struct Info {
    frames: u32,
    seconds: f64,
    fps: f64,
}
fn probe(path: &Path) -> Result<Info> {
    let o = Command::new(binary("ffprobe.exe")?)
        .creation_flags(0x08000000)
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-select_streams",
            "v:0",
            "-count_frames",
            "-show_entries",
            "stream=nb_read_frames,duration,avg_frame_rate,r_frame_rate:format=duration",
            "-of",
            "json",
        ])
        .arg(path)
        .output()?;
    ensure!(
        o.status.success(),
        "ffprobe · {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&o.stdout)?;
    let v = &json["streams"][0];
    let frames = v["nb_read_frames"]
        .as_str()
        .context("Нет кадров")?
        .parse()?;
    let seconds = v["duration"]
        .as_str()
        .or_else(|| json["format"]["duration"].as_str())
        .context("Нет длительности")?
        .parse()?;
    let (a, b) = v["avg_frame_rate"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("FPS")?;
    let fps = a.parse::<f64>()? / b.parse::<f64>()?;
    ensure!(
        fps.is_finite() && fps > 0. && frames > 0 && v["avg_frame_rate"] == v["r_frame_rate"],
        "Нужна постоянная частота кадров"
    );
    Ok(Info {
        frames,
        seconds,
        fps,
    })
}
fn video(
    n: &Node,
    peers: &[Option<Peer>],
    input: &Path,
    out: &Path,
    chunk: u32,
    s: &Shared,
) -> Result<()> {
    tools()?;
    ensure!(
        chunk > 0
            && !out.try_exists()?
            && out
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mp4")),
        "Укажите новый MP4 и размер части"
    );
    let tmp = tempfile::tempdir_in(out.parent().context("Папка")?)?;
    let d = tmp.path();
    let info = probe(input)?;
    let count = info.frames.div_ceil(chunk);
    let plan = Plan {
        first: 0,
        count,
        mode: Mode::Video,
    };
    plan.validate()?;
    note(
        s,
        format!("{} кадров · подготовка {count} частей FFV1", info.frames),
    );
    let mut split = ff()?;
    split
        .current_dir(d)
        .args(["-protocol_whitelist", "file", "-i"])
        .arg(input)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-c:v",
            "ffv1",
            "-g",
            "1",
            "-f",
            "segment",
            "-reset_timestamps",
            "1",
        ]);
    if count > 1 {
        let cuts = (1..count)
            .map(|i| (i * chunk).to_string())
            .collect::<Vec<_>>()
            .join(",");
        ensure!(cuts.len() < 30000, "Увеличьте размер части");
        split.args(["-segment_frames", &cuts]);
    } else {
        split.args(["-segment_time", "864000"]);
    }
    run(split.arg("%d.nut"), &|| Ok(()))?;
    dispatch(n, peers, &plan, d, s)?;
    fs::write(
        d.join("parts.txt"),
        (0..count)
            .map(|i| format!("file {i}.mp4\n"))
            .collect::<String>(),
    )?;
    run(
        ff()?
            .current_dir(d)
            .args([
                "-f",
                "concat",
                "-safe",
                "1",
                "-i",
                "parts.txt",
                "-protocol_whitelist",
                "file",
                "-i",
            ])
            .arg(input)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "1:a:0?",
                "-c:v",
                "copy",
                "-c:a",
                "aac",
                "final.mp4",
            ]),
        &|| Ok(()),
    )?;
    let file = d.join("final.mp4");
    let result = probe(&file)?;
    note(
        s,
        format!(
            "Кадры {} → {} · длительность {:.3} → {:.3} с",
            info.frames, result.frames, info.seconds, result.seconds
        ),
    );
    ensure!(
        info.frames == result.frames
            && (info.seconds - result.seconds).abs() <= 1. / info.fps + 0.002,
        "Склейка не прошла проверку"
    );
    fs::hard_link(file, out)?;
    Ok(())
}

#[derive(Default)]
pub struct Panel {
    render: bool,
    input: String,
    out: String,
    args: String,
    ext: String,
    first: u32,
    count: u32,
    chunk: u32,
    excluded: Vec<Option<Peer>>,
    progress: Shared,
    started: bool,
    link: String,
    status: String,
}
impl Panel {
    pub fn ui(&mut self, ui: &mut Ui, n: &Arc<Node>, peers: &[Peer]) {
        if !self.started {
            self.started = true;
            self.chunk = 120;
            self.count = 10;
            self.ext = "png".into();
            let dist = Path::new(r"G:\Desktop\BlackFoxLink-rs\dist");
            self.link = binary("bflink.exe")
                .ok()
                .or_else(|| {
                    fs::read_dir(dist)
                        .ok()?
                        .flatten()
                        .map(|e| e.path().join("bflink.exe"))
                        .find(|p| p.is_file())
                })
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            self.progress.lock().unwrap().finished = true;
        }
        ui.heading("Совместный расчёт");
        let running = !self.progress.lock().unwrap().finished;
        ui.add_enabled_ui(!running, |ui| {
            self.controls(ui, n, peers);
        });
        {
            let p = self.progress.lock().unwrap();
            self.show_progress(ui, &p);
        }
        self.link_ui(ui);
    }
    fn controls(&mut self, ui: &mut Ui, n: &Arc<Node>, peers: &[Peer]) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.render, false, "Видео → H.264");
            ui.selectable_value(&mut self.render, true, "Рендер по кадрам");
        });
        if self.render {
            field(ui, "EXE на каждом ПК", &mut self.input);
            ui.label("По аргументу в строке. {frame} — номер, {out} — полный путь результата. Сцена нужна на каждом ПК. Возможны повторы.");
            ui.text_edit_multiline(&mut self.args);
            field(ui, "Расширение", &mut self.ext);
            field(ui, "Новая папка результата", &mut self.out);
            ui.horizontal(|ui| {
                ui.label("Первый кадр");
                ui.add(egui::DragValue::new(&mut self.first));
                ui.label("Количество");
                ui.add(egui::DragValue::new(&mut self.count).range(1..=10000));
            });
        } else {
            field(ui, "Исходное видео CFR", &mut self.input);
            field(ui, "Новый MP4", &mut self.out);
            ui.horizontal(|ui| {
                ui.label("Кадров в части");
                ui.add(egui::DragValue::new(&mut self.chunk).range(1..=100000));
                ui.label("FFmpeg + FFprobe · нужен запас места под FFV1");
            });
        }
        let mut ids = vec![];
        ui.horizontal_wrapped(|ui| {
            for id in std::iter::once(None).chain(peers.iter().copied().map(Some)) {
                let mut on = !self.excluded.contains(&id);
                if ui
                    .checkbox(&mut on, id.map_or("Этот ПК".into(), |x| x.addr.to_string()))
                    .changed()
                {
                    self.excluded.retain(|x| *x != id);
                    if !on {
                        self.excluded.push(id)
                    }
                }
                if on {
                    ids.push(id)
                }
            }
        });
        if ui
            .add_enabled(
                !ids.is_empty(),
                egui::Button::new("Запустить на выбранных ПК"),
            )
            .clicked()
        {
            self.progress = Shared::default();
            let s = self.progress.clone();
            let n = n.clone();
            let (input, out, chunk) = (self.input.clone(), self.out.clone(), self.chunk);
            let plan = self.render.then(|| Plan {
                first: self.first,
                count: self.count,
                mode: Mode::Render {
                    exe: input.clone(),
                    args: self.args.lines().map(String::from).collect(),
                    ext: self.ext.clone(),
                },
            });
            thread::spawn(move || {
                let start = Instant::now();
                let result = (|| -> Result<()> {
                    let out = checked(&out)?;
                    n.audit(&format!("Старт очереди · {ids:?}"))?;
                    if let Some(plan) = plan {
                        if ids.contains(&None) {
                            plan.validate()?
                        }
                        ensure!(plan.first.checked_add(plan.count).is_some());
                        fs::create_dir(&out)?;
                        dispatch(&n, &ids, &plan, &out, &s)
                    } else {
                        video(&n, &ids, &checked(&input)?, &out, chunk, &s)
                    }
                })();
                let msg = match result {
                    Ok(()) => "Готово".into(),
                    Err(e) => format!("Ошибка · {e:#}"),
                };
                note(
                    &s,
                    format!("{msg} · {:.2} с", start.elapsed().as_secs_f32()),
                );
                s.lock().unwrap().finished = true;
            });
        }
    }
    fn show_progress(&self, ui: &mut Ui, p: &Progress) {
        ui.add(
            egui::ProgressBar::new(p.done as f32 / p.total.max(1) as f32)
                .text(format!("Частей {} / {}", p.done, p.total)),
        );
        for (name, (count, t)) in &p.contributions {
            ui.label(format!("{name} · {count} частей · {t:.2} с"));
        }
        for line in &p.notes {
            ui.label(line);
        }
    }
    fn link_ui(&mut self, ui: &mut Ui) {
        ui.separator();
        ui.heading("Нейросети · BlackFox Link");
        field(ui, "Путь к bflink.exe", &mut self.link);
        let found = checked(&self.link).is_ok_and(|p| {
            p.is_file()
                && p.file_name()
                    .is_some_and(|v| v.eq_ignore_ascii_case("bflink.exe"))
        });
        ui.horizontal(|ui| {
            ui.label(if found {
                "EXE найден"
            } else {
                "Укажите локальный bflink.exe"
            });
            let launch = ui
                .add_enabled(found, egui::Button::new("Открыть BlackFox Link"))
                .clicked();
            if launch || ui.button("Проверить процесс").clicked() {
                self.status = match metrics::processes() {
                    Ok(rows) if rows.iter().any(|r| r.2.eq_ignore_ascii_case("bflink.exe")) => {
                        "Процесс запущен".into()
                    }
                    Ok(_) if launch => match Command::new(&self.link).spawn() {
                        Ok(mut child) => {
                            thread::spawn(move || {
                                let _ = child.wait();
                            });
                            "Запуск запрошен".into()
                        }
                        Err(e) => e.to_string(),
                    },
                    Ok(_) => "Процесс не найден".into(),
                    Err(e) => e.to_string(),
                }
            }
            ui.label(&self.status);
        });
    }
}
#[test]
fn retry() {
    let mut state = Progress::default();
    state.split(&Plan {
        mode: Mode::Video,
        first: 7,
        count: 3,
    });
    assert_eq!(state.pending.pop_front(), Some(7));
    assert!(!state.finish("B", 7, 1., Err(anyhow::anyhow!("disconnect"))));
    assert_eq!(state.pending, [7, 8, 9]);
    while let Some(i) = state.pending.pop_front() {
        assert!(state.finish("C", i, 1., Ok(())))
    }
    assert_eq!(state.done, 3);
    assert_eq!(state.contributions["C"].0, 3)
}

#[test]
fn media_loopback() -> Result<()> {
    if tools().is_err() {
        println!("Нет ffmpeg/ffprobe");
        return Ok(());
    }
    let tmp = tempfile::tempdir_in(std::env::current_dir()?.join("target"))?;
    let d = tmp.path();
    let start = |name: &str| Node::start("127.0.0.1:0".parse()?, &d.join(name));
    let (a, b, c) = (start("A")?, start("B")?, start("C")?);
    println!("Plus A {} B {} C {}", a.id.addr, b.id.addr, c.id.addr);
    let mut ids = vec![];
    for n in [&b, &c] {
        n.grants
            .lock()
            .unwrap()
            .insert(a.id.key(), (Access::Full, "test".into()));
        ids.push(Some(Peer {
            addr: n.id.addr,
            key: n.id.key(),
        }));
    }
    let input = d.join("source.mp4");
    run(
        ff()?
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=24",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=420",
                "-t",
                "5",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
            ])
            .arg(&input),
        &|| Ok(()),
    )?;
    thread::scope(|scope| -> Result<()> {
        let work = scope.spawn(|| -> Result<()> {
            for (index, workers) in [&[None][..], &ids[..1], &ids[..2]].into_iter().enumerate() {
                let k = workers.len();
                let s = Shared::default();
                let t = Instant::now();
                let out = d.join(format!("result{index}.mp4"));
                let r = video(&a, workers, &input, &out, 20, &s);
                println!("{k} workers {:?} {:?}", t.elapsed(), s.lock().unwrap());
                r?;
                assert_eq!(probe(&out)?.frames, 120);
                assert_eq!(s.lock().unwrap().contributions.len(), k);
            }
            let p = Plan {
                first: 5,
                count: 6,
                mode: Mode::Render {
                    exe: binary("ffmpeg.exe")?
                        .canonicalize()?
                        .display()
                        .to_string()
                        .trim_start_matches(r"\\?\")
                        .into(),
                    ext: "png".into(),
                    args: [
                        "-f",
                        "lavfi",
                        "-i",
                        "color=blue:s=64x64",
                        "-frames:v",
                        "1",
                        "-metadata",
                        "comment={frame}",
                        "{out}",
                    ]
                    .map(String::from)
                    .to_vec(),
                },
            };
            let s = Shared::default();
            dispatch(&a, &ids, &p, d, &s).with_context(|| format!("{:?}", s.lock().unwrap()))?;
            for i in 5..11 {
                assert!(fs::read(d.join(p.result(i)))?.starts_with(b"\x89PNG"))
            }
            // Drop an authenticated connection immediately after taking a frame.
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let std::net::SocketAddr::V4(addr) = listener.local_addr()? else {
                unreachable!()
            };
            let broken = Identity::new(addr, 8)?;
            let peer = Peer {
                addr,
                key: broken.key(),
            };
            let disconnect = thread::spawn(move || -> Result<u32> {
                let mut ch = broken.handshake(listener.accept()?.0, None)?;
                ensure!(matches!(ch.get::<Request>(65536)?, Request::Batch(_)));
                ch.put(&Reply::Ready)?;
                let (i, _) = ch.get::<Option<(u32, u64)>>(128)?.context("Нет части")?;
                Ok(i)
            });
            let retry = Shared::default();
            let p = Plan { first: 30, ..p };
            dispatch(&a, &[Some(peer), None], &p, d, &retry)?;
            let lost = disconnect.join().unwrap()?;
            let stats = retry.lock().unwrap();
            println!("Disconnect · {lost} · {stats:?}");
            assert_eq!(stats.contributions["Этот ПК"].0, 6);
            assert!(stats.notes.iter().any(|n| n.contains("в очереди")));
            assert!(fs::read(d.join(p.result(lost)))?.starts_with(b"\x89PNG"));
            Ok(())
        });
        while !work.is_finished() {
            for n in [&b, &c] {
                if let Some(q) = n.prompts.lock().unwrap().pop_front() {
                    assert_eq!(q.key, a.id.key());
                    q.answer.send(Some(Access::Full)).unwrap();
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        work.join().unwrap()
    })
}
