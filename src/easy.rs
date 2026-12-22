use super::*;
use anyhow::{Result, ensure};
use std::os::windows::process::CommandExt;

fn network_status(n: &Arc<Node>) {
    let weak = Arc::downgrade(n);
    thread::spawn(move || {
        let output=std::process::Command::new(Path::new(&std::env::var_os("SystemRoot").unwrap_or_default()).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
 .creation_flags(0x08000000)
 .args(["-NoProfile","-NonInteractive","-Command","$ErrorActionPreference='Stop'; Get-NetConnectionProfile | ForEach-Object { [int]$_.NetworkCategory }"]).output();
        let Some(n) = weak.upgrade() else { return };
        let mut msg = n.network.lock().unwrap();
        match output {
            Ok(o) if o.status.success() && !o.stdout.is_empty() => {
                if String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|s| s.trim() == "0")
                {
                    msg.push_str(crate::i18n::tr("\nWindows обнаружила сеть «Общедоступная». Только для своей доверенной сети выберите Параметры → Сеть и Интернет → Wi-Fi или Ethernet → свойства подключения → «Частная»."));
                }
            }
            _ => msg.push_str(crate::i18n::tr(
                "\nПрофиль сети проверить не удалось. Проверьте свойства подключения Windows.",
            )),
        }
    });
}

