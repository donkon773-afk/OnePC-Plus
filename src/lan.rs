//! Одна очередь частей на несколько ПК. Каждый ПК, включая этот, берёт следующую часть,
//! когда освободился; кому её отдать, решает расчётное время окончания: скорость ПК,
//! скорость канала, объём входа и результата. ПК, который только задержит задание, не
//! получает ничего. У каждой выдачи свой номер попытки: часть пропавшего ПК возвращается
//! в очередь, а его опоздавший результат не принимается.
//!
//! Модуль не знает ни о сети, ни о часах: время приходит параметром в секундах, поэтому
//! поведение очереди проверяется моделированием без ожидания.
use crate::metrics::Stats;
use serde::{Deserialize, Serialize};

/// Канал между этим ПК и исполнителем: байт/с туда и обратно, задержка туда-обратно в секундах.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub up: f64,
    pub down: f64,
    pub rtt: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Piece {
    /// Объём расчёта в условных единицах: кадры, байты, файлы — одинаково для всех частей.
    pub work: f64,
    /// Сколько байт надо передать исполнителю именно для этой части.
    pub input: u64,
    /// Размер результата; None — неизвестен до первых готовых частей.
    pub output: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct Worker {
    pub name: String,
    /// Номер ПК: у одного ПК может быть несколько исполнителей.
    pub pc: usize,
    /// Этот ПК: передавать ничего не нужно.
    pub local: bool,
    pub link: Option<Link>,
    /// Скорость относительно других ПК; масштаб уточняется по первым готовым частям.
    pub prior: Option<f64>,
    /// Скорость в единицах работы в секунду, если она известна заранее.
    pub rate: Option<f64>,
}

/// Сколько на самом деле заняла часть.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sample {
    pub work_secs: f64,
    pub sent: u64,
    pub send_secs: f64,
    pub received: u64,
    pub receive_secs: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Take {
    Piece {
        index: usize,
        attempt: u64,
        /// Повтор затянувшейся части другого ПК: засчитывается первый готовый результат.
        duplicate: bool,
    },
    /// Сейчас этому исполнителю брать нечего или невыгодно.
    Wait,
    /// Задание закончено или провалено.
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Часть вернулась в очередь.
    Requeued,
    /// Другая попытка той же части ещё идёт.
    StillRunning,
    /// Попытки кончились, задание провалено.
    GaveUp,
    /// Попытка уже не действовала.
    Stale,
}

#[derive(Clone, Copy, Debug)]
struct Lease {
    worker: usize,
    attempt: u64,
    start: f64,
}
#[derive(Clone, Debug)]
enum Phase {
    Pending,
    Running(Vec<Lease>),
    Done,
}
#[derive(Clone, Debug)]
struct State {
    piece: Piece,
    phase: Phase,
    failures: u32,
    /// ПК, у которых часть не получилась: по возможности её возьмёт другой. Именно ПК, а не
    /// исполнители: на соседнем месте того же ПК программа сломается так же.
    avoid: Vec<usize>,
}
/// Накопленные объём и время: средняя скорость без хранения всех замеров.
#[derive(Clone, Copy, Debug, Default)]
struct Sum {
    amount: f64,
    secs: f64,
}
impl Sum {
    fn add(&mut self, amount: f64, secs: f64) {
        self.amount += amount;
        self.secs += secs;
    }
    fn rate(&self) -> Option<f64> {
        (self.amount > 0. && self.secs > 0.).then(|| self.amount / self.secs)
    }
}
#[derive(Clone, Debug, Default)]
struct Track {
    work: Sum,
    up: Sum,
    down: Sum,
    /// Число частей и время, которое ушло у них не на расчёт и не на крупные передачи:
    /// задержка сети, запись на диск, запуск программы.
    fixed: Sum,
    sent: u64,
    received: u64,
    /// То же для попыток без результата: в оценку размера результата они не входят, а в
    /// предел передачи и в показ — входят.
    wasted: (u64, u64),
    done: u32,
    /// Часть, данные которой идут по сети. Если её успел сделать другой, попытка уже не
    /// действует, но передача кончится не сразу и предел занимает по-прежнему.
    flight: Option<usize>,
    /// Общий вход задания уже у этого ПК.
    primed: bool,
    /// Почему ПК сейчас не берёт части; он ещё может вернуться.
    gone: Option<String>,
    /// Первый и последний отказ подряд, потому что ПК занят своим делом.
    refused: Option<(f64, f64)>,
    /// Исполнитель закончил работу и не вернётся.
    left: bool,
}

/// Счётчики исполнителя для показа.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Tally {
    pub done: u32,
    pub running: u32,
    pub sent: u64,
    pub received: u64,
    pub work_secs: f64,
    pub transfer_secs: f64,
}

/// Повтор хвоста не раньше, чем часть выполняется столько секунд.
const TAIL_SECS: f64 = 5.;
/// Пока скорость расчёта неизвестна никому, часть с такой долгой передачей по сети
/// вслепую не отдаётся.
const BLIND_SECS: f64 = 3.;
/// Сколько часть, которая не получилась на одном ПК, ждёт другой, занятый игрой или
/// работающий от батареи. Потом её повторяет первый: иначе задание не кончилось бы никогда.
const PATIENCE_SECS: f64 = 300.;
/// Отказы с большим промежутком — это уже не одно и то же занятие.
const REFUSAL_GAP_SECS: f64 = 60.;
/// Мелкие передачи меряют задержку, а не скорость канала.
const SMALL: u64 = 256 * 1024;
/// Скорость ещё не замеренного канала, байт/с: предположение нужно только до первой
/// крупной части, она даст настоящий замер.
const GUESS: f64 = 10e6;

#[derive(Clone, Debug)]
pub struct Queue {
    pieces: Vec<State>,
    workers: Vec<Worker>,
    tracks: Vec<Track>,
    next: u64,
    /// Вход, который каждый удалённый ПК получает один раз.
    shared: u64,
    /// Сколько байт задание может передать по общему каналу.
    budget: Option<u64>,
    retries: u32,
    duplicate: bool,
    durations: Vec<f64>,
    done: usize,
    late: u32,
    failed: Option<String>,
}

impl Queue {
    pub fn new(pieces: Vec<Piece>, workers: Vec<Worker>) -> Self {
        Self {
            pieces: pieces
                .into_iter()
                .map(|piece| State {
                    piece,
                    phase: Phase::Pending,
                    failures: 0,
                    avoid: vec![],
                })
                .collect(),
            tracks: vec![Track::default(); workers.len()],
            workers,
            next: 1,
            shared: 0,
            budget: None,
            retries: u32::MAX,
            duplicate: true,
            durations: vec![],
            done: 0,
            late: 0,
            failed: None,
        }
    }
    /// Общий вход для всех частей: передаётся каждому удалённому ПК один раз.
    pub fn shared(mut self, bytes: u64) -> Self {
        self.shared = bytes;
        self
    }
    pub fn budget(mut self, bytes: Option<u64>) -> Self {
        self.budget = bytes;
        self
    }
    /// Сколько раз часть может закончиться ошибкой программы, прежде чем задание провалится.
    pub fn retries(mut self, n: u32) -> Self {
        self.retries = n;
        self
    }
    /// Можно ли выполнять часть дважды, если она затянулась на другом ПК.
    pub fn duplicate(mut self, on: bool) -> Self {
        self.duplicate = on;
        self
    }

    pub fn total(&self) -> usize {
        self.pieces.len()
    }
    pub fn done(&self) -> usize {
        self.done
    }
    pub fn finished(&self) -> bool {
        self.done == self.pieces.len()
    }
    pub fn failed(&self) -> Option<&str> {
        self.failed.as_deref()
    }
    /// Сколько результатов пришло после того, как их попытка перестала действовать.
    #[cfg(test)]
    pub fn late(&self) -> u32 {
        self.late
    }
    pub fn worker(&self, w: usize) -> &Worker {
        &self.workers[w]
    }
    pub fn len_workers(&self) -> usize {
        self.workers.len()
    }
    pub fn abort(&mut self, reason: String) {
        self.failed.get_or_insert(reason);
    }
    /// Действует ли ещё эта попытка.
    pub fn current(&self, index: usize, attempt: u64) -> bool {
        matches!(&self.pieces[index].phase, Phase::Running(l) if l.iter().any(|l| l.attempt == attempt))
    }
    pub fn tally(&self, w: usize) -> Tally {
        let t = &self.tracks[w];
        Tally {
            done: t.done,
            running: self.lease(w).is_some() as u32,
            sent: t.sent + t.wasted.0,
            received: t.received + t.wasted.1,
            work_secs: t.work.secs,
            transfer_secs: t.up.secs + t.down.secs,
        }
    }
    pub fn gone(&self, w: usize) -> Option<&str> {
        self.tracks[w].gone.as_deref()
    }
    /// Части, которые сейчас выполняются: номер, исполнитель, сколько секунд.
    pub fn running(&self, now: f64) -> Vec<(usize, usize, f64)> {
        self.pieces
            .iter()
            .enumerate()
            .filter_map(|(i, s)| match &s.phase {
                Phase::Running(l) => Some(l.iter().map(move |l| (i, l.worker, now - l.start))),
                _ => None,
            })
            .flatten()
            .collect()
    }
    fn lease(&self, w: usize) -> Option<(usize, Lease)> {
        self.pieces
            .iter()
            .enumerate()
            .find_map(|(i, s)| match &s.phase {
                Phase::Running(l) => l.iter().find(|l| l.worker == w).map(|l| (i, *l)),
                _ => None,
            })
    }

