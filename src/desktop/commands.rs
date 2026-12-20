use super::{model::*, work::*, *};
use egui::{Key, Vec2};

impl Workspace {
    pub fn items(&self, env: &Env<'_>, id: Id) -> Vec<Item> {
        if id == 0 {
            return env
                .hosts
                .iter()
                .filter_map(|h| self.groups.get(&h.id))
                .flatten()
                .cloned()
                .collect();
        }
        if let Some(Pane::Files(f)) = self.panes.get(&id) {
            let needle = f.filter.to_lowercase();
            return f
                .rows
                .iter()
                .filter(|i| needle.is_empty() || i.name().to_lowercase().contains(&needle))
                .cloned()
                .collect();
        }
        vec![]
    }
    pub fn folder(&self, id: Id) -> Option<Item> {
        if id == 0 {
            return self.roots.get(&self.default_host).cloned();
        }
        if let Some(Pane::Files(f)) = self.panes.get(&id)
            && !f.root.path.is_empty()
        {
            return Some(f.root.clone());
        }
        None
    }
    pub fn open(&mut self, env: &Env<'_>, id: Id, i: Item, wanted: Option<Target>) {
        if !env.hosts.iter().any(|h| h.id == i.host) {
            self.message = crate::i18n::tr("Машина недоступна").into();
            return;
        }
        if i.path.to_lowercase().ends_with(".lnk") && !i.dir {
            self.inspect(env.node, id, i, true, wanted);
            return;
        }
        if i.dir && wanted.is_none_or(|h| h == i.host) {
            if id == 0 {
                self.explorer(env.node, i)
            } else {
                self.navigate(env.node, id, i)
            }
            return;
        }
        // Only programs have interchangeable installations. Never substitute
        // a same-named document on a different machine.
        if !i.dir && i.path.to_lowercase().ends_with(".exe") {
            let mut app = Program {
                name: i.name(),
                locations: vec![],
            };
            for h in env.hosts {
                if h.id == i.host {
                    app.locations.push((h, &i.path));
                    continue;
                }
                if let Some(s) = env.data.get(&h.id) {
                    for (_, path) in &s.programs {
                        if Path::new(path)
                            .file_name()
                            .is_some_and(|n| n.eq_ignore_ascii_case(i.name()))
                        {
                            app.locations.push((h, path))
                        }
                    }
                }
            }
            if let Some((host, path)) = choose(&app, wanted) {
                self.dialog = Some(Dialog::Confirm(Change::Open(Item {
                    host: host.id,
                    path: path.into(),
                    dir: false,
                })));
                return;
            }
            self.message = crate::i18n::tr("На выбранном ПК программа не найдена в «Пуске»").into();
            return;
        }
        if let Some(host) = wanted
            && host != i.host
        {
            if let Some(root) = self.roots.get(&host) {
                self.dialog = Some(Dialog::Confirm(Change::Copy(
                    vec![i],
                    root.clone(),
                    false,
                    true,
                )))
            } else {
                self.message = crate::i18n::tr("Нет доступа к рабочему столу назначения").into()
            }
        } else {
            self.dialog = Some(Dialog::Confirm(Change::Open(i)))
        }
    }
    fn clip(&mut self, cut: bool) {
        if !self.selection.items.is_empty() {
            self.clipboard = Some((self.selection.items.clone(), cut));
            self.message = format!(
                "{} · {}",
                if cut {
                    crate::i18n::tr("Вырезано")
                } else {
                    crate::i18n::tr("В буфере")
                },
                self.selection.items.len()
            );
        }
    }
    fn paste(&mut self, dest: Option<Item>) {
        if let Some((items, cut)) = &self.clipboard
            && let Some(dest) = dest
        {
            self.dialog = Some(Dialog::Confirm(Change::Copy(
                items.clone(),
                dest,
                *cut,
                false,
            )))
        } else {
            self.message = crate::i18n::tr("Выберите папку и скопируйте файлы").into()
        }
    }
    fn rename(&mut self) {
        if let [i] = self.selection.items.as_slice() {
            self.dialog = Some(Dialog::Name(i.clone(), None, i.name().to_string()));
            self.focus_edit = true
        }
    }
    fn recycle(&mut self) {
        if !self.selection.items.is_empty() {
            self.dialog = Some(Dialog::Confirm(Change::Recycle(
                self.selection.items.clone(),
            )))
        }
    }
    fn undo(&mut self) {
        match self.undo.pop() {
            Some(Undo::Layout(l)) => {
                self.layout = l;
                self.dirty = true
            }
            Some(Undo::Files(c)) => self.dialog = Some(Dialog::Confirm(c)),
            None => self.message = crate::i18n::tr("Нечего отменять").into(),
        }
    }
    pub fn shortcuts(&mut self, env: &Env<'_>) {
        if self.dialog.is_some() || self.menu.is_some() || self.start {
            return;
        }
        let ctx = env.ctx;
        let id = self.stack.active;
        if ctx.wants_keyboard_input() || matches!(self.panes.get(&id), Some(Pane::Stream(..))) {
            return;
        }
        if self.selection.scope != id {
            self.selection = Selection {
                scope: id,
                items: vec![],
            }
        }
        let key = |key| ctx.input(|i| i.key_pressed(key));
        let ctrl = ctx.input(|i| i.modifiers.ctrl);
        let event = |kind| {
            ctx.input(|i| {
                i.events.iter().any(|e| {
                    matches!(
                        (kind, e),
                        (0, egui::Event::Copy) | (1, egui::Event::Cut) | (2, egui::Event::Paste(_))
                    )
                })
            })
        };
        if ctrl && key(Key::C) || event(0) {
            self.clip(false)
        } else if ctrl && key(Key::X) || event(1) {
            self.clip(true)
        } else if ctrl && (key(Key::V) || ctx.input(|i| i.key_released(Key::V))) || event(2) {
            self.paste(self.folder(id))
        } else if ctrl && key(Key::A) {
            self.selection.items = self.items(env, id)
        } else if ctrl && key(Key::Z) {
            self.undo()
        } else if key(Key::Delete) {
            self.recycle()
        } else if key(Key::F2) {
            self.rename()
        } else if key(Key::F5) {
            self.refresh = true
        } else if key(Key::Enter)
            && let Some(i) = self.selection.items.last().cloned()
        {
            self.open(env, id, i, None)
        } else if let Some(tiles) = self.tiles.get(&id) {
            for (k, d) in [
                (Key::ArrowLeft, -Vec2::X),
                (Key::ArrowRight, Vec2::X),
                (Key::ArrowUp, -Vec2::Y),
                (Key::ArrowDown, Vec2::Y),
            ] {
                if key(k) {
                    self.selection.arrow(id, tiles, d);
                    self.scroll_to = self.selection.items.last().cloned();
                }
            }
        }
    }
    pub fn context(&mut self, env: &Env<'_>) {
        let Some((pos, id, item)) = self.menu.clone() else {
            return;
        };
        let mut close = false;
        let mut submenu = false;
        let menu = egui::Area::new("shell-context".into())
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .movable(false)
            .show(env.ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(218.);
                    let folder = self.folder(id);
                    if let Some(i) = item.clone() {
                        if ui.button(crate::i18n::tr("Открыть     Enter")).clicked() {
                            self.open(env, id, i.clone(), None)
                        }
                        if i.name().to_lowercase().ends_with(".exe")
                            && ui
                                .button(crate::i18n::tr("Открыть на исходном ПК"))
                                .clicked()
                        {
                            self.open(env, id, i.clone(), Some(i.host))
                        }
                        if i.dir && ui.button(crate::i18n::tr("В новом окне")).clicked() {
                            self.explorer(env.node, i.clone())
                        }
                        submenu |= ui
                            .menu_button(
                                crate::i18n::tr("Открыть на другой машине"),
                                |ui| {
                                    for h in env.hosts.iter().filter(|h| h.id != i.host) {
                                        if ui.button(&h.label).clicked() {
                                            self.open(env, id, i.clone(), Some(h.id));
                                            close = true;
                                            ui.close_menu()
                                        }
                                    }
                                    if env.hosts.len() == 1 {
                                        ui.label(crate::i18n::tr("Другие ПК недоступны"));
                                    }
                                },
                            )
                            .inner
                            .is_some();
                        ui.separator();
                        if ui
                            .button(crate::i18n::tr("Копировать     Ctrl+C"))
                            .clicked()
                        {
                            self.clip(false)
                        }
                        if ui
                            .button(crate::i18n::tr("Вырезать          Ctrl+X"))
                            .clicked()
                        {
                            self.clip(true)
                        }
                        if ui.button(crate::i18n::tr("В Проводник Windows…")).clicked()
                        {
                            self.dialog = Some(Dialog::Confirm(Change::Export(
                                self.selection.items.clone(),
                            )))
                        }
                        if ui.button(crate::i18n::tr("Переименовать     F2")).clicked()
                        {
                            self.rename()
                        }
                        if ui.button(crate::i18n::tr("В корзину     Delete")).clicked() {
                            self.recycle()
                        }
                        if ui.button(crate::i18n::tr("Свойства")).clicked() {
                            self.inspect(env.node, id, i.clone(), false, None)
                        }
                        if let Some(root) = self.roots.get(&i.host)
                            && ui.button(crate::i18n::tr("Ярлык на столе")).clicked()
                        {
                            self.dialog = Some(Dialog::Name(
                                root.clone(),
                                Some(i.path.clone()),
                                i.name().into(),
                            ));
                            self.focus_edit = true;
                        }
                    } else if id == 0 {
                        ui.label(crate::i18n::tr("Личный стол для вставки"));
                        for h in env.hosts {
                            if ui
                                .selectable_value(&mut self.default_host, h.id, &h.label)
                                .clicked()
                            {
                                close = true
                            }
                        }
                        ui.separator();
                        let mut free = self.layout.free;
                        if ui
                            .checkbox(&mut free, crate::i18n::tr("Свободная раскладка"))
                            .changed()
                        {
                            self.remember(Undo::Layout(self.layout.clone()));
                            self.layout.free = free;
                            self.dirty = true
                        }
                        if ui.button(crate::i18n::tr("Упорядочить по имени")).clicked()
                        {
                            self.remember(Undo::Layout(self.layout.clone()));
                            let mut items = self.items(env, 0);
                            items.sort_by_key(|a| a.name().to_lowercase());
                            for i in &items {
                                self.layout.positions.remove(&i.key());
                            }
                            self.layout.arrange(&items, self.desktop_width, &[]);
                            self.dirty = true;
                        }
                        if ui.button(crate::i18n::tr("Обои…")).clicked() {
                            self.dialog = Some(Dialog::Wallpaper(self.layout.wallpaper.clone()));
                            self.focus_edit = true
                        }
                    }
                    let dest = item.filter(|i| i.dir).or(folder);
                    if let Some(dest) = dest {
                        ui.separator();
                        submenu |= ui
                            .menu_button(crate::i18n::tr("Создать"), |ui| {
                                if ui.button(crate::i18n::tr("Папку")).clicked() {
                                    self.dialog = Some(Dialog::NewFolder(
                                        dest.clone(),
                                        crate::i18n::tr("Новая папка").into(),
                                    ));
                                    close = true;
                                    self.focus_edit = true;
                                    ui.close_menu()
                                }
                                if ui.button(crate::i18n::tr("Ярлык")).clicked() {
                                    self.dialog = Some(Dialog::Name(
                                        dest.clone(),
                                        Some(String::new()),
                                        crate::i18n::tr("Ярлык").into(),
                                    ));
                                    close = true;
                                    self.focus_edit = true;
                                    ui.close_menu()
                                }
                            })
                            .inner
                            .is_some();
                        if ui
                            .add_enabled(
                                self.clipboard.is_some(),
                                egui::Button::new(crate::i18n::tr("Вставить     Ctrl+V")),
                            )
                            .clicked()
                        {
                            self.paste(Some(dest))
                        }
                    }
                    if ui.button(crate::i18n::tr("Отменить     Ctrl+Z")).clicked() {
                        self.undo()
                    }
                    if ui.button(crate::i18n::tr("Обновить     F5")).clicked() {
                        self.refresh = true
                    }
                });
            });
        if close
            || self.dialog.is_some()
            || env.ctx.input(|i| i.pointer.primary_clicked()) && !submenu
        {
            self.menu = None
        }
        if menu.response.clicked_elsewhere() && !submenu {
            self.menu = None
        }
    }
    pub fn modal(&mut self, env: &Env<'_>) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        let mut done = false;
        let mut next = None;
        let response = egui::Modal::new("shell-modal".into()).show(env.ctx, |ui| {
            ui.set_width(440_f32.min(env.ctx.screen_rect().width() * 0.85));
            let mut edit = |ui: &mut Ui, text: &mut String| {
                let r = ui.add(egui::TextEdit::singleline(text).desired_width(f32::INFINITY));
                if self.focus_edit {
                    r.request_focus();
                    self.focus_edit = false
                }
            };
            let submit = |ui: &mut Ui| {
                ui.button(crate::i18n::tr("Продолжить")).clicked() || ui.input(|i| i.key_pressed(Key::Enter))
            };
            match &mut dialog {
                Dialog::Message(s) => {
                    ui.heading("OnePC");
                    ui.label(s.as_str());
                }
                Dialog::Name(i, target, name) => {
                    ui.heading(if target.is_some() {
                        crate::i18n::tr("Создать ярлык")
                    } else {
                        crate::i18n::tr("Переименовать")
                    });
                    ui.label(i.label());
                    ui.label(crate::i18n::tr("Имя"));
                    edit(ui, name);
                    if let Some(dest) = target.as_mut() {
                        ui.label(crate::i18n::tr("Полный путь на этом ПК"));
                        edit(ui, dest)
                    }
                    if submit(ui) {
                        if shell::leaf(name).is_err() {
                            ui.label(crate::i18n::tr("Проверьте имя"));
                        } else if let Some(dest) = target {
                            let name = if name.to_lowercase().ends_with(".lnk") {
                                name.clone()
                            } else {
                                format!("{name}.lnk")
                            };
                            if let Ok(child) = i.child(&name, false) {
                                next = Some(Change::Create(child, Some(dest.clone())))
                            }
                        } else {
                            next = Some(Change::Rename(i.clone(), name.clone()))
                        }
                    }
                }
                Dialog::NewFolder(i, name) => {
                    ui.heading(crate::i18n::tr("Создать папку"));
                    ui.label(i.label());
                    edit(ui, name);
                    if submit(ui)
                        && let Ok(child) = i.child(name, true)
                    {
                        next = Some(Change::Create(child, None))
                    }
                }
                Dialog::Wallpaper(path) => {
                    ui.heading(crate::i18n::tr("Обои"));
                    ui.label(crate::i18n::tr("Локальный файл PNG или JPEG"));
                    edit(ui, path);
                    if ui.button(crate::i18n::tr("Применить")).clicked() {
                        self.wallpaper(env.node, path.clone());
                        done = true
                    }
                    if ui.button(crate::i18n::tr("Вернуть фон OnePC")).clicked() {
                        self.wallpaper(env.node, String::new());
                        done = true
                    }
                }
                Dialog::Confirm(action) => {
                    ui.heading(crate::i18n::tr("Подтверждение"));
                    if let Change::Open(item)=action{
                        ui.strong(env.label(item.host));
                        if item.host.is_some(){
                            ui.label(crate::i18n::tr("Окно откроется на выбранном ПК. Для показа здесь выберите его через «Окна ПК»."));
                        }
                        if item.path.to_lowercase().ends_with(".exe") && let Some(h)=env.hosts.iter().find(|h|h.id==item.host){
                            let rating=h.profile.score(h.load,h.free).map_or_else(||crate::i18n::tr("батарея или полноэкранная игра").into(),|v|crate::i18n::trs(format!("оценка {v:.2}")));
                            ui.label(crate::i18n::trs(format!("Профиль узла · {rating} · CPU {:.0}% · свободно {:.1} ГиБ",h.load,h.free)));
                        }
                    }
                    egui::ScrollArea::vertical()
                        .max_height(220.)
                        .show(ui, |ui| {
                            ui.label(action.description());
                        });
                    if ui
                        .add_enabled(!self.busy(), egui::Button::new(crate::i18n::tr("Подтвердить")))
                        .clicked()
                    {
                        if matches!(action, Change::Copy(_, _, true, _)) {
                            self.clipboard = None
                        }
                        self.request = Some(action.clone());
                        done = true;
                    }
                }
                Dialog::Windows(p, windows) => {
                    ui.heading(env.label(Some(*p)));
                    ui.label(crate::i18n::tr("Выберите окно для показа на общем столе"));
                    if windows.is_empty() {
                        ui.label(crate::i18n::tr("Нет доступных окон"));
                    }
                    egui::ScrollArea::vertical()
                        .max_height(310.)
                        .show(ui, |ui| {
                            for w in windows {
                                if ui.button(format!("{} · {}", w.title, w.pid)).clicked() {
                                    let view = view::Viewer::embedded(
                                        env.node.clone(),
                                        *p,
                                        w.clone(),
                                        env.ctx.clone(),
                                    );
                                    let id = self.stack.open(self.area.unwrap());
                                    self.panes.insert(
                                        id,
                                        Pane::Stream(*p, w.title.clone(), Box::new(view)),
                                    );
                                    done = true;
                                }
                            }
                        });
                }
            }
            if ui.button(crate::i18n::tr("Закрыть")).clicked() {
                done = true
            }
        });
        if let Some(c) = next {
            self.dialog = Some(Dialog::Confirm(c))
        } else if !done && !response.should_close() {
            self.dialog = Some(dialog)
        }
    }
}