impl App {
    pub(super) fn launch(&mut self) {
        self.mode_ui = Default::default();
        self.restart = None;
        let result = (|| -> Result<_> {
            ensure!(
                !self.profile.is_empty()
                    && self
                        .profile
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
                "Профиль допускает латиницу, цифры, - и _"
            );
            let port = self.port.parse::<u16>()?;
            ensure!(port > 0, "Укажите порт 1–65535");
            let ip = self.bind.checked_sub(1).map(|i| self.interfaces[i].0);
            let path = std::env::current_exe()?
                .with_file_name("profiles-plus")
                .join(&self.profile);
            Node::bind(ip, port, &path)
        })();
        match result {
            Ok(n) => {
                network_status(&n);
                self.remotes = n
                    .known()
                    .1
                    .into_iter()
                    .map(|d| Remote {
                        peer: d.peer,
                        history: History::new(),
                        online: false,
                        polling: false,
                        worker: d.access != Access::Monitor,
                        access: format!("{:?}", d.access),
                    })
                    .collect();
                self.node = Some(n);
                self.status = crate::i18n::tr("Узел запущен · поиск устройств включён").into();
            }
            Err(e) => self.status = crate::i18n::trs(format!("Не удалось запустить узел · {e:#}")),
        }
    }
    pub(super) fn advanced(&mut self, ui: &mut Ui) {
        ui.heading(crate::i18n::tr("Дополнительно"));
        if self.node.is_some() {
            field(ui, crate::i18n::tr("IPv4 или IPv4:порт"), &mut self.addr);
            if ui
                .add_enabled(
                    !self.busy,
                    egui::Button::new(crate::i18n::tr("Добавить по адресу")),
                )
                .clicked()
            {
                let input = self.addr.trim().to_string();
                self.background(move |n| {
                    let addr = if input.contains(':') {
                        input.parse()?
                    } else {
                        Addr::new(input.parse()?, crate::prefs::get().port)
                    };
                    n.manual(addr)?;
                    Ok(Event::Found)
                });
            }
            ui.separator();
        }
        ui.radio_value(
            &mut self.bind,
            0,
            crate::i18n::tr("Все частные IPv4 (автоматически)"),
        );
        for (i, (ip, prefix)) in self.interfaces.iter().enumerate() {
            ui.radio_value(&mut self.bind, i + 1, format!("{ip}/{prefix}"));
        }
        field(ui, crate::i18n::tr("Порт TCP и UDP"), &mut self.port);
        field(ui, crate::i18n::tr("Профиль"), &mut self.profile);
        if self.node.is_some() {
            ui.label(crate::i18n::tr("Смена настроек остановит узел. Автоматический выбор восстановится при следующем запуске программы."));
        }
        if ui
            .add_enabled(
                !self.busy,
                egui::Button::new(crate::i18n::tr("Применить и запустить узел")),
            )
            .clicked()
        {
            if let Some(old) = self.node.take() {
                old.shutdown();
                self.restart = Some((Arc::downgrade(&old), Instant::now()));
            }
            self.remotes.clear();
            self.selected = 0;
            self.clear_selection();
            self.confirm = None;
            self.desk = Default::default();
            self.status =
                crate::i18n::tr("Нажмите «Применить и запустить узел» после остановки").into();
            if self.restart.is_none() {
                self.launch();
            } else {
                self.status = crate::i18n::tr("Перезапуск узла…").into();
            }
        }
    }
    fn connect_device(&mut self, p: Peer, name: String) {
        self.waiting = Some(p);
        self.background(move |n| Ok(Event::Pair(p, n.pair(p, name)?)));
    }
    pub(super) fn links(&mut self, ui: &mut Ui, n: &Node) {
        ui.heading(crate::i18n::tr("Устройства в локальной сети"));
        let ips =
            n.id.nets()
                .iter()
                .map(|(ip, _)| format!("{ip}:{}", n.id.addr.port()))
                .collect::<Vec<_>>()
                .join(", ");
        ui.label(crate::i18n::trs(format!(
            "Этот ПК · {} · {} · {ips}",
            n.name,
            release::VERSION
        )));
        ui.horizontal_wrapped(|ui| {
            let mut allow_self = n.allow_link_self();
            if ui
                .checkbox(
                    &mut allow_self,
                    crate::i18n::tr("Разрешить BlackFox Link использовать этот ПК для нейросетей"),
                )
                .changed()
                && let Err(e) = n.set_allow_link_self(allow_self)
            {
                self.status = e.to_string();
            }
            let api_port = n.integration.port();
            if api_port > 0 {
                ui.small(crate::i18n::trs(format!(
                    "API интеграции: 127.0.0.1:{api_port}"
                )));
            }
        });
        ui.horizontal_wrapped(|ui| {
            let mut auto = n.updates.auto.load(std::sync::atomic::Ordering::Relaxed);
            if ui
                .checkbox(&mut auto, crate::i18n::tr("Обновлять автоматически"))
                .changed()
                && let Err(e) = n.set_auto(auto)
            {
                self.status = e.to_string()
            }
            if ui.button(crate::i18n::tr("Обновить сейчас")).clicked() {
                n.updates.request()
            }
            ui.label(n.updates.status.lock().unwrap().as_str());
        });
        if release::PUBLIC.is_empty() {
            ui.colored_label(
                Color32::YELLOW,
                crate::i18n::tr(
                    "Нет ключа выпуска. Для обновлений соберите программу с release.pub.",
                ),
            );
        }
        if n.id.current().ip().is_loopback() {
            ui.colored_label(Color32::YELLOW,crate::i18n::tr("Доступен только этот ПК. Проверьте подключение к локальной сети и перезапустите узел."));
        }
        let warning = n.network.lock().unwrap().clone();
        if !warning.is_empty() {
            ui.colored_label(Color32::YELLOW, warning);
        }
        let (incoming, outgoing) = n.known();
        let devices = n.devices();
        let mut rows: Vec<_> = devices
            .iter()
            .map(|d| (d.peer, d.name.clone(), true))
            .collect();
        if let Some(p) = self.waiting
            && !rows.iter().any(|r| r.0.key == p.key)
        {
            rows.push((p, crate::i18n::tr("Запрос отправлен").to_owned(), false));
        }
        for d in outgoing.iter().chain(&incoming) {
            if !rows.iter().any(|(p, _, _)| p.key == d.peer.key) {
                rows.push((d.peer, d.name.clone(), false));
            }
        }
        if rows.is_empty() {
            ui.label(crate::i18n::tr(
                "Идёт поиск… Откройте OnePC Plus на втором компьютере.",
            ));
        }
        for (p, name, seen) in rows {
            let grant = incoming.iter().find(|d| d.peer.key == p.key);
            let remote = self.remotes.iter().find(|r| r.peer.key == p.key);
            let online = remote.is_some_and(|r| r.online);
            let waiting = self.waiting.is_some_and(|w| w.key == p.key);
            let receiving = grant.is_some() && n.receiving(p.key);
            let changed = n.changed(p, &name);
            let status = if waiting {
                crate::i18n::tr("ждёт подтверждения")
            } else if online {
                crate::i18n::tr("подключено")
            } else if receiving {
                crate::i18n::tr("подключено · входящее")
            } else if seen {
                crate::i18n::tr("можно подключить")
            } else {
                crate::i18n::tr("нет связи")
            };
            ui.separator();
            ui.push_id(p.key, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(&name);
                    let version = devices
                        .iter()
                        .find(|d| d.peer == p)
                        .and_then(|d| d.version.clone())
                        .or_else(|| n.updates.version(p.key));
                    ui.label(version.as_deref().unwrap_or(if seen {
                        crate::i18n::tr("Обновите вручную")
                    } else {
                        crate::i18n::tr("Версия неизвестна")
                    }));
                    ui.monospace(p.addr.to_string());
                    ui.label(status);
                    if changed {
                        ui.colored_label(Color32::YELLOW, crate::i18n::tr("Ключ устройства изменился"));
                    }
                });
                if let Some(d) = grant {
                    ui.label(crate::i18n::trs(format!("Доступ к этому ПК · {}", level(d.access))));
                }
                if let Some(d) = outgoing.iter().find(|d| d.peer.key == p.key) {
                    ui.label(crate::i18n::trs(format!("Доступ к удалённому ПК · {}", level(d.access))));
                }
                if let Some(d) = grant
                    && d.access != Access::Monitor
                {
                    let mut trusted = n.settings.lock().unwrap().agent_trusted_peers.contains(&p.key);
                    if ui
                        .checkbox(
                            &mut trusted,
                            crate::i18n::tr("Доверенная пара: агент и копирование с этого ПК работают здесь без подтверждений"),
                        )
                        .on_hover_text(crate::i18n::tr("Без вопросов владельцу выполняются команды и правки файлов агента, запущенного на том ПК, и создаются новые файлы и папки, которые с него копируют. Существующие файлы копирование не заменяет. Удаление и запуск программ вручную по-прежнему спрашивают. Запреты (антивирус, брандмауэр, UAC) действуют всегда. Включайте только для своего ПК."))
                        .changed()
                    {
                        // Включение заново — решение владельца: прежняя остановка больше не действует.
                        if trusted {
                            n.agent.resume(p.key);
                        }
                        if let Err(e) = n.set_agent_trusted(p.key, trusted) {
                            self.status = e.to_string();
                        }
                    }
                    if trusted && n.agent.is_paused(p.key) {
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(Color32::YELLOW, crate::i18n::tr("Вы остановили действия этого ПК, и теперь он снова спрашивает подтверждение."));
                            if ui.button(crate::i18n::tr("Снова доверять")).clicked()
                                && let Err(e) = n.resume_trust(p.key)
                            {
                                self.status = e.to_string();
                            }
                        });
                    }
                }
                if grant.is_some() || outgoing.iter().any(|d| d.peer.key == p.key) {
                    let mut allow_peer = n.allow_link_peer_local(p.key);
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .checkbox(
                                &mut allow_peer,
                                crate::i18n::tr("Разрешить BlackFox Link использовать устройство для нейросетей"),
                            )
                            .changed()
                            && let Err(e) = n.set_allow_link_peer(p.key, allow_peer)
                        {
                            self.status = e.to_string();
                        }
                        let remote_link = n
                            .integration
                            .remotes
                            .lock()
                            .unwrap()
                            .get(&p.key)
                            .and_then(|r| r.link.clone());
                        if allow_peer && !remote_link.as_ref().is_some_and(|l| l.allow_link) {
                            ui.small(crate::i18n::tr("Включите также на удалённом ПК"));
                        } else if let Some(l) = remote_link
                            && l.agent_running
                        {
                            ui.colored_label(
                                Color32::LIGHT_GREEN,
                                crate::i18n::trs(format!(
                                    "Агент Link активен ({})",
                                    l.link_version.as_deref().unwrap_or("OK")
                                )),
                            );
                        }
                    });
                    if let Some(w) = n.integration.active_workload(p.key) {
                        ui.colored_label(
                            Color32::from_rgb(255, 200, 90),
                            crate::i18n::trs(format!(
                                "● BlackFox Link нагружает устройство: {} · {} {}",
                                w.engine, w.model_label, w.layers
                            )),
                        );
                    }
                }
                if n.mutual(p.key) {
                    self.mode_panel(ui, n, p);
                } else if grant.is_some() || outgoing.iter().any(|d| d.peer.key == p.key) {
                    ui.small(
                        crate::i18n::tr("Для единого компьютера подключитесь в обе стороны с полным доступом."),
                    );
                }
                ui.horizontal_wrapped(|ui| {
                    if !online
                        && ui
                            .add_enabled(!self.busy, egui::Button::new(crate::i18n::tr("Подключить")))
                            .clicked()
                    {
                        if changed {
                            self.confirm = Some((p, name.clone()))
                        } else {
                            self.connect_device(p, name.clone())
                        }
                    }
                    if (grant.is_some() || outgoing.iter().any(|d| d.peer.key == p.key))
                        && ui.button(crate::i18n::tr("Забыть устройство")).clicked()
                    {
                        self.status = match n.forget(p.key) {
                            Ok(()) => crate::i18n::tr("Устройство забыто. Локальные разрешения отозваны.").into(),
                            Err(e) => format!("{e:#}"),
                        };
                        self.remotes.retain(|r| r.peer.key != p.key);
                        self.selected = 0;
                        self.clear_selection();
                    }
                });
            });
        }
        if let Some((p, name)) = self.confirm.clone()
            && n.prompts.lock().unwrap().is_empty()
        {
            egui::Modal::new("changed".into()).show(ui.ctx(),|ui|{
 ui.heading(crate::i18n::tr("Изменился ключ устройства"));
 ui.label(crate::i18n::trs(format!("{name} ({}) · Подтвердите замену только после проверки второго ПК. Старую запись можно забыть отдельно.",p.addr)));
 if ui.button(crate::i18n::tr("Отмена")).clicked(){self.confirm=None;}
 if ui.button(crate::i18n::tr("Подключить с новым ключом")).clicked(){self.confirm=None;self.connect_device(p,name);}
 });
        }
        ui.separator();
        ui.label(crate::i18n::trs(format!("Если устройств нет или подключение не проходит, разрешите OnePC Plus на обоих ПК в брандмауэре Windows только для частных сетей (входящие TCP и UDP, порт {}). При блокировке поиска добавьте адрес вручную.",n.id.addr.port())));
        ui.collapsing(crate::i18n::tr("Дополнительно"), |ui| {
            self.advanced(ui)
        });
    }
}
fn level(a: Access) -> &'static str {
    match a {
        Access::Monitor => crate::i18n::tr("мониторинг"),
        Access::Full => crate::i18n::tr("полный"),
        Access::Control => crate::i18n::tr("полный + управление окнами"),
    }
}