    /// Единиц работы в секунду: собственный замер, замер того же ПК, заранее известная
    /// скорость, а без них — пересчёт через относительную скорость.
    fn rate(&self, w: usize) -> Option<f64> {
        let me = &self.workers[w];
        let mut own = Sum::default();
        for (t, o) in self.tracks.iter().zip(&self.workers) {
            if o.pc == me.pc {
                own.add(t.work.amount, t.work.secs);
            }
        }
        if let Some(r) = own.rate().or(me.rate) {
            return Some(r);
        }
        let known = |scaled: bool| {
            let mut sum = (0., 0.);
            for (t, o) in self.tracks.iter().zip(&self.workers) {
                let Some(r) = t.work.rate().or(o.rate) else {
                    continue;
                };
                match o.prior.filter(|p| *p > 0.) {
                    Some(p) if scaled => sum = (sum.0 + r / p, sum.1 + 1.),
                    None if scaled => {}
                    _ => sum = (sum.0 + r, sum.1 + 1.),
                }
            }
            (sum.1 > 0.).then(|| sum.0 / sum.1)
        };
        // Нет относительной скорости хотя бы у одной стороны — считаем ПК равным остальным:
        // первая же его часть даст настоящий замер.
        me.prior
            .filter(|p| *p > 0.)
            .and_then(|p| known(true).map(|scale| scale * p))
            .or_else(|| known(false))
    }
    fn link(&self, w: usize) -> Option<Link> {
        let t = &self.tracks[w];
        let base = self.workers[w].link;
        let up = t.up.rate().or(base.map(|l| l.up));
        let down = t.down.rate().or(base.map(|l| l.down));
        Some(Link {
            up: up.or(down).filter(|v| *v > 0.)?,
            down: down.filter(|v| *v > 0.).or(up)?,
            rtt: base.map_or(0., |l| l.rtt),
        })
    }
    /// Ожидаемый размер результата: объявленный или по средней доле у готовых частей.
    fn output(&self, piece: &Piece) -> u64 {
        piece.output.unwrap_or_else(|| {
            let (bytes, work) = self.tracks.iter().fold((0., 0.), |a, t| {
                (
                    a.0 + t.received as f64,
                    a.1 + if t.received > 0 { t.work.amount } else { 0. },
                )
            });
            if work > 0. {
                (bytes / work * piece.work) as u64
            } else {
                0
            }
        })
    }
    fn upload(&self, w: usize, piece: &Piece) -> u64 {
        if self.workers[w].local {
            return 0;
        }
        piece.input
            + if self.tracks[w].primed {
                0
            } else {
                self.shared
            }
    }
    /// Секунды на всё, кроме расчёта; None — скорость канала неизвестна.
    fn transfer(&self, w: usize, piece: &Piece) -> Option<f64> {
        let f = &self.tracks[w].fixed;
        let fixed = (f.amount > 0.).then(|| f.secs / f.amount);
        if self.workers[w].local {
            return Some(fixed.unwrap_or(0.));
        }
        let (up, down) = (self.upload(w, piece) as f64, self.output(piece) as f64);
        match self.link(w) {
            Some(l) => Some(up / l.up + down / l.down + fixed.unwrap_or(2. * l.rtt)),
            // Опоздавший результат скорость расчёта уже показал, а постоянную задержку — нет.
            None => fixed
                .or_else(|| (self.tracks[w].work.secs > 0.).then_some(0.))
                .map(|f| f + (up + down) / GUESS),
        }
    }
    fn cost(&self, w: usize, piece: &Piece) -> Option<f64> {
        Some(self.transfer(w, piece)? + piece.work / self.rate(w)?)
    }
    /// Сколько байт задание уже передало по сети.
    fn spent(&self) -> u64 {
        self.tracks
            .iter()
            .map(|t| t.sent + t.received + t.wasted.0 + t.wasted.1)
            .sum()
    }
    /// Сколько уже передано и сколько ещё передадут начатые попытки.
    fn committed(&self) -> u64 {
        let reserved: u64 = (0..self.workers.len())
            .filter(|&w| !self.workers[w].local)
            .filter_map(|w| Some((w, &self.pieces[self.tracks[w].flight?].piece)))
            .map(|(w, piece)| self.upload(w, piece) + self.output(piece))
            .sum();
        self.spent() + reserved
    }
    /// Хватит ли предела передачи, если `used` байт уже заняты.
    fn affordable(&self, w: usize, piece: &Piece, used: u64) -> bool {
        self.workers[w].local
            || self
                .budget
                .is_none_or(|max| used + self.upload(w, piece) + self.output(piece) <= max)
    }
    /// Подходит ли часть исполнителю. ПК, у которого она не получилась, повторяет её, только
    /// когда отдать её больше некому. Тот, кто подключается, ждёт владельца или занят
    /// недолго, ещё может её сделать.
    fn suits(&self, o: usize, i: usize, now: f64) -> bool {
        let s = &self.pieces[i];
        let failed = |k: usize| s.avoid.contains(&self.workers[k].pc);
        let spent = self.spent();
        let useless = |k: usize| {
            self.tracks[k].left || self.stuck(k, now) || !self.affordable(k, &s.piece, spent)
        };
        self.affordable(o, &s.piece, self.committed())
            && (!failed(o) || (0..self.workers.len()).all(|k| failed(k) || useless(k)))
    }
    /// ПК уже несколько минут подряд отказывается от частей.
    fn stuck(&self, w: usize, now: f64) -> bool {
        (self.tracks[w].refused).is_some_and(|(first, last)| {
            now - first > PATIENCE_SECS && now - last <= REFUSAL_GAP_SECS
        })
    }
    fn active(&self, w: usize) -> bool {
        self.tracks[w].gone.is_none() && !self.tracks[w].left
    }
    fn median(&self) -> f64 {
        let mut times = self.durations.clone();
        times.sort_unstable_by(f64::total_cmp);
        if times.is_empty() {
            0.
        } else {
            (times[times.len() / 2] + times[(times.len() - 1) / 2]) * 0.5
        }
    }
    /// Когда освободится другой исполнитель.
    fn free_in(&self, w: usize, now: f64) -> f64 {
        self.lease(w).map_or(0., |(i, l)| {
            self.cost(w, &self.pieces[i].piece)
                .map_or(0., |c| (c - (now - l.start)).max(0.))
        })
    }

