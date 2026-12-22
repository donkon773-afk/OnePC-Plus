//! «Настройки» tab: every program setting in one place.
//!
//! Values live in `prefs` (plain JSON next to the EXE). Each change is saved at
//! once; interface changes apply immediately, the rest on next use. Switches
//! that are part of the node's protected store (MCP, BlackFox Link on this PC)
//! go through the node's own setters, which also write the audit log.

use crate::i18n::{tr, trs};
use crate::prefs::{self, Prefs, Theme, FPS_CHOICES};
use eframe::egui::{self, Color32, RichText, Ui};

/// Theme and scale from the settings.
/// Стрелки и точки «↑ ↓ ●» во встроенных шрифтах egui нет: запасным служит системный Segoe UI Symbol.
pub fn add_symbols(ctx: &egui::Context) {
    let root = std::env::var_os("SystemRoot").unwrap_or_default();
    let path = std::path::Path::new(&root).join(r"Fonts\seguisym.ttf");
    let Ok(data) = std::fs::read(path) else { return };
    let mut fonts = egui::FontDefinitions::default();
    let font = std::sync::Arc::new(egui::FontData::from_owned(data));
    fonts.font_data.insert("symbols".into(), font);
    for list in fonts.families.values_mut() {
        list.push("symbols".into());
    }
    ctx.set_fonts(fonts);
}
pub fn apply_look(ctx: &egui::Context) {
    let p = prefs::get();
    ctx.set_visuals(match p.theme {
        Theme::Dark => egui::Visuals::dark(),
        Theme::Light => egui::Visuals::light(),
    });
    ctx.set_zoom_factor(p.zoom);
}

fn section(ui: &mut Ui, title: &str, body: impl FnOnce(&mut Ui)) {
    ui.add_space(6.);
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(title).strong().size(15.));
        ui.add_space(4.);
        body(ui);
    });
}

fn row(ui: &mut Ui, label: &str, hint: &str, add: impl FnOnce(&mut Ui) -> bool) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(egui::vec2(230., 20.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.set_min_width(230.);
            ui.label(label);
        });
        changed = add(ui);
    });
    if !hint.is_empty() {
        ui.label(RichText::new(hint).small().weak());
    }
    changed
}

fn number(ui: &mut Ui, v: &mut u32, range: std::ops::RangeInclusive<u32>, suffix: &str) -> bool {
    ui.add(egui::DragValue::new(v).range(range).suffix(suffix.to_string())).changed()
}

