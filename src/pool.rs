use super::*;
use crate::lan::{Piece, Queue, Sample, Take, Worker, priors};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::Mutex,
};

const LIMIT: u64 = 1024 * 1024 * 1024;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Mode {
    Video(bool), // true: stream copy (Matroska), false: FFV1 (NUT)
    Render {
        exe: String,
        args: Vec<String>,
        ext: String,
    },
    /// То же, что Video, но кодирует видеокарта. Только в конец enum: старый узел отвечает
    /// на незнакомый режим ошибкой версии и честно пропускается.
    VideoNvenc(bool),
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    mode: Mode,
    first: u32,
    count: u32,
}
impl Plan {
    fn copy(&self) -> bool {
        matches!(self.mode, Mode::Video(true) | Mode::VideoNvenc(true))
    }
    fn video(&self) -> bool {
        matches!(self.mode, Mode::Video(_) | Mode::VideoNvenc(_))
    }
    fn nvenc(&self) -> bool {
        matches!(self.mode, Mode::VideoNvenc(_))
    }
    fn part(&self, i: u32) -> String {
        format!("{i}.{}", if self.copy() { "mkv" } else { "nut" })
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=10000).contains(&self.count) && self.first.checked_add(self.count).is_some(),
            "От 1 до 10000 частей"
        );
        match &self.mode {
            Mode::Video(_) | Mode::VideoNvenc(_) => tools(),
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
            Mode::Video(_) | Mode::VideoNvenc(_) => format!("{i}.mp4"),
            Mode::Render { ext, .. } => format!("frame-{i:06}.{ext}"),
        }
    }
}
pub(crate) fn binary(name: &str) -> Result<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|p| p.join(name))
        .find(|p| p.is_absolute() && p.is_file())
        .with_context(|| crate::i18n::trs(format!("Нет {name} в PATH")))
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
    run_logged(c.stderr(Stdio::null()), check)
}
fn run_logged(c: &mut Command, check: &dyn Fn() -> Result<()>) -> Result<()> {
    check()?;
    let mut child = c
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?;
    // Программа рендера может запустить свои процессы: при отзыве закрываются и они.
    let _tree =
        crate::agent::tools::ProcessJob::create_kill_on_close().inspect(|job| job.assign(&child));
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
/// Параметры кодера. Одни и те же для частей и для сравнения с одним ПК: иначе сравнение
/// показало бы разницу кодеров, а не пользу от нескольких ПК.
fn encoder(nvenc: bool) -> &'static [&'static str] {
    if nvenc {
        &[
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p4",
            "-rc",
            "vbr",
            "-cq",
            "23",
            "-b:v",
            "0",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
        ]
    } else {
        &[
            "-c:v",
            "libx264",
            "-preset",
            "medium",
            "-crf",
            "20",
            "-threads:v",
            "0",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
        ]
    }
}
/// Почему на этом ПК не работает NVENC. Заполняется после первой неудачи, чтобы не
/// пробовать видеокарту на каждой части.
type Broken = Mutex<Option<String>>;