    pub fn take(&mut self, w: usize, now: f64) -> Take {
        if self.finished() || self.failed.is_some() {
            return Take::Stop;
        }
        if !self.active(w) {
            return Take::Wait;
        }
        let pending: Vec<usize> = (0..self.pieces.len())
            .filter(|&i| matches!(self.pieces[i].phase, Phase::Pending))
            .collect();
        if pending.is_empty() {
            return self.tail(w, now);
        }
        let others: Vec<usize> = (0..self.workers.len())
            .filter(|&o| o != w && self.active(o))
            .collect();
        let suits = |o: usize, i: usize| self.suits(o, i, now);
        let mut open: Vec<usize> = pending.iter().copied().filter(|&i| suits(w, i)).collect();
        if open.is_empty() {
            // Лимит трафика исчерпан, а считать на месте некому, даже среди тех, кто ещё
            // вернётся: ждать бесполезно. Оборванная передача займёт меньше обещанного,
            // поэтому сначала должны кончиться все попытки.
            let running = self.tracks.iter().any(|t| t.flight.is_some())
                || self
                    .pieces
                    .iter()
                    .any(|s| matches!(s.phase, Phase::Running(_)));
            let nobody =
                |i: usize| (0..self.workers.len()).all(|o| self.tracks[o].left || !suits(o, i));
            if !running && pending.iter().all(|&i| nobody(i)) {
                self.abort(crate::i18n::tr("Лимит передачи по сети исчерпан").into());
                return Take::Stop;
            }
            return Take::Wait;
        }
        let first = self.tracks[w].done == 0 && self.tracks[w].work.secs == 0.;
        let index =
            if self.rate(w).is_none() || self.transfer(w, &self.pieces[open[0]].piece).is_none() {
                // Скорости ещё не известны: каждому — одна пробная часть, но не через канал,
                // по которому одна только передача займёт заметное время.
                let slow = |o: usize| {
                    self.transfer(o, &self.pieces[open[0]].piece)
                        .is_some_and(|t| t > BLIND_SECS)
                };
                // Ждать стоит только того, кому эта часть подходит: иначе ждали бы все.
                if !first || (slow(w) && others.iter().any(|&o| suits(o, open[0]) && !slow(o))) {
                    return Take::Wait;
                }
                open[0]
            } else {
                let rest = self.finish_without(&others, &pending, now);
                let free: Vec<f64> = others.iter().map(|&o| self.free_in(o, now)).collect();
                // Относительная выгода этого ПК по сравнению с лучшим из остальных: удалённому
                // достаются части с малой передачей, этому ПК — с большой.
                let mut best: Option<(f64, f64, usize)> = None;
                open.sort_unstable();
                for i in open {
                    let piece = &self.pieces[i].piece;
                    let Some(mine) = self.cost(w, piece) else {
                        continue;
                    };
                    let mut soonest = f64::INFINITY;
                    let mut cheapest = f64::INFINITY;
                    for (&o, free) in others.iter().zip(&free) {
                        if suits(o, i)
                            && let Some(c) = self.cost(o, piece)
                        {
                            soonest = soonest.min(free + c);
                            cheapest = cheapest.min(c);
                        }
                    }
                    if mine > soonest.max(rest) {
                        continue;
                    }
                    let ratio = if cheapest.is_finite() {
                        mine / cheapest
                    } else {
                        0.
                    };
                    let better = best.is_none_or(|(r, c, _)| {
                        ratio < r * 0.999 - 1e-9
                            || (ratio <= r * 1.001 + 1e-9 && mine > c * 1.001 + 1e-9)
                    });
                    if better {
                        best = Some((ratio, mine, i));
                    }
                }
                match best {
                    Some((_, _, i)) => i,
                    None => return Take::Wait,
                }
            };
        let attempt = self.start(w, index, now);
        Take::Piece {
            index,
            attempt,
            duplicate: false,
        }
    }
    /// Через сколько секунд остальные закончат всё без этого исполнителя.
    fn finish_without(&self, others: &[usize], pending: &[usize], now: f64) -> f64 {
        let mut crew: Vec<(f64, f64)> = others
            .iter()
            .filter_map(|&o| {
                let mut sum = 0.;
                for &i in pending {
                    sum += self.cost(o, &self.pieces[i].piece)?;
                }
                Some((self.free_in(o, now), sum / pending.len() as f64))
            })
            .filter(|c| c.1 > 0.)
            .collect();
        if crew.is_empty() {
            return f64::INFINITY;
        }
        crew.sort_by(|a, b| a.0.total_cmp(&b.0));
        // Уровень, до которого заполнятся все свободные исполнители.
        let mut need = pending.len() as f64;
        let mut speed = 0.;
        let mut level = crew[0].0;
        for (k, &(free, each)) in crew.iter().enumerate() {
            let filled = (free - level) * speed;
            if k > 0 && filled >= need {
                break;
            }
            if k > 0 {
                need -= filled;
            }
            level = free;
            speed += 1. / each;
        }
        level += need / speed;
        crew.iter().fold(level, |a, c| a.max(c.0))
    }
    fn tail(&mut self, w: usize, now: f64) -> Take {
        if !self.duplicate {
            return Take::Wait;
        }
        let limit = (1.5 * self.median()).max(TAIL_SECS);
        let committed = self.committed();
        let found = (0..self.pieces.len()).find(|&i| {
            let s = &self.pieces[i];
            let Phase::Running(l) = &s.phase else {
                return false;
            };
            let [l] = l[..] else { return false };
            if self.workers[l.worker].pc == self.workers[w].pc
                || s.avoid.contains(&self.workers[w].pc)
                || !self.affordable(w, &s.piece, committed)
            {
                return false;
            }
            let mine = self.cost(w, &s.piece);
            let left = self
                .cost(l.worker, &s.piece)
                .map(|c| c - (now - l.start))
                .filter(|_| {
                    self.tracks[l.worker].done > 0 || self.workers[l.worker].rate.is_some()
                });
            now - l.start > limit
                || matches!((mine, left), (Some(m), Some(left)) if left > 1.5 * m + 1.)
        });
        let Some(index) = found else {
            return Take::Wait;
        };
        let attempt = self.start(w, index, now);
        Take::Piece {
            index,
            attempt,
            duplicate: true,
        }
    }
    fn start(&mut self, worker: usize, index: usize, now: f64) -> u64 {
        let attempt = self.next;
        self.next += 1;
        self.tracks[worker].flight = Some(index);
        let lease = Lease {
            worker,
            attempt,
            start: now,
        };
        match &mut self.pieces[index].phase {
            Phase::Running(l) => l.push(lease),
            p => *p = Phase::Running(vec![lease]),
        }
        attempt
    }
    /// Учитывает передачу и скорость: замер верен и для опоздавшего результата.
    fn learn(&mut self, w: usize, index: usize, s: &Sample) {
        let work = self.pieces[index].piece.work;
        let t = &mut self.tracks[w];
        t.flight = None;
        t.sent += s.sent;
        t.received += s.received;
        if s.work_secs > 0. {
            t.work.add(work, s.work_secs);
        }
        if s.sent >= SMALL {
            t.up.add(s.sent as f64, s.send_secs);
        }
        if s.received >= SMALL {
            t.down.add(s.received as f64, s.receive_secs);
        }
    }
    /// Передача попытки, которая не дала результата: по сети она прошла так же, и общий вход,
    /// если он доехал целиком, остаётся у ПК до конца сеанса. Нужна после каждой такой попытки.
    pub fn charge(&mut self, w: usize, s: &Sample) {
        let t = &mut self.tracks[w];
        t.flight = None;
        t.wasted.0 += s.sent;
        t.wasted.1 += s.received;
        t.primed |= self.shared > 0 && s.sent >= self.shared;
    }
    /// Результат попытки. false — попытка уже не действует, результат надо отбросить.
    pub fn complete(&mut self, index: usize, attempt: u64, w: usize, s: Sample, now: f64) -> bool {
        self.learn(w, index, &s);
        self.tracks[w].primed = true;
        let start = match &self.pieces[index].phase {
            Phase::Running(l) => l.iter().find(|l| l.attempt == attempt).map(|l| l.start),
            _ => None,
        };
        let Some(start) = start else {
            self.late += 1;
            return false;
        };
        self.pieces[index].phase = Phase::Done;
        self.done += 1;
        self.tracks[w].done += 1;
        self.tracks[w].refused = None;
        let mut fixed = now - start - s.work_secs;
        for (bytes, secs) in [(s.sent, s.send_secs), (s.received, s.receive_secs)] {
            if bytes >= SMALL {
                fixed -= secs;
            }
        }
        self.tracks[w].fixed.add(1., fixed.max(0.));
        self.durations.push(now - start);
        true
    }
    fn release(&mut self, index: usize, attempt: u64) -> Outcome {
        let s = &mut self.pieces[index];
        let Phase::Running(l) = &mut s.phase else {
            return Outcome::Stale;
        };
        let before = l.len();
        l.retain(|l| l.attempt != attempt);
        if l.len() == before {
            return Outcome::Stale;
        }
        if l.is_empty() {
            s.phase = Phase::Pending;
            return Outcome::Requeued;
        }
        Outcome::StillRunning
    }
    /// Программа не справилась с частью: её возьмёт другой ПК, а после `retries` ошибок
    /// задание останавливается.
    pub fn fail(&mut self, index: usize, attempt: u64, w: usize, reason: &str) -> Outcome {
        let out = self.release(index, attempt);
        if out == Outcome::Stale {
            return out;
        }
        let pc = self.workers[w].pc;
        let s = &mut self.pieces[index];
        s.failures += 1;
        if !s.avoid.contains(&pc) {
            s.avoid.push(pc);
        }
        if out == Outcome::Requeued && s.failures > self.retries {
            self.abort(reason.into());
            return Outcome::GaveUp;
        }
        out
    }
    /// Исполнитель отдаёт часть обратно не по её вине (занят, пауза).
    pub fn put_back(&mut self, index: usize, attempt: u64) -> Outcome {
        self.release(index, attempt)
    }
    /// ПК занят и пока не берёт части. Сеанс с ним открыт, поэтому общий вход у него остаётся.
    pub fn pause(&mut self, w: usize, reason: &str, now: f64) {
        self.tracks[w].gone = Some(reason.into());
        let refused = &mut self.tracks[w].refused;
        let same = refused.filter(|(_, last)| now - last <= REFUSAL_GAP_SECS);
        *refused = Some((same.map_or(now, |(first, _)| first), now));
    }
    /// ПК пропал: его часть возвращается в очередь, новых он не получает.
    pub fn lost(&mut self, w: usize, reason: &str) -> Option<(usize, Outcome)> {
        self.tracks[w].gone = Some(reason.into());
        self.tracks[w].refused = None;
        self.tracks[w].primed = false;
        self.tracks[w].flight = None;
        let (i, l) = self.lease(w)?;
        Some((i, self.release(i, l.attempt)))
    }
    /// Исполнитель закончил работу насовсем: ждать его возвращения больше незачем.
    pub fn leave(&mut self, w: usize) {
        self.tracks[w].left = true;
    }
    pub fn revive(&mut self, w: usize) {
        self.tracks[w].gone = None;
    }