/// The tab. `status` keeps the last save result between frames.
pub fn page(ui: &mut Ui, n: &crate::node::Node, status: &mut String) {
    let before = prefs::get();
    let mut p = before.clone();
    let mut look_changed = false;

    egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
        ui.heading(tr("Настройки"));
        ui.label(RichText::new(tr("Изменения сохраняются сразу.")).weak());

        section(ui, tr("Интерфейс"), |ui| {
            row(ui, tr("Язык"), "", |ui| {
                crate::i18n::picker(ui);
                false
            });
            look_changed |= row(ui, tr("Тема"), "", |ui| {
                let mut c = false;
                c |= ui.radio_value(&mut p.theme, Theme::Dark, tr("Тёмная")).changed();
                c |= ui.radio_value(&mut p.theme, Theme::Light, tr("Светлая")).changed();
                c
            });
            look_changed |= row(ui, tr("Масштаб интерфейса"), "", |ui| {
                ui.add(egui::Slider::new(&mut p.zoom, 0.8..=2.0).step_by(0.05).fixed_decimals(2)).changed()
            });
        });

        section(ui, tr("Сеть"), |ui| {
            row(
                ui,
                tr("Порт узла (TCP и UDP)"),
                tr("Для следующего запуска узла и для «Добавить по адресу». Тот же порт нужен на всех ПК, если вы не указываете его вручную."),
                |ui| {
                    let mut port = u32::from(p.port);
                    let c = number(ui, &mut port, 1024..=65535, "");
                    p.port = port as u16;
                    c
                },
            );
            let mut link = n.allow_link_self();
            row(
                ui,
                tr("BlackFox Link на этом ПК"),
                tr("Разрешить BlackFox Link на этом компьютере управлять OnePC через локальный API."),
                |ui| {
                    if ui.checkbox(&mut link, tr("разрешено")).changed() {
                        *status = match n.set_allow_link_self(link) {
                            Ok(()) => tr("Сохранено").into(),
                            Err(e) => trs(format!("Ошибка · {e:#}")),
                        };
                    }
                    false
                },
            );
        });

        section(ui, tr("Удалённый экран: значения по умолчанию"), |ui| {
            row(ui, tr("Частота кадров"), "", |ui| {
                let mut c = false;
                for fps in FPS_CHOICES {
                    c |= ui.radio_value(&mut p.video_fps, fps, trs(format!("{fps} кадр/с"))).changed();
                }
                c
            });
            row(ui, tr("Битрейт"), "", |ui| number(ui, &mut p.video_mbps, 1..=120, tr(" Мбит/с")));
            row(ui, tr("Окно D3D11 · NVENC и аппаратное декодирование"), "", |ui| {
                ui.checkbox(&mut p.video_native, "").changed()
            });
            row(ui, tr("NVENC H.264 через FFmpeg на обоих ПК"), "", |ui| {
                ui.checkbox(&mut p.video_hardware, "").changed()
            });
            row(ui, tr("Принудительно PrintWindow (по умолчанию WGC с откатом)"), "", |ui| {
                ui.checkbox(&mut p.video_print, "").changed()
            });
            ui.label(RichText::new(tr("Действует для новых окон просмотра. В открытом окне значения можно поменять на ходу.")).small().weak());
        });

        section(ui, tr("Агент"), |ui| {
            row(ui, tr("Шагов на один запрос"), tr("Сколько раз подряд агент может вызвать инструменты, прежде чем остановиться."), |ui| {
                number(ui, &mut p.agent_max_steps, 4..=200, "")
            });
            row(ui, tr("Остановить молчащий CLI через"), tr("Claude Code, Codex или Mistral Vibe, которые ничего не выводят это время, останавливаются."), |ui| {
                number(ui, &mut p.cli_silence_minutes, 1..=240, tr(" мин"))
            });
            row(ui, tr("Чтение файла агентом, не больше"), "", |ui| {
                number(ui, &mut p.agent_read_limit_mib, 1..=64, tr(" МиБ"))
            });
            row(ui, tr("Вывод команды, не больше"), "", |ui| {
                number(ui, &mut p.agent_output_limit_kib, 16..=4096, tr(" КиБ"))
            });
            row(ui, tr("Загрузка веб-страницы, не больше"), "", |ui| {
                number(ui, &mut p.agent_web_limit_kib, 32..=8192, tr(" КиБ"))
            });
            row(ui, tr("Вложение в чат, не больше"), "", |ui| {
                number(ui, &mut p.attach_limit_mib, 1..=200, tr(" МиБ"))
            });
            let mut mcp = n.agent_mcp_enabled();
            row(
                ui,
                tr("Доступ приложений нейросетей (MCP)"),
                tr("Разрешает `onepc-plus.exe mcp` вызывать инструменты агента на этом и сопряжённых ПК."),
                |ui| {
                    if ui.checkbox(&mut mcp, tr("включён")).changed() {
                        *status = match n.set_agent_mcp(mcp) {
                            Ok(()) => tr("Сохранено").into(),
                            Err(e) => trs(format!("Ошибка · {e:#}")),
                        };
                    }
                    false
                },
            );
        });

        section(ui, tr("Хранилище"), |ui| {
            row(ui, tr("Кэш общих файлов, не больше"), tr("Старые блоки вытесняются, когда кэш больше предела."), |ui| {
                number(ui, &mut p.cas_quota_gib, 1..=2048, tr(" ГиБ"))
            });
            ui.horizontal(|ui| {
                if ui.button(tr("Открыть папку профиля")).clicked() {
                    let _ = std::process::Command::new("explorer").arg(&n.profile).spawn();
                }
                if let Some(path) = prefs::path() {
                    if ui.button(tr("Открыть файл настроек")).clicked() {
                        let _ = std::process::Command::new("explorer").arg("/select,").arg(&path).spawn();
                    }
                }
            });
            ui.label(RichText::new(trs(format!("Профиль: {}", n.profile.display()))).small().monospace());
        });

        ui.add_space(8.);
        ui.horizontal(|ui| {
            if ui.button(tr("Вернуть значения по умолчанию")).clicked() {
                p = Prefs::default();
                look_changed = true;
            }
            if !status.is_empty() {
                let color = if status.starts_with(tr("Ошибка")) { Color32::LIGHT_RED } else { Color32::LIGHT_GREEN };
                ui.colored_label(color, status.as_str());
            }
        });
    });

    if p != before {
        *status = match prefs::set(p) {
            Ok(_) => tr("Сохранено").into(),
            Err(e) => trs(format!("Ошибка · {e:#}")),
        };
        if look_changed {
            apply_look(ui.ctx());
        }
    }
}