/// Кодирует фрагмент. Если видеокарта не справилась, часть делает программный кодер, а
/// причина возвращается: подмена кодера не должна остаться незамеченной.
fn encode(
    plan: &Plan,
    i: u32,
    dir: &Path,
    broken: &Broken,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<String>> {
    let out = dir.join(plan.result(i));
    let command = |nvenc| -> Result<Command> {
        let mut c = ff()?;
        c.args([
            "-protocol_whitelist",
            "file",
            "-f",
            if plan.copy() { "matroska" } else { "nut" },
            "-i",
        ])
        .arg(dir.join(plan.part(i)))
        .arg("-an")
        .args(encoder(nvenc))
        .arg(&out);
        Ok(c)
    };
    if !plan.nvenc() {
        run(&mut command(false)?, check)?;
        return Ok(None);
    }
    let known = broken.lock().unwrap().clone();
    let reason = match known {
        Some(reason) => reason,
        None => {
            let log = dir.join("nvenc.log");
            let r = run_logged(command(true)?.stderr(File::create(&log)?), check);
            let Err(e) = r else { return Ok(None) };
            // Отзыв доступа и отмена — не повод кодировать заново.
            check()?;
            let _ = fs::remove_file(&out);
            let text = fs::read(&log).unwrap_or_default();
            let text = String::from_utf8_lossy(&text);
            // Первая строка называет причину, последующие — её следствия.
            let reason = text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map_or_else(|| format!("{e:#}"), |l| l.chars().take(300).collect());
            *broken.lock().unwrap() = Some(reason.clone());
            reason
        }
    };
    run(&mut command(false)?, check)?;
    Ok(Some(reason))
}
fn process(
    plan: &Plan,
    i: u32,
    dir: &Path,
    broken: &Broken,
    check: &dyn Fn() -> Result<()>,
) -> Result<(PathBuf, Option<String>)> {
    let out = dir.join(plan.result(i));
    let mut fallback = None;
    match &plan.mode {
        Mode::Video(_) | Mode::VideoNvenc(_) => fallback = encode(plan, i, dir, broken, check)?,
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
    Ok((out, fallback))
}
pub fn serve(
    n: &Node,
    c: &mut Channel,
    plan: Plan,
    check: impl Fn() -> Result<()>,
) -> Result<Reply> {
    plan.validate()?;
    let mut used = std::collections::HashSet::new();
    let broken = Broken::default();
    c.read_timeout(720)?;
    c.put(&Reply::Ready)?;
    while let Some((i, size)) = c.get::<Option<(u32, u64)>>(128)? {
        check()?;
        ensure!(
            (plan.first..plan.first + plan.count).contains(&i) && used.insert(i) && size <= LIMIT
        );
        let tmp = tempfile::tempdir_in(&n.profile)?;
        if plan.video() {
            ensure!(size > 0);
            save(
                c,
                tmp.path()
                    .join(plan.part(i))
                    .to_str()
                    .context(crate::i18n::tr("Путь"))?,
                size,
                &check,
                |_, _| {},
            )?;
        } else {
            ensure!(size == 0)
        }
        n.audit(&crate::i18n::trs(format!("{} · часть {i}", code(&c.peer))))?;
        let pulse = std::cell::RefCell::new((Instant::now(), &mut *c));
        let (result, fallback) = process(&plan, i, tmp.path(), &broken, &|| {
            check()?;
            let mut state = pulse.borrow_mut();
            if state.0.elapsed() >= Duration::from_secs(2) {
                state.1.put(&Reply::Alive)?;
                state.0 = Instant::now();
            }
            Ok(())
        })?;
        // Ответ бывает только в режиме NVENC, который старые узлы не запрашивают.
        if let Some(reason) = fallback {
            c.put(&Reply::Output(reason))?;
        }
        let mut f = File::open(result)?;
        let len = f.metadata()?.len();
        c.put(&Reply::Size(len))?;
        send_file(c, &mut f, len, &check, |_, _| {})?;
    }
    Ok(Reply::Ok(crate::i18n::tr("Очередь завершена").into()))
}
fn expect(c: &mut Channel) -> Result<Reply> {
    match c.get(65536)? {
        Reply::Error(s) => bail!("{s}"),
        v => Ok(v),
    }
}
fn remote(c: &mut Channel, plan: &Plan, i: u32, dir: &Path, meter: &mut Meter) -> Result<()> {
    let sent = Instant::now();
    if plan.video() {
        let mut f = File::open(dir.join(plan.part(i)))?;
        let len = f.metadata()?.len();
        ensure!(len <= LIMIT, "Фрагмент больше 1 ГиБ");
        c.put(&Some((i, len)))?;
        meter.upload += len;
        send_file(c, &mut f, len, || Ok(()), |_, _| {})?;
    } else {
        c.put(&Some((i, 0)))?
    }
    meter.transfer += sent.elapsed().as_secs_f64();
    let processing = Instant::now();
    meter.upload_secs = meter.transfer;
    let len = loop {
        match expect(c)? {
            Reply::Alive => continue,
            Reply::Output(reason) if plan.nvenc() => meter.fallback = Some(reason),
            Reply::Size(len) => break len,
            _ => bail!("Нет результата"),
        }
    };
    meter.work += processing.elapsed().as_secs_f64();
    let receiving = Instant::now();
    ensure!((1..=LIMIT).contains(&len));
    save(
        c,
        dir.join(plan.result(i))
            .to_str()
            .context(crate::i18n::tr("Путь"))?,
        len,
        || Ok(()),
        |_, _| {},
    )?;
    meter.download += len;
    meter.transfer += receiving.elapsed().as_secs_f64();
    Ok(())
}
#[derive(Default, Debug, Serialize)]
struct Meter {
    upload: u64,
    download: u64,
    transfer: f64,
    work: f64,
    #[serde(skip)]
    upload_secs: f64,
    #[serde(skip)]
    fallback: Option<String>,
}
#[derive(Default, Debug, Serialize)]
pub struct Progress {
    duplicate_render: bool,
    #[serde(skip)]
    queue: Option<Queue>,
    #[serde(skip)]
    first: u32,
    meters: BTreeMap<String, Meter>,
    stages: BTreeMap<String, f64>,
    ffv1: bool,
    nvenc: bool,
    /// ПК, где часть кодировала не видеокарта: сколько частей и почему.
    fallbacks: BTreeMap<String, (u32, String)>,
    compare: bool,
    #[cfg(test)]
    mismatch: bool,
    total: u32,
    done: u32,
    contributions: BTreeMap<String, (u32, f32)>,
    notes: Vec<String>,
    finished: bool,
}
type Shared = Arc<Mutex<Progress>>;
impl Progress {
    fn split(&mut self, p: &Plan, sizes: &[u64], workers: Vec<Worker>) {
        self.done = 0;
        self.total = p.count;
        self.first = p.first;
        // Все части одинаковы по работе, но не по объёму передачи.
        let pieces = sizes
            .iter()
            .map(|&input| Piece {
                work: 1.,
                input,
                output: None,
            })
            .collect();
        self.queue =
            Some(Queue::new(pieces, workers).duplicate(p.video() || self.duplicate_render));
    }
    fn queue(&mut self) -> &mut Queue {
        self.queue.as_mut().expect("split раньше раздачи")
    }
    /// Следующая часть для исполнителя: номер и попытка.
    fn take_part(&mut self, w: usize, now: f64) -> Result<Option<(u32, u64)>, ()> {
        match self.queue().take(w, now) {
            Take::Stop => Err(()),
            Take::Wait => Ok(None),
            Take::Piece {
                index,
                attempt,
                duplicate,
            } => {
                let i = self.first + index as u32;
                if duplicate {
                    self.notes
                        .push(crate::i18n::trs(format!("Повтор хвоста · часть {i}")));
                }
                Ok(Some((i, attempt)))
            }
        }
    }
    fn current(&self, i: u32, attempt: u64) -> bool {
        self.queue
            .as_ref()
            .is_some_and(|q| q.current((i - self.first) as usize, attempt))
    }
    fn finish(
        &mut self,
        w: usize,
        (i, attempt): (u32, u64),
        m: &Meter,
        now: f64,
        r: Result<f32>,
    ) -> bool {
        let index = (i - self.first) as usize;
        let name = self.queue().worker(w).name.clone();
        let t = match r {
            Ok(t) => t,
            Err(e) => {
                let left = self.queue().lost(w, &format!("{e:#}"));
                self.notes.push(crate::i18n::trs(
                    if matches!(left, Some((_, crate::lan::Outcome::StillRunning))) {
                        format!("{name} отключён · часть {i} ещё в работе · {e:#}")
                    } else {
                        format!("{name} отключён · часть {i} в очереди · {e:#}")
                    },
                ));
                return false;
            }
        };
        let sample = Sample {
            work_secs: m.work,
            sent: m.upload,
            send_secs: m.upload_secs,
            received: m.download,
            receive_secs: m.transfer - m.upload_secs,
        };
        if self.queue().complete(index, attempt, w, sample, now) {
            self.done += 1;
            let entry = self.contributions.entry(name.clone()).or_default();
            entry.0 += 1;
            entry.1 += t;
            if let Some(reason) = &m.fallback {
                let entry = self.fallbacks.entry(name).or_default();
                entry.0 += 1;
                entry.1.clone_from(reason);
            }
        }
        true
    }
}
fn note(s: &Shared, msg: impl Into<String>) {
    s.lock().unwrap().notes.push(msg.into())
}
fn dispatch(n: &Node, peers: &[Option<Peer>], p: &Plan, dir: &Path, s: &Shared) -> Result<()> {
    // Выбор исполнителя по профилю узла: не от батареи (без сети) и без
    // полноэкранной игры.
    let mut selected = vec![];
    for &peer in peers {
        let name = peer.map_or(crate::i18n::tr("Этот ПК").into(), |x| {
            x.addr.to_string()
        });
        let ok = match peer {
            None => n.stats.lock().unwrap().profile.available(),
            // Профиль узла берём из кэша опроса Monitor (обновляется каждую
            // секунду); лишний запрос здесь не делаем. Нет свежих данных —
            // считаем узел доступным.
            Some(x) => n
                .peer_stats
                .lock()
                .unwrap()
                .get(&x.key)
                .is_none_or(|s| s.profile.available()),
        };
        if ok {
            selected.push(peer);
        } else {
            note(
                s,
                crate::i18n::trs(format!(
                    "{name} пропущен · батарея без сети или полноэкранная игра"
                )),
            );
        }
    }
    ensure!(
        !selected.is_empty(),
        "Все исполнители недоступны (батарея без сети или полноэкранная игра)"
    );
    let peers = &selected[..];
    let sizes = (p.first..p.first + p.count)
        .map(|i| {
            if p.video() {
                Ok(fs::metadata(dir.join(p.part(i)))?.len())
            } else {
                Ok(0)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    // Скорость процессора ничего не говорит о видеокарте: для NVENC её покажут первые части.
    let relative = if p.nvenc() {
        vec![None; peers.len()]
    } else {
        priors(
            &peers
                .iter()
                .map(|x| match x {
                    None => Some(n.stats.lock().unwrap().clone()),
                    Some(x) => n.peer_stats.lock().unwrap().get(&x.key).cloned(),
                })
                .collect::<Vec<_>>(),
        )
    };
    let workers = peers
        .iter()
        .zip(relative)
        .enumerate()
        .map(|(pc, (peer, prior))| Worker {
            name: peer.map_or(crate::i18n::tr("Этот ПК").into(), |x| {
                x.addr.to_string()
            }),
            pc,
            local: peer.is_none(),
            link: peer.and_then(|x| n.cluster.link(&x.key)),
            prior,
            rate: None,
        })
        .collect();
    s.lock().unwrap().split(p, &sizes, workers);
    let broken: Arc<Broken> = Arc::default();
    // One outstanding chunk per worker. Idle workers remain available for failed leases.
    let ready = std::sync::Barrier::new(peers.len());
    note(
        s,
        crate::i18n::tr("Подключение и подтверждение на выбранных узлах…"),
    );
    let clock = Instant::now();
    thread::scope(|scope| {
        for (w, &peer) in peers.iter().enumerate() {
            let (ready, broken) = (&ready, &broken);
            scope.spawn(move || {
                let name = peer.map_or(crate::i18n::tr("Этот ПК").into(), |x| {
                    x.addr.to_string()
                });
                let connect = || -> Result<Option<Channel>> {
                    let Some(x) = peer else { return Ok(None) };
                    if p.video() {
                        ensure!(matches!(n.call(x, Request::VideoTools, "")?, Reply::Ready))
                    }
                    let mut c = n.id.connect(x.addr, x.key)?;
                    c.put(&Request::Batch(p.clone()))?;
                    ensure!(matches!(expect(&mut c)?, Reply::Ready));
                    c.read_timeout(10)?;
                    Ok(Some(c))
                };
                let mut channel = match connect() {
                    Ok(v) => v,
                    Err(e) => {
                        note(s, crate::i18n::trs(format!("{name} пропущен · {e:#}")));
                        s.lock().unwrap().queue().lost(w, &format!("{e:#}"));
                        ready.wait();
                        return;
                    }
                };
                note(s, crate::i18n::trs(format!("{name} готов")));
                ready.wait();
                let mut retried = false;
                loop {
                    let next = s
                        .lock()
                        .unwrap()
                        .take_part(w, clock.elapsed().as_secs_f64());
                    let (i, attempt_id) = match next {
                        Err(()) => break,
                        Ok(Some(v)) => v,
                        Ok(None) => {
                            thread::sleep(Duration::from_millis(20));
                            continue;
                        }
                    };
                    let t = Instant::now();
                    // Only this coordinator can publish. A late worker owns its
                    // private directory and channel until it finishes normally.
                    let plan = p.clone();
                    let base = dir.to_owned();
                    let (live, broken) = (s.clone(), broken.clone());
                    let mut conn = channel.take();
                    let attempt = thread::spawn(move || {
                        let mut m = Meter::default();
                        let result = (|| -> Result<tempfile::TempDir> {
                            let tmp = tempfile::tempdir_in(
                                base.parent().context(crate::i18n::tr("Папка"))?,
                            )?;
                            if plan.video() {
                                let file = plan.part(i);
                                fs::hard_link(base.join(&file), tmp.path().join(file))?;
                            }
                            if let Some(c) = &mut conn {
                                remote(c, &plan, i, tmp.path(), &mut m)?;
                            } else {
                                // Повтор выиграл другой ПК — здесь считать дальше незачем.
                                m.fallback = process(&plan, i, tmp.path(), &broken, &|| {
                                    ensure!(
                                        live.lock().unwrap().current(i, attempt_id),
                                        "Часть уже готова"
                                    );
                                    Ok(())
                                })?
                                .1;
                                m.work = t.elapsed().as_secs_f64();
                            }
                            Ok(tmp)
                        })();
                        (conn, m, result)
                    });
                    while !attempt.is_finished() {
                        {
                            let mut g = s.lock().unwrap();
                            if !g.current(i, attempt_id) {
                                if peer.is_none() {
                                    break;
                                }
                                g.queue().lost(w, crate::i18n::tr("Часть уже готова"));
                                return;
                            }
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    let (conn, m, result) = attempt.join().unwrap();
                    channel = conn;
                    let mut g = s.lock().unwrap();
                    if !g.current(i, attempt_id) {
                        continue;
                    }
                    let mut r = result.and_then(|tmp| {
                        fs::hard_link(tmp.path().join(p.result(i)), dir.join(p.result(i)))?;
                        Ok(())
                    });
                    let mut expired = false;
                    if let Err(e) = &r
                        && e.downcast_ref::<std::io::Error>().is_some_and(|x| {
                            matches!(
                                x.kind(),
                                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                            )
                        })
                    {
                        let _ = n.audit(&crate::i18n::trs(format!(
                            "{name} · часть {i} · аренда истекла"
                        )));
                        expired = true;
                        r = r.context(crate::i18n::tr("аренда истекла"));
                    }
                    {
                        let sum = g.meters.entry(name.clone()).or_default();
                        sum.upload += m.upload;
                        sum.download += m.download;
                        sum.work += m.work;
                        sum.transfer += m.transfer;
                    }
                    let now = clock.elapsed().as_secs_f64();
                    let r = r.map(|()| t.elapsed().as_secs_f32());
                    if !g.finish(w, (i, attempt_id), &m, now, r) {
                        drop(g);
                        drop(channel.take());
                        if !expired || retried || peer.is_none() {
                            return;
                        }
                        retried = true;
                        let pause = Instant::now();
                        while pause.elapsed() < Duration::from_secs(15) {
                            let state = s.lock().unwrap();
                            if state.done == state.total {
                                return;
                            }
                            drop(state);
                            thread::sleep(Duration::from_millis(50));
                        }
                        let Ok(next) = connect() else {
                            return;
                        };
                        channel = next;
                        s.lock().unwrap().queue().revive(w);
                        note(
                            s,
                            crate::i18n::trs(format!("{name} вернулся после истечения аренды")),
                        );
                    }
                }
                if let Some(mut c) = channel {
                    let _ = c.put(&Option::<(u32, u64)>::None);
                }
            });
        }
    });
    let secs = clock.elapsed().as_secs_f64();
    let mut g = s.lock().unwrap();
    ensure!(g.done == p.count, "Не осталось исполнителей");
    for (name, (count, reason)) in g.fallbacks.clone() {
        g.notes.push(crate::i18n::trs(format!(
            "{name} · {count} частей закодировал процессор, а не видеокарта · {reason}"
        )));
    }
    let q = g.queue();
    if q.len_workers() > 1
        && let Some((w, single)) = q.best_single()
    {
        let line = format!(
            "Один лучший ПК ({}) закончил бы примерно за {single:.1} с, вместе {secs:.1} с · {:.2}× (расчёт по измеренным скоростям)",
            q.worker(w).name,
            single / secs
        );
        g.notes.push(crate::i18n::trs(line));
    }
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
        .context(crate::i18n::tr("Нет кадров"))?
        .parse()?;
    let seconds = v["duration"]
        .as_str()
        .or_else(|| json["format"]["duration"].as_str())
        .context(crate::i18n::tr("Нет длительности"))?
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
    let start = Instant::now();
    let info = probe(input)?;
    stage(s, crate::i18n::tr("Подсчёт"), start);
    let (ffv1, compare, nvenc) = {
        let g = s.lock().unwrap();
        (g.ffv1, g.compare, g.nvenc)
    };
    let mut copy = !ffv1;
    loop {
        let tmp = tempfile::tempdir_in(out.parent().context(crate::i18n::tr("Папка"))?)?;
        let d = tmp.path();
        let split_start = Instant::now();
        let parts = split_video(d, input, &info, chunk, copy, s);
        stage(s, crate::i18n::tr("Нарезка"), split_start);
        let plan = match parts {
            Ok(mut p) => {
                if nvenc {
                    p.mode = Mode::VideoNvenc(copy);
                }
                p
            }
            Err(e) if copy => {
                note(
                    s,
                    crate::i18n::trs(format!("Нарезка copy · {e:#} · повтор FFV1")),
                );
                copy = false;
                continue;
            }
            Err(e) => return Err(e),
        };
        note(
            s,
            crate::i18n::trs(format!(
                "{} кадров · {} частей · {:?}",
                info.frames, plan.count, plan.mode
            )),
        );
        let dispatch_start = Instant::now();
        dispatch(n, peers, &plan, d, s)?;
        stage(s, crate::i18n::tr("Очередь"), dispatch_start);
        match assemble(d, plan.count, input, &info, s) {
            Err(e) if copy => {
                note(
                    s,
                    crate::i18n::trs(format!("Проверка copy · {e:#} · повтор FFV1")),
                );
                copy = false;
                continue;
            }
            r => r?,
        }
        fs::hard_link(d.join("final.mp4"), out)?;
        let elapsed = start.elapsed().as_secs_f64();
        stage(s, crate::i18n::tr("Всего"), start);
        if compare {
            let t = Instant::now();
            run(
                ff()?
                    .args(["-protocol_whitelist", "file", "-i"])
                    .arg(input)
                    .args(["-map", "0:v:0", "-map", "0:a:0?", "-c:a", "aac"])
                    .args(encoder(nvenc))
                    .arg(d.join("mono.mp4")),
                &|| Ok(()),
            )?;
            if nvenc && !s.lock().unwrap().fallbacks.is_empty() {
                note(
                    s,
                    crate::i18n::tr(
                        "Часть фрагментов закодировал процессор, поэтому сравнение с одним ПК неточно",
                    ),
                );
            }
            note(
                s,
                crate::i18n::trs(format!(
                    "Монолит / очередь · {:.3}×",
                    t.elapsed().as_secs_f64() / elapsed
                )),
            );
            stage(s, crate::i18n::tr("Монолит"), t)
        }
        return Ok(());
    }
}
fn stage(s: &Shared, name: &str, start: Instant) {
    *s.lock().unwrap().stages.entry(name.into()).or_default() += start.elapsed().as_secs_f64();
}
fn split_video(
    d: &Path,
    input: &Path,
    info: &Info,
    chunk: u32,
    copy: bool,
    _s: &Shared,
) -> Result<Plan> {
    let count = info.frames.div_ceil(chunk);
    let mut plan = Plan {
        first: 0,
        count,
        mode: Mode::Video(copy),
    };
    plan.validate()?;
    let mut split = ff()?;
    split
        .current_dir(d)
        .args(["-protocol_whitelist", "file", "-i"])
        .arg(input)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-f",
            "segment",
            "-reset_timestamps",
            "1",
            "-c:v",
        ]);
    if copy {
        run(
            split.args([
                "copy",
                "-segment_time",
                &(chunk as f64 / info.fps).to_string(),
                "%d.mkv",
            ]),
            &|| Ok(()),
        )?;
        plan.count = fs::read_dir(d)?.count().try_into()?;
        plan.validate()?;
        let mut packets = 0u64;
        for i in 0..plan.count {
            let o = Command::new(binary("ffprobe.exe")?)
                .creation_flags(0x08000000)
                .args([
                    "-v",
                    "error",
                    "-protocol_whitelist",
                    "file",
                    "-select_streams",
                    "v:0",
                    "-count_packets",
                    "-show_entries",
                    "stream=nb_read_packets",
                    "-of",
                    "csv=p=0",
                ])
                .arg(d.join(plan.part(i)))
                .output()?;
            ensure!(o.status.success());
            packets += std::str::from_utf8(&o.stdout)?.trim().parse::<u32>()? as u64;
        }
        #[cfg(test)]
        if _s.lock().unwrap().mismatch {
            packets += 1;
        }
        ensure!(
            packets == info.frames as u64,
            "{packets} пакетов вместо {}",
            info.frames
        );
        return Ok(plan);
    }
    split.args(["ffv1", "-g", "1"]);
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
    Ok(plan)
}
fn assemble(d: &Path, count: u32, input: &Path, info: &Info, s: &Shared) -> Result<()> {
    let t = Instant::now();
    fs::write(
        d.join("parts.txt"),
        (0..count)
            .map(|i| format!("file {i}.mp4\n"))
            .collect::<String>(),
    )?;
    run(
        ff()?.current_dir(d).args([
            "-f",
            "concat",
            "-safe",
            "1",
            "-i",
            "parts.txt",
            "-c",
            "copy",
            "joined.mp4",
        ]),
        &|| Ok(()),
    )?;
    stage(s, crate::i18n::tr("Склейка"), t);
    let t = Instant::now();
    run(
        ff()?
            .current_dir(d)
            .args(["-i", "joined.mp4", "-protocol_whitelist", "file", "-i"])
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
    stage(s, crate::i18n::tr("Звук"), t);
    let t = Instant::now();
    let file = d.join("final.mp4");
    let result = probe(&file)?;
    note(
        s,
        crate::i18n::trs(format!(
            "Кадры {} → {} · длительность {:.3} → {:.3} с",
            info.frames, result.frames, info.seconds, result.seconds
        )),
    );
    ensure!(
        info.frames == result.frames
            && (info.seconds - result.seconds).abs() <= 1. / info.fps + 0.002,
        "Склейка не прошла проверку"
    );
    stage(s, crate::i18n::tr("Проверка"), t);
    Ok(())
}

#[derive(Default)]
pub struct Panel {
    ffv1: bool,
    nvenc: bool,
    compare: bool,
    render: bool,
    duplicate_render: bool,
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
            self.link = binary("bflink.exe")
                .ok()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            self.progress.lock().unwrap().finished = true;
        }
        ui.heading(crate::i18n::tr("Совместный расчёт"));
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
            ui.selectable_value(&mut self.render, false, crate::i18n::tr("Видео → H.264"));
            ui.selectable_value(&mut self.render, true, crate::i18n::tr("Рендер по кадрам"));
        });
        if self.render {
            field(ui, crate::i18n::tr("EXE на каждом ПК"), &mut self.input);
            ui.label(crate::i18n::tr("По аргументу в строке. {frame} — номер, {out} — полный путь результата. Сцена нужна на каждом ПК. Возможны повторы."));
            ui.text_edit_multiline(&mut self.args);
            field(ui, crate::i18n::tr("Расширение"), &mut self.ext);
            ui.checkbox(
                &mut self.duplicate_render,
                crate::i18n::tr("Дублировать хвост (программа может выполниться дважды)"),
            );
            field(ui, crate::i18n::tr("Новая папка результата"), &mut self.out);
            ui.horizontal(|ui| {
                ui.label(crate::i18n::tr("Первый кадр"));
                ui.add(egui::DragValue::new(&mut self.first));
                ui.label(crate::i18n::tr("Количество"));
                ui.add(egui::DragValue::new(&mut self.count).range(1..=10000));
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.label(crate::i18n::tr("Нарезка"));
                ui.radio_value(
                    &mut self.ffv1,
                    false,
                    crate::i18n::tr("Без перекодирования (меньше трафика)"),
                );
                ui.radio_value(
                    &mut self.ffv1,
                    true,
                    crate::i18n::tr("FFV1 (точно по кадрам)"),
                );
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(crate::i18n::tr("Кодер"));
                ui.radio_value(&mut self.nvenc, false, crate::i18n::tr("Процессор (x264)"));
                ui.radio_value(
                    &mut self.nvenc,
                    true,
                    crate::i18n::tr("Видеокарта NVIDIA (NVENC)"),
                );
            });
            ui.checkbox(
                &mut self.compare,
                crate::i18n::tr("Сравнить с монолитным FFmpeg"),
            );
            field(ui, crate::i18n::tr("Исходное видео CFR"), &mut self.input);
            field(ui, crate::i18n::tr("Новый MP4"), &mut self.out);
            ui.horizontal(|ui| {
                ui.label(crate::i18n::tr("Кадров в части"));
                ui.add(egui::DragValue::new(&mut self.chunk).range(1..=100000));
                ui.label(crate::i18n::tr(
                    "FFmpeg + FFprobe · нужен запас места под FFV1",
                ));
            });
        }
        let mut ids = vec![];
        ui.horizontal_wrapped(|ui| {
            for id in std::iter::once(None).chain(peers.iter().copied().map(Some)) {
                let mut on = !self.excluded.contains(&id);
                if ui
                    .checkbox(
                        &mut on,
                        id.map_or(crate::i18n::tr("Этот ПК").into(), |x| {
                            x.addr.to_string()
                        }),
                    )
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
                egui::Button::new(crate::i18n::tr("Запустить на выбранных ПК")),
            )
            .clicked()
        {
            self.progress = Shared::default();
            let s = self.progress.clone();
            {
                let mut g = s.lock().unwrap();
                g.duplicate_render = self.duplicate_render;
                g.ffv1 = self.ffv1;
                g.nvenc = self.nvenc;
                g.compare = self.compare;
            }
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
                    n.audit(&crate::i18n::trs(format!("Старт очереди · {ids:?}")))?;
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
                    Ok(()) => crate::i18n::tr("Готово").into(),
                    Err(e) => crate::i18n::trs(format!("Ошибка · {e:#}")),
                };
                note(
                    &s,
                    crate::i18n::trs(format!("{msg} · {:.2} с", start.elapsed().as_secs_f32())),
                );
                s.lock().unwrap().finished = true;
                let path = n.profile.join(format!(
                    "queue-{}.json",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                ));
                let saved = serde_json::to_vec_pretty(&*s.lock().unwrap())
                    .map_err(std::io::Error::other)
                    .and_then(|v| fs::write(&path, v));
                note(
                    &s,
                    match saved {
                        Ok(()) => path.display().to_string(),
                        Err(e) => e.to_string(),
                    },
                );
            });
        }
    }
    fn show_progress(&self, ui: &mut Ui, p: &Progress) {
        ui.add(
            egui::ProgressBar::new(p.done as f32 / p.total.max(1) as f32)
                .text(crate::i18n::trs(format!("Частей {} / {}", p.done, p.total))),
        );
        for (name, (count, t)) in &p.contributions {
            ui.label(crate::i18n::trs(format!(
                "{name} · {count} частей · {t:.2} с"
            )));
        }
        for (name, m) in &p.meters {
            ui.label(crate::i18n::trs(format!(
                "{name} · ↑ {} Б ↓ {} Б · передача {:.3} с · обработка {:.3} с",
                m.upload, m.download, m.transfer, m.work
            )));
        }
        ui.horizontal_wrapped(|ui| {
            for (name, t) in &p.stages {
                ui.label(crate::i18n::trs(format!("{name} {t:.3} с")));
            }
        });
        for line in &p.notes {
            ui.label(line);
        }
    }
    fn link_ui(&mut self, ui: &mut Ui) {
        ui.separator();
        ui.heading(crate::i18n::tr("Нейросети · BlackFox Link"));
        field(ui, crate::i18n::tr("Путь к bflink.exe"), &mut self.link);
        let found = checked(&self.link).is_ok_and(|p| {
            p.is_file()
                && p.file_name()
                    .is_some_and(|v| v.eq_ignore_ascii_case("bflink.exe"))
        });
        ui.horizontal(|ui| {
            ui.label(if found {
                crate::i18n::tr("EXE найден")
            } else {
                crate::i18n::tr("Укажите локальный bflink.exe")
            });
            let launch = ui
                .add_enabled(
                    found,
                    egui::Button::new(crate::i18n::tr("Открыть BlackFox Link")),
                )
                .clicked();
            if launch || ui.button(crate::i18n::tr("Проверить процесс")).clicked() {
                self.status = match metrics::processes() {
                    Ok(rows) if rows.iter().any(|r| r.2.eq_ignore_ascii_case("bflink.exe")) => {
                        crate::i18n::tr("Процесс запущен").into()
                    }
                    Ok(_) if launch => match Command::new(&self.link).spawn() {
                        Ok(mut child) => {
                            thread::spawn(move || {
                                let _ = child.wait();
                            });
                            crate::i18n::tr("Запуск запрошен").into()
                        }
                        Err(e) => e.to_string(),
                    },
                    Ok(_) => crate::i18n::tr("Процесс не найден").into(),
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
    let worker = |name: &str, pc| Worker {
        name: name.into(),
        pc,
        local: true,
        ..Default::default()
    };
    state.split(
        &Plan {
            mode: Mode::Video(false),
            first: 7,
            count: 3,
        },
        &[1; 3],
        vec![worker("B", 0), worker("C", 1)],
    );
    let m = Meter {
        work: 1.,
        ..Default::default()
    };
    let lost = state.take_part(0, 0.).unwrap().unwrap();
    assert_eq!(lost.0, 7);
    assert!(!state.finish(0, lost, &m, 1., Err(anyhow::anyhow!("disconnect"))));
    let mut seen = vec![];
    while let Ok(Some(part)) = state.take_part(1, 1.) {
        seen.push(part.0);
        assert!(state.finish(1, part, &m, 2., Ok(1.)));
        // Потерянная попытка больше ничего не меняет.
        assert!(!state.current(lost.0, lost.1));
    }
    assert_eq!(seen, [7, 8, 9]);
    assert_eq!(state.done, 3);
    assert_eq!(state.contributions["C"].0, 3);
    assert!(!state.contributions.contains_key("B"));
}

/// Видеокарта не справилась: часть кодирует процессор, а отчёт называет ПК и причину.
#[test]
fn nvenc_fallback_is_reported() -> Result<()> {
    if tools().is_err() {
        println!("Нет ffmpeg/ffprobe");
        return Ok(());
    }
    let base = std::env::current_dir()?.join("target");
    fs::create_dir_all(&base)?;
    let tmp = tempfile::tempdir_in(base)?;
    let d = tmp.path();
    let plan = Plan {
        first: 0,
        count: 2,
        mode: Mode::VideoNvenc(true),
    };
    for i in 0..2 {
        run(
            ff()?
                .args(["-f", "lavfi", "-i", "testsrc2=size=320x240:rate=24"])
                .args(["-frames:v", "24", "-c:v", "libx264"])
                .arg(d.join(plan.part(i))),
            &|| Ok(()),
        )?;
    }
    let codec = |p: &Path| -> Result<String> {
        let o = Command::new(binary("ffprobe.exe")?)
            .args(["-v", "error", "-show_entries", "stream=codec_name"])
            .args(["-of", "csv=p=0"])
            .arg(p)
            .output()?;
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_owned())
    };
    // Причина уже известна: видеокарту повторно не пробуем.
    let broken: Broken = Mutex::new(Some("нет видеокарты".into()));
    let (out, reason) = process(&plan, 0, d, &broken, &|| Ok(()))?;
    assert_eq!(reason.as_deref(), Some("нет видеокарты"));
    assert_eq!(codec(&out)?, "h264");
    fs::remove_file(&out)?;
    // Настоящая попытка: либо кодирует видеокарта, либо названа причина отказа.
    let broken = Broken::default();
    let (out, reason) = process(&plan, 0, d, &broken, &|| Ok(()))?;
    println!("NVENC здесь: {reason:?}");
    assert_eq!(codec(&out)?, "h264");
    assert_eq!(reason, *broken.lock().unwrap());
    fs::remove_file(&out)?;

    // Другой ПК сообщает о замене кодера по сети.
    let node = Node::start("127.0.0.1:0".parse()?, &d.join("A"))?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let std::net::SocketAddr::V4(addr) = listener.local_addr()? else {
        unreachable!()
    };
    let other = Identity::new(addr, 8)?;
    let peer = Peer {
        addr,
        key: other.key(),
    };
    let ready = d.join("ready.mp4");
    process(&plan, 1, d, &Mutex::new(Some("тест".into())), &|| Ok(()))?;
    fs::rename(d.join(plan.result(1)), &ready)?;
    let worker = thread::spawn(move || -> Result<()> {
        let mut c = other.handshake(listener.accept()?.0, None)?;
        ensure!(matches!(c.get::<Request>(65536)?, Request::VideoTools));
        c.put(&Reply::Ready)?;
        let mut c = other.handshake(listener.accept()?.0, None)?;
        ensure!(matches!(c.get::<Request>(65536)?, Request::Batch(_)));
        c.put(&Reply::Ready)?;
        while let Some((_, size)) = c.get::<Option<(u32, u64)>>(128)? {
            receive(&mut c, size, |_| Ok(()), || Ok(()))?;
            c.put(&Reply::Alive)?;
            c.put(&Reply::Output("драйвер устарел".into()))?;
            let mut f = File::open(&ready)?;
            let len = f.metadata()?.len();
            c.put(&Reply::Size(len))?;
            send_file(&mut c, &mut f, len, || Ok(()), |_, _| {})?;
        }
        Ok(())
    });
    let s = Shared::default();
    dispatch(&node, &[Some(peer)], &plan, d, &s)?;
    worker.join().unwrap()?;
    let g = s.lock().unwrap();
    assert_eq!(
        g.fallbacks[&addr.to_string()],
        (2, "драйвер устарел".to_owned())
    );
    assert!(g.notes.iter().any(|n| n.contains("драйвер устарел")));
    Ok(())
}

#[test]
fn media_loopback() -> Result<()> {
    media(false)
}
#[test]
#[ignore]
fn queue_bench() -> Result<()> {
    media(true)
}
#[cfg(test)]
fn media(big: bool) -> Result<()> {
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
                if big {
                    "testsrc2=size=1920x1080:rate=24"
                } else {
                    "testsrc2=size=640x360:rate=24"
                },
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=420",
                "-t",
                if big { "60" } else { "5" },
                "-c:v",
                "libx264",
                "-preset",
                if big { "veryfast" } else { "ultrafast" },
                "-g",
                if big { "48" } else { "20" },
            ])
            .arg(&input),
        &|| Ok(()),
    )?;
    thread::scope(|scope| -> Result<()> {
        let work = scope.spawn(|| -> Result<()> {
            let mut rows = vec![];
            for ffv1 in [false, true] {
                for (index, workers) in [&[None][..], &ids[..1], &ids[..2]].into_iter().enumerate()
                {
                    let k = workers.len();
                    let s = Shared::default();
                    let t = Instant::now();
                    let out = d.join(format!("result{index}-{ffv1}.mp4"));
                    {
                        let mut g = s.lock().unwrap();
                        g.ffv1 = ffv1;
                        g.compare = big && !ffv1 && index == 0;
                        g.mismatch = !big && !ffv1 && index == 0;
                    }
                    let r = video(&a, workers, &input, &out, if big { 120 } else { 20 }, &s);
                    println!("{k} workers {:?} {:?}", t.elapsed(), s.lock().unwrap());
                    r?;
                    assert_eq!(probe(&out)?.frames, if big { 1440 } else { 120 });
                    assert_eq!(s.lock().unwrap().contributions.len(), k);
                    if big {
                        rows.push(serde_json::to_value(&*s.lock().unwrap())?);
                        fs::create_dir_all("target/bench")?;
                        fs::write("target/bench/queue.json", serde_json::to_vec_pretty(&rows)?)?;
                    } else if !ffv1 && index == 0 {
                        assert!(
                            s.lock()
                                .unwrap()
                                .notes
                                .iter()
                                .any(|x| x.contains("пакетов вместо"))
                        );
                    }
                }
            }
            if big {
                return Ok(());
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
            // The slow peer completes even if its duplicate has already won.
            let mut elapsed = vec![];
            for duplicate in [false, true] {
                let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
                let std::net::SocketAddr::V4(addr) = listener.local_addr()? else {
                    unreachable!()
                };
                let slow = Identity::new(addr, 8)?;
                let peer = Peer {
                    addr,
                    key: slow.key(),
                };
                let worker = thread::spawn(move || -> Result<u32> {
                    let mut c = slow.handshake(listener.accept()?.0, None)?;
                    ensure!(matches!(c.get::<Request>(65536)?, Request::Batch(_)));
                    c.put(&Reply::Ready)?;
                    let (i, _) = c.get::<Option<(u32, u64)>>(128)?.context("Нет части")?;
                    for _ in 0..4 {
                        thread::sleep(Duration::from_secs(2));
                        c.put(&Reply::Alive)?;
                    }
                    c.put(&Reply::Size(4))?;
                    c.send(b"late")?;
                    c.send(&[])?;
                    Ok(i)
                });
                let tmp = tempfile::tempdir_in(d)?;
                let state = Shared::default();
                state.lock().unwrap().duplicate_render = duplicate;
                let now = Instant::now();
                dispatch(
                    &a,
                    &[Some(peer), None],
                    &Plan {
                        count: 2,
                        ..p.clone()
                    },
                    tmp.path(),
                    &state,
                )?;
                elapsed.push(now.elapsed().as_secs_f64());
                let i = worker.join().unwrap()?;
                let data = fs::read(tmp.path().join(p.result(i)))?;
                assert_eq!(data.starts_with(b"\x89PNG"), duplicate);
                assert_eq!(data == b"late", !duplicate);
                assert_eq!(state.lock().unwrap().done, 2);
            }
            println!("Tail {elapsed:?}");
            assert!(elapsed[1] < elapsed[0]);
            fs::create_dir_all("target/bench")?;
            fs::write("target/bench/tail.json", serde_json::to_vec(&elapsed)?)?;
            // A silent peer does not renew its lease.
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
                thread::sleep(Duration::from_secs(12));
                Ok(i)
            });
            let retry = Shared::default();
            let p = Plan { first: 30, ..p };
            let time = Instant::now();
            dispatch(&a, &[Some(peer), None], &p, d, &retry)?;
            println!("Lease {:?}", time.elapsed());
            fs::write(
                "target/bench/lease.json",
                serde_json::to_vec(&time.elapsed().as_secs_f64())?,
            )?;
            assert!(time.elapsed().as_secs() < 15);
            let lost = disconnect.join().unwrap()?;
            let stats = retry.lock().unwrap();
            println!("Disconnect · {lost} · {stats:?}");
            assert_eq!(stats.contributions["Этот ПК"].0, 6);
            assert!(stats.notes.iter().any(|n| n.contains("аренда истекла")));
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