    /// Сколько ещё осталось, по измеренным скоростям. Неизвестно, пока какую-то часть может
    /// сделать только ПК, который сейчас занят.
    pub fn eta(&self, now: f64) -> Option<f64> {
        let pending: Vec<usize> = (0..self.pieces.len())
            .filter(|&i| matches!(self.pieces[i].phase, Phase::Pending))
            .collect();
        let crew: Vec<usize> = (0..self.workers.len())
            .filter(|&w| self.active(w))
            .collect();
        if pending.is_empty() {
            return Some(
                crew.iter()
                    .fold(0., |a: f64, &w| a.max(self.free_in(w, now))),
            );
        }
        if !(pending.iter()).all(|&i| crew.iter().any(|&w| self.suits(w, i, now))) {
            return None;
        }
        Some(self.finish_without(&crew, &pending, now)).filter(|t| t.is_finite())
    }
    /// Лучший ПК и время, за которое он сделал бы всё задание один. Считается только по
    /// тем ПК, чья скорость измерена в этом задании: иначе сравнение было бы догадкой.
    pub fn best_single(&self) -> Option<(usize, f64)> {
        let mut best: Option<(usize, f64)> = None;
        for w in 0..self.workers.len() {
            let pc = self.workers[w].pc;
            let slots = self.workers.iter().filter(|o| o.pc == pc).count().max(1);
            let measured = self
                .tracks
                .iter()
                .zip(&self.workers)
                .any(|(t, o)| o.pc == pc && t.done > 0);
            if !measured {
                continue;
            }
            let shared = if self.workers[w].local {
                0.
            } else {
                self.link(w).map_or(0., |l| self.shared as f64 / l.up)
            };
            let total = self.pieces.iter().try_fold(0., |a, s| {
                let mut each = self.cost(w, &s.piece)?;
                if !self.tracks[w].primed {
                    each -= shared;
                }
                Some(a + each)
            });
            let Some(total) = total else { continue };
            let secs = total / slots as f64 + shared;
            if best.is_none_or(|b| secs < b.1) {
                best = Some((w, secs));
            }
        }
        best
    }
}

