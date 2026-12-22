use crate::metrics::Stats;
use eframe::egui::{self, Color32, Stroke, Ui};
use std::collections::VecDeque;

pub type History = VecDeque<Stats>;
fn gb(n: u64) -> f32 {
    n as f32 / 1073741824.
}
fn row(ui: &mut Ui, title: String, history: &History, max: f32, read: impl Fn(&Stats) -> f32) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(150., 24.), egui::Sense::hover());
        let pen = ui.painter();
        pen.rect_filled(rect, 3., Color32::from_rgb(23, 48, 57));
        let mut last = None;
        for (i, s) in history.iter().rev().enumerate() {
            let pos = egui::pos2(
                rect.right() - 2.5 * i as f32,
                rect.bottom() - 1. - 22. * (read(s) / max.max(1.)).clamp(0., 1.),
            );
            if let Some(prev) = last {
                pen.line_segment(
                    [prev, pos],
                    Stroke::new(1.5_f32, Color32::from_rgb(91, 222, 193)),
                );
            }
            last = Some(pos);
        }
        ui.label(title);
    });
}
pub fn summary(ui: &mut Ui, nodes: impl Iterator<Item = Stats>) {
    let (mut count, mut cores, mut used, mut ram, mut gpu, mut disk, mut traffic) =
        (0, 0, 0, 0, 0, 0, 0.);
    for s in nodes {
        count += 1;
        cores += s.cores.len();
        used += s.ram.0;
        ram += s.ram.1;
        gpu += s.gpu.len();
        disk += s.disks.iter().map(|v| v.2).sum::<u64>();
        traffic += s.net.iter().map(|n| n.1 + n.2).sum::<f32>();
    }
    ui.heading(crate::i18n::trs(format!(
        "Узлы  {count}     CPU  {cores} потоков     GPU  {gpu}"
    )));
    ui.label(crate::i18n::trs(format!(
        "ОЗУ  {:.1} / {:.1} ГиБ     Тома  {:.1} ГиБ     Сеть  {:.2} МиБ/с",
        gb(used),
        gb(ram),
        gb(disk),
        traffic / 1048576.
    )));
}
pub fn details(ui: &mut Ui, h: &History) {
    let Some(s) = h.back() else { return };
    ui.label(&s.cpu);
    row(ui, format!("CPU   {:.1}%", s.load), h, 100., |m| m.load);
    ui.collapsing(
        crate::i18n::tr("Логические процессоры"),
        |ui| {
            for (i, v) in s.cores.iter().enumerate() {
                row(ui, format!("CPU {i}   {v:.1}%"), h, 100., |m| {
                    m.cores.get(i).copied().unwrap_or_default()
                });
            }
        },
    );
    row(
        ui,
        crate::i18n::trs(format!("ОЗУ   {:.2} / {:.2} ГиБ", gb(s.ram.0), gb(s.ram.1))),
        h,
        s.ram.1 as f32,
        |m| m.ram.0 as f32,
    );
    if s.gpu.is_empty() {
        ui.label(crate::i18n::tr("GPU · данные недоступны"));
    }
    for (name, v, used, total) in &s.gpu {
        let mem = |v: Option<u64>| v.map(|b| format!("{:.1}", gb(b))).unwrap_or("—".into());
        row(
            ui,
            crate::i18n::trs(format!(
                "{name}   {}   VRAM OnePC Plus {} ГиБ · всего {} ГиБ",
                v.map(|x| format!("{x:.1}%")).unwrap_or("—".into()),
                mem(*used),
                mem(*total)
            )),
            h,
            100.,
            |m| {
                m.gpu
                    .iter()
                    .find(|x| x.0 == *name)
                    .and_then(|x| x.1)
                    .unwrap_or_default()
            },
        );
    }
    for (name, used, total) in &s.disks {
        row(
            ui,
            crate::i18n::trs(format!(
                "{name}   {:.1} / {:.1} ГиБ занято",
                gb(*used),
                gb(*total)
            )),
            h,
            *total as f32,
            |m| {
                m.disks
                    .iter()
                    .find(|x| x.0 == *name)
                    .map_or(0., |x| x.1 as f32)
            },
        );
    }
    for (name, rx, tx) in &s.net {
        let read = |m: &Stats| {
            m.net
                .iter()
                .find(|n| n.0 == *name)
                .map_or(0., |x| x.1 + x.2)
        };
        row(
            ui,
            crate::i18n::trs(format!(
                "{name}   ↓ {:.1}   ↑ {:.1} КиБ/с",
                rx / 1024.,
                tx / 1024.
            )),
            h,
            h.iter().map(read).fold(1., f32::max),
            read,
        );
    }
    ui.collapsing(crate::i18n::tr("Профиль узла"), |ui| {
        let p = &s.profile;
        match &p.battery {
            Some(b) if b.present => {
                ui.label(crate::i18n::trs(format!(
                    "Батарея   {}% · {}",
                    b.percent,
                    if b.ac_online {
                        crate::i18n::tr("от сети")
                    } else {
                        crate::i18n::tr("от батареи")
                    }
                )));
            }
            _ => {
                ui.label(crate::i18n::tr("Батарея   нет"));
            }
        }
        ui.label(crate::i18n::trs(format!(
            "Полноэкранная игра   {}",
            if p.fullscreen_game {
                crate::i18n::tr("да")
            } else {
                crate::i18n::tr("нет")
            }
        )));
        ui.label(match p.temperature_c {
            Some(t) => crate::i18n::trs(format!("Нагрев   {t:.0} °C")),
            None => crate::i18n::tr("Нагрев   нет данных").into(),
        });
        for v in &p.vram {
            ui.label(if v.whole {
                crate::i18n::trs(format!(
                    "VRAM {}   вся карта: занято {:.2} / {:.2} ГиБ",
                    v.adapter,
                    gb(v.used),
                    gb(v.total)
                ))
            } else {
                // Без NVML система сообщает только память самой программы.
                crate::i18n::trs(format!(
                    "VRAM {}   всего {:.2} ГиБ · занятое всеми программами неизвестно",
                    v.adapter,
                    gb(v.total)
                ))
            });
        }
        if p.speed.measured_at > 0 {
            ui.label(crate::i18n::trs(format!(
                "Скорость   хеш {:.0} МБ/с · сжатие {:.0} МБ/с",
                p.speed.hash_mbps, p.speed.compress_mbps
            )));
            ui.label(match p.speed.multi() {
                Some(v) => crate::i18n::trs(format!(
                    "Все потоки   {v:.0} МБ/с · потоков {}",
                    p.speed.threads
                )),
                None => crate::i18n::tr(
                    "Все потоки   нет замера · на узле старая версия или замер ещё идёт",
                )
                .into(),
            });
        }
        match p.score(s.load, gb(s.ram.1.saturating_sub(s.ram.0))) {
            Some(v) => ui.label(crate::i18n::trs(format!("Оценка для задач   {v:.3}"))),
            None => ui.label(crate::i18n::tr(
                "Оценка для задач   недоступен · батарея без сети или полноэкранная игра",
            )),
        }
    });
}