/// Относительная скорость ПК на одной шкале. Если хоть у одного узла старая версия без
/// многопоточного замера, для всех берётся общий для версий показатель: сравнивать
/// многопоточный замер одного узла с однопоточным другого нельзя.
pub fn priors(stats: &[Option<Stats>]) -> Vec<Option<f64>> {
    let idle = |s: &Stats| (1. - f64::from(s.load.clamp(0., 100.)) / 100.).max(0.1);
    let known: Vec<&Stats> = stats.iter().flatten().collect();
    let multi = !known.is_empty() && known.iter().all(|s| s.profile.speed.multi().is_some());
    stats
        .iter()
        .map(|s| {
            let s = s.as_ref()?;
            let speed = &s.profile.speed;
            let v = if multi {
                f64::from(speed.multi()?)
            } else if speed.measured_at > 0 {
                f64::from(speed.factor()) * s.cores.len().max(1) as f64
            } else {
                return None;
            };
            Some(v * idle(s))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: f64 = 1e6;

    fn worker(name: &str, pc: usize, link: Option<Link>) -> Worker {
        Worker {
            name: name.into(),
            pc,
            local: link.is_none(),
            link,
            ..Default::default()
        }
    }
    fn pieces(n: usize, input: u64) -> Vec<Piece> {
        vec![
            Piece {
                work: 1.,
                input,
                output: Some(0),
            };
            n
        ]
    }
    fn lan(up: f64) -> Option<Link> {
        Some(Link {
            up: up * MB,
            down: up * MB,
            rtt: 0.001,
        })
    }

    /// Моделирование: настоящие скорости исполнителей (частей в секунду) и время смерти.
    /// Возвращает время окончания и число частей по исполнителям.
    fn simulate(q: &mut Queue, speed: &[f64], dies: &[Option<f64>]) -> (f64, Vec<u32>) {
        let mut now = 0.;
        // Исполнитель → когда закончит, часть, попытка.
        let mut busy: Vec<Option<(f64, usize, u64)>> = vec![None; speed.len()];
        let mut dead = vec![false; speed.len()];
        for _ in 0..1_000_000 {
            for w in 0..speed.len() {
                if !dead[w] && dies[w].is_some_and(|t| now >= t) {
                    dead[w] = true;
                    busy[w] = None;
                    q.lost(w, "нет связи");
                }
                if dead[w] || busy[w].is_some() {
                    continue;
                }
                if let Take::Piece { index, attempt, .. } = q.take(w, now) {
                    let work = q.pieces[index].piece.work / speed[w];
                    let net = q.workers[w].link.map_or(0., |l| {
                        q.pieces[index].piece.input as f64 / l.up + 2. * l.rtt
                    });
                    busy[w] = Some((now + work + net, index, attempt));
                }
            }
            if q.finished() || q.failed().is_some() {
                break;
            }
            // Часы идут до ближайшего события, но не больше чем на 50 мс: простаивающие
            // исполнители спрашивают работу повторно.
            let next = busy
                .iter()
                .flatten()
                .map(|b| b.0)
                .fold(now + 0.05, f64::min);
            now = next.max(now + 1e-6);
            for w in 0..speed.len() {
                if let Some((end, index, attempt)) = busy[w]
                    && end <= now
                {
                    busy[w] = None;
                    let input = q.pieces[index].piece.input;
                    let sample = Sample {
                        work_secs: q.pieces[index].piece.work / speed[w],
                        sent: if q.workers[w].local { 0 } else { input },
                        send_secs: q.workers[w].link.map_or(0., |l| input as f64 / l.up),
                        ..Default::default()
                    };
                    q.complete(index, attempt, w, sample, now);
                }
            }
        }
        (now, (0..speed.len()).map(|w| q.tally(w).done).collect())
    }

    #[test]
    fn three_speeds_share_by_speed() {
        // Моделирование: ПК в 1, 2 и 4 раза быстрее, быстрая сеть, 70 частей.
        let crew = vec![
            worker("A", 0, None),
            worker("B", 1, lan(110.)),
            worker("C", 2, lan(110.)),
        ];
        let mut q = Queue::new(pieces(70, 1_000_000), crew);
        let (time, done) = simulate(&mut q, &[1., 2., 4.], &[None; 3]);
        println!("Моделирование · {time:.2} с · {done:?}");
        assert!(q.finished());
        assert!(done[2] > done[1] && done[1] > done[0], "{done:?}");
        // Идеал — 70 / 7 = 10 с; одному лучшему ПК нужно не меньше 17,5 с.
        assert!(time < 11.5, "{time}");
        let (w, single) = q.best_single().unwrap();
        assert_eq!(w, 2);
        assert!((17.5..19.).contains(&single), "{single}");
    }

    #[test]
    fn slow_link_gets_nothing_when_it_only_delays() {
        // Моделирование: второй ПК вдвое быстрее, но одна часть едет к нему 40 с.
        let crew = vec![worker("A", 0, None), worker("B", 1, lan(1.))];
        let mut q = Queue::new(pieces(12, 40_000_000), crew);
        let (time, done) = simulate(&mut q, &[1., 2.], &[None; 2]);
        println!("Моделирование · медленный канал · {time:.2} с · {done:?}");
        assert_eq!(done, [12, 0]);
        assert!(time < 12.1, "{time}");
        // Тот же ПК на длинном задании полезен: 400 частей он успевает разгрузить.
        let crew = vec![worker("A", 0, None), worker("B", 1, lan(1.))];
        let mut q = Queue::new(pieces(400, 40_000_000), crew);
        let (time, done) = simulate(&mut q, &[1., 2.], &[None; 2]);
        assert!(done[1] >= 8, "{done:?}");
        assert!(time < 392., "{time}");
    }

    #[test]
    fn unmeasured_link_with_tiny_files_is_still_used() {
        // Моделирование: канал никто не замерял, а по мелким файлам его скорость не узнать.
        let mut crew = vec![worker("A", 0, None), worker("B", 1, None)];
        crew[1].local = false;
        let mut q = Queue::new(pieces(30, 500), crew);
        let (time, done) = simulate(&mut q, &[1., 4.], &[None; 2]);
        println!("Моделирование · канал не замерен · {time:.2} с · {done:?}");
        assert!(done[1] > 2 * done[0], "{done:?}");
    }

    #[test]
    fn slow_pc_does_not_hold_the_tail() {
        // Моделирование: третий ПК в 50 раз медленнее. Его пробная часть повторяется на
        // свободном ПК, поэтому задание не ждёт его 50 с.
        let crew = vec![
            worker("A", 0, None),
            worker("B", 1, lan(110.)),
            worker("C", 2, lan(110.)),
        ];
        let mut q = Queue::new(pieces(20, 1000), crew);
        let (time, done) = simulate(&mut q, &[1., 1., 0.02], &[None; 3]);
        println!("Моделирование · медленный ПК · {time:.2} с · {done:?}");
        assert!(q.finished() && done[2] == 0, "{done:?}");
        assert!(time < 17., "{time}");
    }

    #[test]
    fn lost_pc_returns_its_piece() {
        let crew = vec![
            worker("A", 0, None),
            worker("B", 1, lan(110.)),
            worker("C", 2, lan(110.)),
        ];
        let mut q = Queue::new(pieces(30, 1000), crew);
        let (time, done) = simulate(&mut q, &[1., 1., 1.], &[None, None, Some(3.5)]);
        println!("Моделирование · ПК пропал на 3,5 с · {time:.2} с · {done:?}");
        assert!(q.finished());
        assert_eq!(done[2], 3);
        assert_eq!(done.iter().sum::<u32>(), 30);
        assert!(q.gone(2).is_some());
    }

    #[test]
    fn stale_attempt_is_ignored() {
        let crew = vec![worker("A", 0, None), worker("B", 1, lan(110.))];
        let mut q = Queue::new(pieces(1, 0), crew);
        let Take::Piece {
            index,
            attempt: old,
            ..
        } = q.take(1, 0.)
        else {
            panic!()
        };
        assert_eq!(q.lost(1, "нет связи"), Some((0, Outcome::Requeued)));
        assert!(!q.current(index, old));
        let Take::Piece { attempt: new, .. } = q.take(0, 10.) else {
            panic!()
        };
        assert_ne!(old, new);
        // Опоздавший результат старой попытки не засчитывается и не мешает новой.
        q.revive(1);
        assert!(!q.complete(index, old, 1, Sample::default(), 11.));
        assert!(!q.finished() && q.current(index, new));
        assert_eq!(q.fail(index, old, 1, "поздно"), Outcome::Stale);
        assert!(q.complete(index, new, 0, Sample::default(), 12.));
        assert!(q.finished());
        assert!(!q.complete(index, new, 0, Sample::default(), 13.));
        assert_eq!((q.done(), q.late()), (1, 2));
    }

    #[test]
    fn failures_move_to_another_pc_then_stop_the_job() {
        let crew = vec![worker("A", 0, None), worker("B", 1, lan(110.))];
        let mut q = Queue::new(pieces(1, 0), crew).retries(1);
        let Take::Piece { index, attempt, .. } = q.take(1, 0.) else {
            panic!()
        };
        assert_eq!(q.fail(index, attempt, 1, "код 1"), Outcome::Requeued);
        assert_eq!(q.take(1, 1.), Take::Wait, "часть должна уйти на другой ПК");
        let Take::Piece { index, attempt, .. } = q.take(0, 1.) else {
            panic!()
        };
        assert_eq!(q.fail(index, attempt, 0, "код 1"), Outcome::GaveUp);
        assert_eq!(q.failed(), Some("код 1"));
        assert_eq!(q.take(0, 2.), Take::Stop);
    }

    /// Программа не работает на этом ПК, а другой ещё подключается: владелец думает над
    /// запросом. Свои повторы этот ПК тратит, только когда ждать больше некого.
    #[test]
    fn broken_pc_waits_for_the_one_that_connects() {
        for comes in [true, false] {
            let crew = vec![worker("A", 0, None), worker("B", 1, lan(110.))];
            let mut q = Queue::new(pieces(3, 1000), crew).retries(2);
            q.lost(1, "подключение");
            let mut tried = vec![];
            while let Take::Piece { index, attempt, .. } = q.take(0, tried.len() as f64) {
                tried.push(index);
                assert_eq!(q.fail(index, attempt, 0, "код 1"), Outcome::Requeued);
            }
            tried.sort_unstable();
            assert_eq!(tried, [0, 1, 2], "каждая часть здесь пробуется один раз");
            assert_eq!(q.take(0, 74.), Take::Wait);
            if comes {
                q.revive(1);
                while let Take::Piece { index, attempt, .. } = q.take(1, 75.) {
                    let sample = Sample {
                        work_secs: 1.,
                        ..Default::default()
                    };
                    assert!(q.complete(index, attempt, 1, sample, 76.));
                }
                assert!(q.finished());
                assert_eq!(q.tally(1).done, 3);
                continue;
            }
            // Отказ: другого исполнителя не будет, и повторы кончаются настоящей причиной.
            q.leave(1);
            for last in [false, true] {
                let Take::Piece { index, attempt, .. } = q.take(0, 75.) else {
                    panic!("повтор на этом ПК")
                };
                assert_eq!(q.fail(index, attempt, 0, "код 1") == Outcome::GaveUp, last);
            }
            assert_eq!(q.failed(), Some("код 1"));
        }
    }

    /// Часть не получилась здесь, а второй ПК всё время занят игрой: остаток времени не
    /// обещается, и через пять минут задание кончается настоящей ошибкой.
    #[test]
    fn busy_pc_does_not_hold_a_broken_part_forever() {
        let crew = vec![worker("A", 0, None), worker("B", 1, lan(110.))];
        let mut q = Queue::new(pieces(2, 1000), crew).retries(1);
        let sample = Sample {
            work_secs: 1.,
            ..Default::default()
        };
        let Take::Piece { index, attempt, .. } = q.take(0, 0.) else {
            panic!("первая часть")
        };
        assert!(q.complete(index, attempt, 0, sample, 1.));
        let Take::Piece { index, attempt, .. } = q.take(0, 1.) else {
            panic!("вторая часть")
        };
        assert_eq!(q.fail(index, attempt, 0, "код 1"), Outcome::Requeued);
        let mut now = 2.;
        while now < 300. {
            // сеанс открыт, но каждую часть B возвращает: «занят»
            let Take::Piece { index, attempt, .. } = q.take(1, now) else {
                panic!("B пробует взять часть, {now}")
            };
            q.put_back(index, attempt);
            q.pause(1, "полноэкранная игра", now);
            assert_eq!(q.eta(now), None);
            assert_eq!(q.take(0, now), Take::Wait);
            now += 20.;
            q.revive(1);
        }
        q.pause(1, "полноэкранная игра", now);
        let Take::Piece { index, attempt, .. } = q.take(0, 310.) else {
            panic!("ждать больше некого")
        };
        assert_eq!(q.fail(index, attempt, 0, "код 1"), Outcome::GaveUp);
        assert_eq!(q.failed(), Some("код 1"));
    }

    /// Предел меньше двух сцен, а первый кадр на другом ПК не получился. Сцена осталась в
    /// открытом сеансе, и повтор ничего не стоит.
    #[test]
    fn failed_part_leaves_the_shared_input_in_place() {
        let mut q = Queue::new(pieces(5, 0), vec![worker("B", 0, lan(110.))])
            .shared(600_000_000)
            .budget(Some(1_000_000_000))
            .retries(2);
        let part = |q: &mut Queue, sent: u64| {
            let Take::Piece { index, attempt, .. } = q.take(0, 0.) else {
                panic!("часть не выдана: {:?}", q.failed())
            };
            let sample = Sample {
                sent,
                ..Default::default()
            };
            q.charge(0, &sample);
            (index, attempt)
        };
        let (index, attempt) = part(&mut q, 600_000_000);
        assert_eq!(q.fail(index, attempt, 0, "код 1"), Outcome::Requeued);
        // Игра на том ПК ставит его на паузу, но сеанс не закрывает.
        let (index, attempt) = part(&mut q, 0);
        q.put_back(index, attempt);
        q.pause(0, "игра", 0.);
        q.revive(0);
        // А после обрыва сцену пришлось бы отправить заново, и на это предела не хватит.
        part(&mut q, 0);
        q.lost(0, "нет связи");
        q.revive(0);
        assert_eq!(q.take(0, 9.), Take::Stop);
        assert!(q.failed().is_some());
        assert_eq!(q.tally(0).sent, 600_000_000);
    }

    #[test]
    fn traffic_budget_keeps_the_rest_local() {
        let crew = vec![worker("A", 0, None), worker("B", 1, lan(110.))];
        let mut q = Queue::new(pieces(20, 10_000_000), crew).budget(Some(35_000_000));
        let (_, done) = simulate(&mut q, &[1., 5.], &[None; 2]);
        assert!(q.finished());
        assert_eq!(done, [17, 3]);
        // Без местного исполнителя задание честно останавливается.
        let mut q = Queue::new(pieces(20, 10_000_000), vec![worker("B", 0, lan(110.))])
            .budget(Some(35_000_000));
        let (_, done) = simulate(&mut q, &[5.], &[None]);
        assert_eq!(done, [3]);
        assert!(q.failed().is_some());
    }

    /// Чем закончилась часть у исполнителя в случайном моделировании.
    #[derive(Clone, Copy, PartialEq)]
    enum End {
        Done,
        Broken,
        Lost,
    }
    /// Моделирование со сломанными программами, обрывами и опоздавшими результатами. Ошибка —
    /// все свободны, работа осталась, а очередь всем отвечает «ждать»: само это не пройдёт.
    fn chaos(
        q: &mut Queue,
        speed: &[f64],
        rtt: f64,
        end: &mut dyn FnMut(usize, usize) -> End,
    ) -> Result<f64, String> {
        let mut now = 0.;
        let n = speed.len();
        let mut busy: Vec<Option<(f64, usize, u64, End)>> = vec![None; n];
        let mut back = vec![None; n];
        let mut losses = vec![0; n];
        for _ in 0..200_000 {
            for w in 0..n {
                if back[w].is_some_and(|t| now >= t) {
                    back[w] = None;
                    q.revive(w);
                }
                if busy[w].is_some() || q.gone(w).is_some() {
                    continue;
                }
                if let Take::Piece { index, attempt, .. } = q.take(w, now) {
                    let how = end(q.workers[w].pc, index);
                    let net = if q.workers[w].local {
                        0.
                    } else {
                        rtt + q.upload(w, &q.pieces[index].piece) as f64
                            / q.workers[w].link.map_or(5e6, |l| l.up)
                    };
                    let work = q.pieces[index].piece.work / speed[w];
                    let work = if how == End::Done { work } else { work * 0.1 };
                    busy[w] = Some((now + net + work + 1e-3, index, attempt, how));
                }
            }
            if q.finished() || q.failed().is_some() || (0..n).all(|w| losses[w] > 3) {
                return Ok(now);
            }
            let next = busy
                .iter()
                .flatten()
                .map(|b| b.0)
                .chain(back.iter().flatten().copied())
                .fold(f64::INFINITY, f64::min);
            if next.is_infinite() {
                return Err(format!("все ждут на {now:.1} с, готово {}", q.done()));
            }
            now = next.min(now + 0.25);
            for w in 0..n {
                let Some((_, index, attempt, how)) = busy[w].filter(|b| b.0 <= now) else {
                    continue;
                };
                busy[w] = None;
                let sent = q.upload(w, &q.pieces[index].piece);
                let sample = Sample {
                    work_secs: q.pieces[index].piece.work / speed[w],
                    sent,
                    send_secs: sent as f64 / q.workers[w].link.map_or(5e6, |l| l.up),
                    ..Default::default()
                };
                match how {
                    End::Done => {
                        q.complete(index, attempt, w, sample, now);
                    }
                    End::Broken => {
                        q.charge(w, &sample);
                        q.fail(index, attempt, w, "код 1");
                    }
                    End::Lost => {
                        q.charge(w, &sample);
                        q.lost(w, "нет связи");
                        losses[w] += 1;
                        if losses[w] <= 3 {
                            back[w] = Some(now + 5.);
                        } else {
                            q.leave(w);
                        }
                    }
                }
            }
        }
        Err(format!("не закончилось за {now:.1} с, готово {}", q.done()))
    }

    /// Псевдослучайные числа от 0 до n − 1, одинаковые при каждом запуске.
    fn dice(seed: u64) -> impl FnMut(u64) -> u64 {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        move |n| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) % n
        }
    }
    /// От одного до четырёх ПК, у каждого до трёх исполнителей, и настоящие скорости.
    fn random_crew(below: &mut dyn FnMut(u64) -> u64) -> (Vec<Worker>, Vec<f64>) {
        let mut crew = vec![];
        let mut speed = vec![];
        for pc in 0..1 + below(4) as usize {
            let local = pc == 0 && below(4) > 0;
            let link = (below(3) > 0).then(|| Link {
                up: [1., 11., 110.][below(3) as usize] * MB,
                down: 50. * MB,
                rtt: 0.002,
            });
            let prior = (below(2) == 0).then(|| 1. + below(5) as f64);
            let real = [0.05, 0.5, 1., 4.][below(4) as usize];
            for _ in 0..1 + below(3) {
                crew.push(Worker {
                    name: format!("{pc}"),
                    pc,
                    local,
                    link: link.filter(|_| !local),
                    prior,
                    rate: None,
                });
                speed.push(real);
            }
        }
        (crew, speed)
    }

    #[test]
    fn random_jobs_never_hang() {
        for seed in 1..=4000u64 {
            let mut below = dice(seed);
            let (crew, speed) = random_crew(&mut below);
            let jobs: Vec<Piece> = (0..1 + below(12))
                .map(|_| Piece {
                    work: 1. + below(4) as f64,
                    input: [500, 5_000_000, 500_000_000][below(3) as usize],
                    output: None,
                })
                .collect();
            let budget = (below(4) == 0).then(|| below(3_000_000_000));
            let mut q = Queue::new(jobs, crew)
                .shared(if below(4) == 0 { 300_000_000 } else { 0 })
                .budget(budget)
                .retries(below(4) as u32)
                .duplicate(below(4) > 0);
            // Каждый ПК по-своему ненадёжен: от исправного до всегда ломающегося.
            let broken: Vec<u64> = (0..4).map(|_| [0, 0, 30, 100][below(4) as usize]).collect();
            let lost: Vec<u64> = (0..4).map(|_| [0, 0, 0, 20][below(4) as usize]).collect();
            let mut end = |pc: usize, _: usize| {
                if below(100) < broken[pc] {
                    End::Broken
                } else if below(100) < lost[pc] {
                    End::Lost
                } else {
                    End::Done
                }
            };
            if let Err(e) = chaos(&mut q, &speed, 0.004, &mut end) {
                panic!("начальное число {seed}: {e}\n{q:#?}");
            }
        }
    }

    /// Нрав ПК в случайном задании. Числа — проценты попыток.
    #[derive(Clone, Debug)]
    struct Nature {
        /// Когда ПК впервые ответит: он ещё не включён или думает его владелец.
        answers: f64,
        refuses: bool,
        broken: u64,
        lost: u64,
        /// Игра на полный экран: часть возвращается, сеанс остаётся открытым.
        busy: u64,
        /// Владелец останавливает сеанс посреди части.
        halted: u64,
    }
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Fate {
        Done,
        Broken,
        Lost,
        Busy,
        Halted,
    }
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Doing {
        Connecting(f64),
        Paused(f64),
        Free,
        Working {
            until: f64,
            index: usize,
            attempt: u64,
            fate: Fate,
            /// Бросит часть, как только её сделает другой; иначе успеет прислать результат.
            obeys: bool,
        },
        Left,
    }
    #[derive(Clone, Debug)]
    struct Seat {
        doing: Doing,
        /// Общий вход на самом деле лежит в открытом сеансе.
        has: bool,
        failures: u32,
        pauses: u32,
    }
    /// Ведёт задание так же, как `Job::work`, и отдельно от очереди помнит, что было на самом
    /// деле: сколько прошло по сети, у кого лежит общий вход, кто и какую часть не осилил.
    struct Lab<'a> {
        q: Queue,
        speed: Vec<f64>,
        nature: Vec<Nature>,
        below: &'a mut dyn FnMut(u64) -> u64,
        now: f64,
        seats: Vec<Seat>,
        net: u64,
        made: Vec<u32>,
        broke: Vec<Vec<usize>>,
        /// После последнего обхода что-то изменилось, и ответы очереди могли стать другими.
        changed: bool,
    }
    impl<'a> Lab<'a> {
        /// Настоящий размер результата части.
        fn result(piece: &Piece) -> u64 {
            (piece.work * 3. * MB) as u64
        }
        fn new(
            q: Queue,
            speed: Vec<f64>,
            nature: Vec<Nature>,
            below: &'a mut dyn FnMut(u64) -> u64,
        ) -> Self {
            let seat = |doing| Seat {
                doing,
                has: false,
                failures: 0,
                pauses: 0,
            };
            let mut lab = Self {
                seats: vec![seat(Doing::Free); speed.len()],
                made: vec![0; q.total()],
                broke: vec![vec![]; q.total()],
                net: 0,
                now: 0.,
                changed: false,
                q,
                speed,
                nature,
                below,
            };
            for w in 0..lab.seats.len() {
                if !lab.q.workers[w].local {
                    let at = lab.nature[lab.q.workers[w].pc].answers;
                    lab.connect(w, at);
                }
            }
            lab
        }
        fn chance(&mut self, percent: u64) -> bool {
            (self.below)(100) < percent
        }
        fn connect(&mut self, w: usize, at: f64) {
            self.q.lost(w, "подключение");
            self.seats[w].has = false;
            self.seats[w].doing = Doing::Connecting(at);
        }
        fn leave(&mut self, w: usize) {
            self.q.lost(w, "отключён");
            self.q.leave(w);
            self.seats[w].doing = Doing::Left;
        }
        fn retry(&mut self, w: usize) {
            self.seats[w].failures += 1;
            if self.seats[w].failures > 3 {
                self.leave(w);
            } else {
                self.connect(w, self.now + 5.);
            }
        }
        /// Сколько на самом деле придётся отправить.
        fn need(&self, w: usize, i: usize) -> u64 {
            let shared = if self.seats[w].has { 0 } else { self.q.shared };
            if self.q.workers[w].local {
                0
            } else {
                self.q.pieces[i].piece.input + shared
            }
        }
        /// ПК ещё не ушёл насовсем, и предела передачи ему хватит.
        fn fits(&self, w: usize, i: usize) -> bool {
            let output = self.q.output(&self.q.pieces[i].piece);
            let enough = |max| self.net + self.need(w, i) + output <= max;
            self.seats[w].doing != Doing::Left
                && (self.q.workers[w].local || self.q.budget.is_none_or(enough))
        }
        /// Может ли часть сделать ПК, у которого она ещё не ломалась.
        fn could(&self, w: usize, i: usize) -> bool {
            self.fits(w, i)
                && !self.broke[i].contains(&self.q.workers[w].pc)
                && !self.q.stuck(w, self.now)
        }
        fn sample(&mut self, w: usize, i: usize, share: f64, done: bool) -> Sample {
            let local = self.q.workers[w].local;
            let sent = (self.need(w, i) as f64 * share) as u64;
            let received = if done && !local {
                Self::result(&self.q.pieces[i].piece)
            } else {
                0
            };
            self.net += sent + received;
            Sample {
                work_secs: if done {
                    self.q.pieces[i].piece.work / self.speed[w]
                } else {
                    0.
                },
                sent,
                send_secs: sent as f64 / self.up(w),
                received,
                receive_secs: received as f64 / (50. * MB),
            }
        }
        fn up(&self, w: usize) -> f64 {
            self.q.workers[w].link.map_or(5. * MB, |l| l.up)
        }
        fn begin(&mut self, w: usize, index: usize, attempt: u64, duplicate: bool) {
            let pc = self.q.workers[w].pc;
            assert_eq!(self.made[index], 0, "часть {index} уже готова");
            if self.broke[index].contains(&pc) {
                let other = (0..self.seats.len()).find(|&k| self.could(k, index));
                assert!(
                    !duplicate && other.is_none(),
                    "часть {index} снова у {pc}, а могла достаться {other:?}"
                );
            }
            let (local, n) = (self.q.workers[w].local, self.nature[pc].clone());
            let fate = if !local && self.chance(n.busy) {
                Fate::Busy
            } else if !local && self.chance(n.halted) {
                Fate::Halted
            } else if !local && self.chance(n.lost) {
                Fate::Lost
            } else if self.chance(n.broken) {
                Fate::Broken
            } else {
                Fate::Done
            };
            let work = self.q.pieces[index].piece.work / self.speed[w];
            let net = self.need(w, index) as f64 / self.up(w);
            let time = match fate {
                Fate::Done => net + work,
                Fate::Broken => net + work * 0.1,
                Fate::Lost | Fate::Halted => (net + work) * 0.5,
                Fate::Busy => 0.,
            };
            self.seats[w].doing = Doing::Working {
                until: self.now + time + 1e-3,
                index,
                attempt,
                fate,
                obeys: (self.below)(2) == 0,
            };
        }
        fn end(&mut self, w: usize, index: usize, attempt: u64, fate: Fate) {
            let share = (self.below)(101) as f64 / 100.;
            self.seats[w].doing = Doing::Free;
            match fate {
                Fate::Done => {
                    let sample = self.sample(w, index, 1., true);
                    let current = self.q.current(index, attempt);
                    let taken = self.q.complete(index, attempt, w, sample, self.now);
                    assert_eq!(taken, current);
                    self.made[index] += taken as u32;
                    self.seats[w].has = true;
                    self.seats[w].failures = 0;
                }
                Fate::Broken => {
                    let sample = self.sample(w, index, 1., false);
                    self.seats[w].has = true;
                    self.q.charge(w, &sample);
                    if self.q.fail(index, attempt, w, "код 1") != Outcome::Stale {
                        self.broke[index].push(self.q.workers[w].pc);
                    }
                }
                Fate::Busy => {
                    self.q.charge(w, &Sample::default());
                    self.q.put_back(index, attempt);
                    self.q.pause(w, "игра", self.now);
                    self.seats[w].doing = Doing::Paused(self.now + 20.);
                }
                Fate::Lost | Fate::Halted => {
                    let sample = self.sample(w, index, share, false);
                    self.q.charge(w, &sample);
                    if fate == Fate::Lost {
                        self.retry(w);
                    } else {
                        self.leave(w);
                    }
                }
            }
        }
        /// Часть уже сделал другой: попытка бросается, а сеанс с оборванной частью закрыт.
        fn cut(&mut self, w: usize, index: usize, attempt: u64) {
            let share = (self.below)(101) as f64 / 100.;
            let sample = self.sample(w, index, share, false);
            self.q.charge(w, &sample);
            assert_eq!(self.q.put_back(index, attempt), Outcome::Stale);
            self.seats[w].doing = Doing::Free;
            if !self.q.workers[w].local {
                self.connect(w, self.now + 0.5);
            }
        }
        fn step(&mut self, w: usize) {
            let before = self.seats[w].doing;
            self.act(w);
            self.changed |= before != self.seats[w].doing;
        }
        fn act(&mut self, w: usize) {
            match self.seats[w].doing {
                Doing::Connecting(t) if t <= self.now => {
                    if self.nature[self.q.workers[w].pc].refuses {
                        self.leave(w);
                    } else if self.chance(10) {
                        self.retry(w);
                    } else {
                        self.q.revive(w);
                        self.seats[w].doing = Doing::Free;
                    }
                }
                Doing::Paused(t) if t <= self.now => {
                    self.q.revive(w);
                    self.seats[w].doing = Doing::Free;
                }
                Doing::Working {
                    until,
                    index,
                    attempt,
                    fate,
                    obeys,
                } => {
                    if obeys && !self.q.current(index, attempt) {
                        self.cut(w, index, attempt);
                    } else if until <= self.now {
                        self.end(w, index, attempt, fate);
                    }
                }
                _ => {}
            }
            if !matches!(self.seats[w].doing, Doing::Free) {
                return;
            }
            // Игра на этом ПК: его часть никто не прерывает, но новых он не берёт.
            if self.q.workers[w].local && self.seats[w].pauses < 3 && self.chance(3) {
                self.seats[w].pauses += 1;
                self.q.pause(w, "игра", self.now);
                self.seats[w].doing = Doing::Paused(self.now + 5.);
                return;
            }
            if self.q.shared > 0 && !self.q.workers[w].local {
                let known = if self.q.tracks[w].primed {
                    0
                } else {
                    self.q.shared
                };
                let real = if self.seats[w].has { 0 } else { self.q.shared };
                assert_eq!(known, real, "очередь неверно знает, где общий вход");
            }
            if let Take::Piece {
                index,
                attempt,
                duplicate,
            } = self.q.take(w, self.now)
            {
                self.begin(w, index, attempt, duplicate);
            }
        }
        /// До конца задания; ошибка — если оно не закончится никогда.
        fn run(&mut self) -> Result<(), String> {
            for _ in 0..200_000 {
                self.changed = false;
                for w in 0..self.seats.len() {
                    self.step(w);
                    if self.q.finished() || self.q.failed().is_some() {
                        return Ok(());
                    }
                }
                let mut next = f64::INFINITY;
                let (mut working, mut left) = (false, true);
                for s in &self.seats {
                    left &= matches!(s.doing, Doing::Left);
                    match s.doing {
                        Doing::Connecting(t) | Doing::Paused(t) => next = next.min(t),
                        Doing::Working { until, .. } => {
                            next = next.min(until);
                            working = true;
                        }
                        Doing::Free | Doing::Left => {}
                    }
                }
                if left {
                    return Ok(());
                }
                if self.changed {
                    continue;
                }
                if next.is_infinite() {
                    return Err(format!("все ждут на {:.1} с", self.now));
                }
                // Свободные спрашивают очередь и до события: её решения зависят от времени,
                // пока хоть одна часть выполняется.
                self.now = if working {
                    next.min(self.now + ((next - self.now) / 16.).max(0.25))
                } else {
                    next
                };
            }
            Err(format!("не закончилось за {:.1} с", self.now))
        }
        /// Что должно быть верно после любого задания.
        fn check(&mut self) {
            assert_eq!(self.net, self.q.spent(), "учёт переданного разошёлся");
            // Передачи, которые застал конец задания, обрываются где придётся.
            for w in 0..self.seats.len() {
                if let Doing::Working { index, .. } = self.seats[w].doing {
                    let share = (self.below)(101) as f64 / 100.;
                    self.sample(w, index, share, false);
                }
            }
            if let Some(max) = self.q.budget {
                // Размер результата до первой готовой части неизвестен: предел превышают не
                // больше чем результаты уже начатых частей.
                let unknown: u64 = self
                    .q
                    .pieces
                    .iter()
                    .filter(|s| s.piece.output.is_none())
                    .map(|s| Self::result(&s.piece))
                    .max()
                    .unwrap_or(0);
                let max = max + unknown * self.seats.len() as u64;
                assert!(self.net <= max, "передано {} из {max}", self.net);
            }
            let done: u32 = (0..self.seats.len()).map(|w| self.q.tally(w).done).sum();
            assert_eq!(done as usize, self.q.done());
            for (i, s) in self.q.pieces.iter().enumerate() {
                assert_eq!(self.made[i], matches!(s.phase, Phase::Done) as u32);
            }
            let rest: Vec<usize> = (0..self.made.len())
                .filter(|&i| self.made[i] == 0)
                .collect();
            assert_eq!(self.q.finished(), rest.is_empty());
            let seats = 0..self.seats.len();
            match self.q.failed() {
                Some("код 1") => {
                    let limit = self.q.retries as usize;
                    let last = rest.iter().find(|&&i| self.broke[i].len() > limit);
                    let i = *last.expect("попытки ещё не кончились");
                    // Меньше повторов, чем ПК, — решение владельца: до всех очередь не дойдёт.
                    if limit + 1 >= self.nature.len() {
                        let other = seats.clone().find(|&w| self.could(w, i));
                        assert_eq!(other, None, "часть {i} мог сделать другой ПК");
                    }
                }
                Some(_) => {
                    for i in rest {
                        let other = seats.clone().find(|&w| self.fits(w, i));
                        assert_eq!(other, None, "предела хватало для части {i}");
                    }
                }
                None => {}
            }
        }
    }

    /// Случайные задания: ПК, которых нет в начале, обрывы, сломанные программы, отказы,
    /// паузы и опоздавшие результаты, с общим входом и пределом передачи и без них.
    #[test]
    fn random_jobs_end_honestly() {
        let (mut done, mut failed, mut deserted) = (0, 0, 0);
        for seed in 1..=6000u64 {
            let mut below = dice(seed);
            let (crew, speed) = random_crew(&mut below);
            let nature: Vec<Nature> = (0..=crew.last().unwrap().pc)
                .map(|_| Nature {
                    answers: [0., 0., 3., 75.][below(4) as usize],
                    refuses: below(8) == 0,
                    broken: [0, 0, 30, 100][below(4) as usize],
                    lost: [0, 0, 0, 25][below(4) as usize],
                    busy: [0, 0, 0, 25][below(4) as usize],
                    halted: [0, 0, 0, 5][below(4) as usize],
                })
                .collect();
            let shared = if below(3) == 0 { 300_000_000 } else { 0 };
            let exact = below(2) == 0;
            let jobs: Vec<Piece> = (0..1 + below(12))
                .map(|_| {
                    let mut piece = Piece {
                        work: 1. + below(4) as f64,
                        input: [500, 5_000_000, 500_000_000][below(3) as usize],
                        output: None,
                    };
                    if shared > 0 {
                        piece.input = 0;
                    }
                    if exact {
                        piece.output = Some(Lab::result(&piece));
                    }
                    piece
                })
                .collect();
            let budget = (below(2) == 0).then(|| below(2_000_000_000));
            let q = Queue::new(jobs, crew)
                .shared(shared)
                .budget(budget)
                .retries(below(5) as u32)
                .duplicate(below(4) > 0);
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut lab = Lab::new(q, speed, nature, &mut below);
                if let Err(e) = lab.run() {
                    panic!("{e}\n{:#?}\n{:#?}", lab.seats, lab.q);
                }
                lab.check();
                (lab.q.finished(), lab.q.failed().is_some())
            }));
            match ended {
                Ok((true, _)) => done += 1,
                Ok((_, true)) => failed += 1,
                Ok(_) => deserted += 1,
                Err(_) => panic!("начальное число {seed}"),
            }
        }
        println!("Моделирование · готово {done}, остановлено {failed}, без ПК {deserted}");
        // Проверка чего-то стоит, только если случаются все исходы.
        assert!(done > 500 && failed > 500 && deserted > 50);
    }

    #[test]
    fn broken_program_here_does_not_stop_large_files() {
        // Моделирование: программа не работает на этом ПК, файлы по 500 МБ, второй ПК исправен.
        for n in [3, 30] {
            let crew = vec![worker("A", 0, None), worker("B", 1, lan(110.))];
            let mut q = Queue::new(pieces(n, 500_000_000), crew).retries(2);
            let mut end = |pc: usize, _: usize| if pc == 0 { End::Broken } else { End::Done };
            chaos(&mut q, &[1., 1.], 0.004, &mut end).unwrap();
            assert!(q.finished(), "{:?}", q.failed());
            assert_eq!(q.tally(1).done as usize, n);
        }
    }

    #[test]
    fn retries_avoid_the_whole_pc() {
        // Моделирование: на первом ПК четыре места, и программа ломается на каждом.
        let mut crew = vec![worker("A", 0, None); 4];
        crew.push(worker("B", 1, lan(110.)));
        let mut q = Queue::new(pieces(8, 1000), crew).retries(2);
        let mut end = |pc: usize, _: usize| if pc == 0 { End::Broken } else { End::Done };
        chaos(&mut q, &[1.; 5], 0.004, &mut end).unwrap();
        assert!(q.finished(), "{:?}", q.failed());
        assert_eq!(q.tally(4).done, 8);
    }

    #[test]
    fn failed_attempts_count_against_the_budget() {
        // Моделирование: второй ПК принимает файл целиком, а программа на нём ломается.
        let crew = vec![worker("A", 0, None), worker("B", 1, lan(110.))];
        let mut q = Queue::new(pieces(20, 400_000_000), crew)
            .budget(Some(1_000_000_000))
            .retries(20);
        let mut end = |pc: usize, _: usize| if pc == 1 { End::Broken } else { End::Done };
        chaos(&mut q, &[0.01, 1.], 0.004, &mut end).unwrap();
        assert!(q.finished(), "{:?}", q.failed());
        let sent = q.tally(1).sent;
        assert!((1..=1_000_000_000).contains(&sent), "{sent}");
    }

    #[test]
    fn largest_job_is_decided_quickly() {
        let crew = vec![
            worker("A", 0, None),
            worker("B", 1, lan(110.)),
            worker("C", 2, lan(110.)),
        ];
        let mut q = Queue::new(pieces(10_000, 1000), crew).budget(Some(u64::MAX / 4));
        let sample = Sample {
            work_secs: 1.,
            ..Default::default()
        };
        for w in 0..3 {
            let Take::Piece { index, attempt, .. } = q.take(w, 0.) else {
                panic!("пробная часть")
            };
            q.complete(index, attempt, w, sample, 1.);
        }
        let start = std::time::Instant::now();
        for k in 0..20 {
            for w in 0..3 {
                if let Take::Piece { index, attempt, .. } = q.take(w, 1. + f64::from(k)) {
                    q.complete(index, attempt, w, sample, 2. + f64::from(k));
                }
            }
        }
        let each = start.elapsed().as_secs_f64() / 60.;
        println!("Решение очереди на 10 000 частей · {:.2} мс", each * 1000.);
        // Сборка без оптимизации; квадратичный перебор занимал здесь секунды.
        assert!(each < 0.25, "{each}");
    }

    #[test]
    fn shared_input_is_counted_once() {
        // Моделирование: сцена 300 МБ едет один раз, дальше кадры почти бесплатны.
        let crew = vec![worker("A", 0, None), worker("B", 1, lan(100.))];
        let mut q = Queue::new(pieces(40, 0), crew).shared(300_000_000);
        assert_eq!(q.upload(1, &pieces(1, 0)[0]), 300_000_000);
        // Пока время расчёта неизвестно, сцена никуда не едет: вдруг кадры мгновенные.
        assert_eq!(q.take(1, 0.), Take::Wait);
        let Take::Piece { index, attempt, .. } = q.take(0, 0.) else {
            panic!("пробная часть")
        };
        let sample = Sample {
            work_secs: 1.,
            ..Default::default()
        };
        assert!(q.complete(index, attempt, 0, sample, 1.));
        // Этому ПК осталось 39 с работы, передача на 3 с окупается.
        let Take::Piece { index, attempt, .. } = q.take(1, 1.) else {
            panic!("передача окупается")
        };
        q.complete(
            index,
            attempt,
            1,
            Sample {
                work_secs: 1.,
                sent: 300_000_000,
                send_secs: 3.,
                ..Default::default()
            },
            5.,
        );
        assert_eq!(q.upload(1, &pieces(1, 0)[0]), 0);
    }

    #[test]
    fn old_nodes_are_compared_on_a_common_scale() {
        use crate::profile::{MT_VERSION, Profile, Speed};
        let node = |hash, compress, multi: Option<f32>| {
            Some(Stats {
                cores: vec![0.; 12],
                profile: Profile {
                    speed: Speed {
                        hash_mbps: hash,
                        compress_mbps: compress,
                        measured_at: 1,
                        mt_mbps: multi.unwrap_or(0.),
                        mt_version: if multi.is_some() { MT_VERSION } else { 0 },
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            })
        };
        // Одинаковые ПК, но у второго старая версия без многопоточного замера.
        let v = priors(&[
            node(2000., 150., Some(1100.)),
            node(2000., 150., None),
            None,
        ]);
        assert_eq!(v[0], v[1]);
        assert_eq!(v[2], None);
        // Обе версии новые — сравнивается многопоточный замер.
        let v = priors(&[
            node(2000., 150., Some(1100.)),
            node(2000., 150., Some(550.)),
        ]);
        assert_eq!(v[0].unwrap(), 2. * v[1].unwrap());
    }
}
