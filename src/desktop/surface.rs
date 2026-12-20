use super::{model::*, work::*, *};
use egui::{
    Align2, CursorIcon, FontId, Order, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2, pos2, vec2,
};
const SKY: Color32 = Color32::from_rgb(110, 205, 248);
const MINT: Color32 = Color32::from_rgb(134, 224, 193);
const PANEL: Color32 = Color32::from_rgb(26, 36, 48);
const ACTIVE: Color32 = Color32::from_rgb(38, 81, 111);
const UV: Rect = Rect::from_min_max(Pos2::ZERO, pos2(1., 1.));
fn short(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.into()
    } else {
        format!(
            "{}…",
            s.chars().take(n.saturating_sub(1)).collect::<String>()
        )
    }
}
fn caption(p: &egui::Painter, at: Pos2, s: &str, size: f32, c: Color32) {
    p.text(at, Align2::CENTER_CENTER, s, FontId::proportional(size), c);
}
impl Workspace {
    pub fn escape(&mut self) -> bool {
        if self.dialog.take().is_some() || self.menu.take().is_some() || self.drag.take().is_some()
        {
            return false;
        }
        if self.start {
            self.start = false;
            return false;
        }
        if let Some(Pane::Stream(_, _, view)) = self.panes.get_mut(&self.stack.active)
            && view.typing()
        {
            view.blur();
            return false;
        }
        true
    }
    pub fn bar(&mut self, ui: &mut Ui, tab: &mut usize, hosts: &[Host]) {
        if ui
            .selectable_label(*tab == 6, crate::i18n::tr("Стол"))
            .on_hover_text(crate::i18n::tr("Показать стол · свернуть все окна"))
            .clicked()
        {
            if *tab == 6 {
                for f in &mut self.stack.frames {
                    f.minimized = true
                }
                self.stack.focus(0);
            }
            *tab = 6;
            self.start = false
        }
        if ui
            .selectable_label(self.start && *tab == 6, crate::i18n::tr("Пуск"))
            .clicked()
        {
            *tab = 6;
            self.start = !self.start
        }
        if ui.button(crate::i18n::tr("+ Проводник")).clicked() {
            *tab = 6;
            self.bar_new = true;
            self.start = false
        }
        ui.menu_button(crate::i18n::tr("Система"), |ui| {
            for (i, s) in [
                crate::i18n::tr("Программы и консоль"),
                crate::i18n::tr("Файлы"),
                crate::i18n::tr("Процессы"),
                crate::i18n::tr("Ресурсы"),
                crate::i18n::tr("Окна и мониторы"),
                crate::i18n::tr("Расчёты"),
            ]
            .iter()
            .enumerate()
            {
                if ui.button(*s).clicked() {
                    *tab = i;
                    self.start = false;
                    ui.close_menu()
                }
            }
            if ui
                .button(if self.windowed {
                    crate::i18n::tr("На весь экран")
                } else {
                    crate::i18n::tr("Оконный режим")
                })
                .clicked()
            {
                self.windowed = !self.windowed;
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Fullscreen(!self.windowed));
                ui.close_menu()
            }
        });
        ui.menu_button(crate::i18n::tr("Окна ПК"), |ui| {
            if hosts.len() == 1 {
                ui.label(crate::i18n::tr("Нет подключённых ПК"));
            }
            for h in hosts {
                if let Some(p) = h.id
                    && ui.button(&h.label).clicked()
                {
                    self.enumerate = Some(p);
                    *tab = 6;
                    ui.close_menu()
                }
            }
            ui.separator();
            if ui.button(crate::i18n::tr("Весь монитор…")).clicked() {
                *tab = 4;
                ui.close_menu()
            }
        });
        if !self.stack.frames.is_empty() {
            ui.separator();
            let mut ids: Vec<_> = self.panes.keys().copied().collect();
            ids.sort_unstable();
            for id in ids {
                let title = self.panes[&id].title();
                let selected = self.stack.active == id && *tab == 6;
                if ui
                    .selectable_label(selected, short(&title, 18))
                    .on_hover_text(title)
                    .clicked()
                {
                    *tab = 6;
                    if selected {
                        self.stack.hide(id, false)
                    } else {
                        self.stack.focus(id)
                    }
                }
            }
        }
    }
    fn launcher(&mut self, env: &Env<'_>) {
        if !self.start {
            return;
        }
        let area = self.area.unwrap();
        let size = vec2(475., 480.).min(area.size());
        let window = egui::Area::new("start-menu".into())
            .order(Order::Foreground)
            .fixed_pos(area.left_bottom() - vec2(0., size.y))
            .movable(false)
            .show(env.ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(size.x - 24.);
                    ui.heading(crate::i18n::tr("Пуск"));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.search)
                            .hint_text(crate::i18n::tr("Программы, файлы и папки обеих машин"))
                            .desired_width(f32::INFINITY),
                    );
                    let needle = self.search.to_lowercase();
                    ui.horizontal_wrapped(|ui| {
                        for h in env.hosts {
                            if ui
                                .button(crate::i18n::trs(format!("Диски · {}", h.label)))
                                .clicked()
                            {
                                self.explorer(env.node, Item::folder(h.id, String::new()));
                                self.start = false
                            }
                        }
                    });
                    egui::ScrollArea::vertical()
                        .max_height((size.y - 114.).max(80.))
                        .show(ui, |ui| {
                            let items = self.items(env, 0);
                            if !needle.is_empty() {
                                for i in items
                                    .iter()
                                    .filter(|i| i.name().to_lowercase().contains(&needle))
                                {
                                    if ui
                                        .button(format!("{}   ·   {}", i.name(), env.label(i.host)))
                                        .clicked()
                                    {
                                        self.open(env, 0, i.clone(), None);
                                        self.start = false
                                    }
                                }
                            }
                            let apps = catalog(env.hosts, env.data);
                            let results: Vec<_> =
                                apps.iter().filter(|(k, _)| k.contains(&needle)).collect();
                            if results.is_empty() {
                                ui.label(crate::i18n::tr("Нет программ по запросу"));
                            }
                            egui::ScrollArea::vertical()
                                .id_salt("start-apps")
                                .max_height((size.y - 125.).max(80.))
                                .show_rows(ui, 23., results.len(), |ui, range| {
                                    for idx in range {
                                        let app = results[idx].1;
                                        ui.horizontal(|ui| {
                                            if let Some((h, path)) = choose(app, None) {
                                                let r = ui
                                                    .add_sized(
                                                        [184., 21.],
                                                        egui::Button::new(short(app.name, 24))
                                                            .truncate(),
                                                    )
                                                    .on_hover_text(crate::i18n::trs(format!(
                                                        "Авто · {} · {path}",
                                                        h.label
                                                    )));
                                                if r.clicked() {
                                                    self.dialog =
                                                        Some(Dialog::Confirm(Change::Open(Item {
                                                            host: h.id,
                                                            path: path.into(),
                                                            dir: false,
                                                        })));
                                                    self.start = false
                                                }
                                            }
                                            for (h, path) in &app.locations {
                                                if ui
                                                    .small_button(short(&h.label, 12))
                                                    .on_hover_text(*path)
                                                    .clicked()
                                                {
                                                    self.dialog =
                                                        Some(Dialog::Confirm(Change::Open(Item {
                                                            host: h.id,
                                                            path: path.to_string(),
                                                            dir: false,
                                                        })));
                                                    self.start = false
                                                }
                                            }
                                        });
                                    }
                                });
                        });
                });
            });
        if window.response.clicked_elsewhere()
            && env
                .ctx
                .input(|i| i.pointer.interact_pos().is_some_and(|p| area.contains(p)))
        {
            self.start = false
        }
    }
    fn paint_icon(
        &self,
        ui: &Ui,
        env: &Env<'_>,
        i: &Item,
        response: &egui::Response,
        selected: bool,
        desk: bool,
    ) {
        let r = response.rect;
        let hover = response.hovered();
        let p = ui.painter();
        let color = if i.host.is_some() { MINT } else { SKY };
        if selected || hover {
            p.rect_filled(
                r,
                5.,
                if selected {
                    ACTIVE
                } else {
                    Color32::from_white_alpha(28)
                },
            );
            if selected {
                p.rect_stroke(r, 5., Stroke::new(1_f32, color), StrokeKind::Inside);
            }
        }
        let center = if desk {
            r.center_top() + vec2(0., 26.)
        } else {
            r.left_center() + vec2(17., 0.)
        };
        let size = if desk { 40. } else { 21. };
        let icon = Rect::from_center_size(center, Vec2::splat(size));
        if let Some(tex) = self.icons.get(i) {
            p.image(tex.id(), icon, UV, Color32::WHITE);
        } else if i.dir {
            p.rect_filled(
                Rect::from_min_size(
                    icon.min + vec2(0., size * 0.12),
                    vec2(size * 0.5, size * 0.32),
                ),
                3.,
                Color32::from_rgb(215, 157, 61),
            );
            p.rect_filled(
                Rect::from_min_size(icon.min + vec2(0., size * 0.25), vec2(size, size * 0.65)),
                3.,
                Color32::from_rgb(255, 201, 98),
            );
        } else {
            p.rect_filled(
                icon.shrink2(vec2(size * 0.13, 1.)),
                2.,
                Color32::from_gray(212),
            );
            p.hline(
                icon.x_range().shrink(size * 0.25),
                center.y,
                Stroke::new(2_f32, ACTIVE),
            );
        }
        if i.path.to_lowercase().ends_with(".lnk") {
            caption(p, icon.left_bottom(), "↗", 14., Color32::WHITE)
        }
        if desk {
            let name = short(i.name(), 15);
            let at = r.center_top() + vec2(0., 57.);
            caption(p, at + vec2(1., 1.), &name, 13., Color32::BLACK);
            caption(p, at, &name, 13., Color32::WHITE);
            caption(
                p,
                r.center_top() + vec2(0., 75.),
                &short(env.label(i.host), 16),
                11.,
                color,
            );
        } else {
            let n = ((r.width() - 52.) / 7.).max(4.) as usize;
            p.text(
                r.left_center() + vec2(37., 0.),
                Align2::LEFT_CENTER,
                short(i.name(), n),
                FontId::proportional(14.),
                Color32::WHITE,
            );
        }
    }
    fn grid(&mut self, ui: &mut Ui, env: &Env<'_>, id: Id, items: &[Item]) {
        let desk = id == 0;
        let width = (ui.available_width() - 12.).max(1.);
        let height = ui.available_height();
        if desk {
            self.desktop_width = width;
            self.dirty |= self.layout.arrange(items, width, &[])
        }
        let mut open = None;
        let mut tiles = Vec::with_capacity(items.len());
        egui::ScrollArea::vertical()
            .id_salt(("grid", id))
            .drag_to_scroll(false)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let total = if desk {
                    items
                        .iter()
                        .map(|i| self.layout.at(i).y + CELL.y)
                        .fold(height, f32::max)
                } else {
                    (items.len() as f32 * 29.).max(height)
                };
                self.grids.insert(id, ui.clip_rect());
                let (whole, bg) =
                    ui.allocate_exact_size(vec2(width, total), Sense::click_and_drag());
                let start = ui
                    .input(|i| i.pointer.press_origin().or(i.pointer.interact_pos()))
                    .unwrap_or(whole.min);
                let ctrl = ui.input(|i| i.modifiers.ctrl);
                if bg.clicked() {
                    self.selection = Selection {
                        scope: id,
                        items: vec![],
                    }
                }
                if bg.secondary_clicked() {
                    self.selection = Selection {
                        scope: id,
                        items: vec![],
                    };
                    self.menu = Some((start, id, None));
                }
                if bg.drag_started() {
                    self.drag = Some(Drag {
                        scope: id,
                        start,
                        frame: true,
                        items: if ctrl && self.selection.scope == id {
                            self.selection.items.clone()
                        } else {
                            vec![]
                        },
                    })
                }
                for (idx, i) in items.iter().enumerate() {
                    let r = if desk {
                        Rect::from_min_size(whole.min + self.layout.at(i).to_vec2(), TILE)
                    } else {
                        Rect::from_min_size(
                            whole.min + vec2(0., idx as f32 * 29.),
                            vec2(width, 28.),
                        )
                    };
                    tiles.push((r, i.clone()));
                    if self.scroll_to.as_ref() == Some(i) && id == self.stack.active {
                        ui.scroll_to_rect(r, None);
                        self.scroll_to = None
                    }
                    if !ui.is_rect_visible(r) {
                        continue;
                    }
                    let response = ui
                        .interact(r, ui.id().with((id, i)), Sense::click_and_drag())
                        .on_hover_text(i.label());
                    let selected = self.selection.scope == id && self.selection.items.contains(i);
                    if response.double_clicked() {
                        open = Some(i.clone())
                    } else if response.clicked() {
                        self.selection.pick(id, i.clone(), ctrl)
                    }
                    if response.secondary_clicked() {
                        if !selected {
                            self.selection.pick(id, i.clone(), false)
                        }
                        self.menu = Some((start, id, Some(i.clone())))
                    }
                    if response.drag_started() {
                        if !selected {
                            self.selection.pick(id, i.clone(), ctrl)
                        }
                        let items = self.selection.items.clone();
                        if ui.input(|i| i.modifiers.shift) {
                            self.export_drag(items)
                        } else {
                            self.drag = Some(Drag {
                                scope: id,
                                start,
                                items,
                                frame: false,
                            })
                        }
                    }
                    self.paint_icon(ui, env, i, &response, selected, desk)
                }
                if let Some(d) = &self.drag
                    && d.frame
                    && d.scope == id
                    && let Some(p) = env.ctx.pointer_interact_pos()
                {
                    let rect = Rect::from_two_pos(d.start, p).intersect(ui.clip_rect());
                    self.selection.marquee(id, rect, &tiles, &d.items);
                    ui.painter().rect_filled(
                        rect,
                        0.,
                        Color32::from_rgba_unmultiplied(74, 171, 240, 55),
                    );
                    ui.painter()
                        .rect_stroke(rect, 0., Stroke::new(1_f32, SKY), StrokeKind::Inside);
                }
            });
        self.tiles.insert(id, tiles);
        if let Some(i) = open {
            self.open(env, id, i, None)
        }
    }
    fn explorer_body(&mut self, ui: &mut Ui, env: &Env<'_>, id: Id) {
        let Some(Pane::Files(f)) = self.panes.get_mut(&id) else {
            return;
        };
        let mut go = None;
        ui.horizontal(|ui| {
            ui.menu_button(short(env.label(f.root.host), 16), |ui| {
                for h in env.hosts {
                    if ui.button(&h.label).clicked() {
                        go = Some(Item::folder(h.id, String::new()));
                        ui.close_menu()
                    }
                }
            });
            if ui.button("↑").clicked() {
                let parent = Path::new(&f.root.path)
                    .parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                go = Some(Item::folder(f.root.host, parent));
            }
            let r = ui.add(
                egui::TextEdit::singleline(&mut f.address)
                    .hint_text(crate::i18n::tr("Путь"))
                    .desired_width((ui.available_width() - 53.).max(42.)),
            );
            if ui.button("→").clicked()
                || r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
            {
                go = Some(Item::folder(f.root.host, f.address.clone()))
            }
        });
        ui.horizontal(|ui| {
            let filter = ui.add(
                egui::TextEdit::singleline(&mut f.filter)
                    .hint_text(crate::i18n::tr("Найти в папке"))
                    .desired_width((ui.available_width() - 130.).max(55.)),
            );
            if filter.changed() && self.selection.scope == id {
                self.selection.items.clear()
            }
            if f.loading {
                ui.spinner();
            } else {
                ui.weak(crate::i18n::trs(format!("Всего {}", f.rows.len())));
            }
            if ui.button("↻").clicked() {
                go = Some(f.root.clone())
            }
        });
        ui.separator();
        if let Some(folder) = go {
            self.navigate(env.node, id, folder)
        }
        let items = self.items(env, id);
        self.grid(ui, env, id, &items)
    }
    fn window_input(&mut self, env: &Env<'_>, area: Rect) {
        if self.dialog.is_some() || self.menu.is_some() || self.start {
            self.resizing = None;
            return;
        }
        let Some(pos) = env.ctx.pointer_interact_pos() else {
            self.resizing = None;
            return;
        };
        let (press, down, delta) = env.ctx.input(|i| {
            (
                i.pointer.any_pressed(),
                i.pointer.primary_down(),
                i.pointer.delta(),
            )
        });
        if !down {
            self.resizing = None
        }
        if let Some((id, edge)) = self.resizing {
            if let Some(frame) = self.stack.frames.iter_mut().find(|f| f.id == id) {
                frame.change(area, edge, delta)
            }
            return;
        }
        if !area.contains(pos) {
            return;
        }
        let id = self.stack.top(area, pos);
        if press {
            self.stack.focus(id)
        }
        if let Some(f) = self.stack.frames.iter().find(|f| f.id == id)
            && !f.maximized
        {
            let r = f.bounds(area);
            let mut edge = [0; 2];
            for a in 0..2 {
                if pos[a] < r.min[a] + 6. {
                    edge[a] = -1
                } else if pos[a] > r.max[a] - 6. {
                    edge[a] = 1
                }
            }
            if edge != [0, 0] {
                env.ctx.set_cursor_icon(match edge {
                    [0, _] => CursorIcon::ResizeVertical,
                    [_, 0] => CursorIcon::ResizeHorizontal,
                    [a, b] if a == b => CursorIcon::ResizeNwSe,
                    _ => CursorIcon::ResizeNeSw,
                });
                if press && down {
                    self.resizing = Some((id, edge))
                }
            } else if press && down && pos.y < r.top() + 34. && pos.x < r.right() - 111. {
                self.resizing = Some((id, [0, 0]))
            }
        }
    }
    fn window(&mut self, env: &Env<'_>, frame: Frame, area: Rect) {
        let id = frame.id;
        let active = self.stack.active == id;
        let rect = frame.bounds(area);
        let layer = egui::LayerId::new(Order::Middle, egui::Id::new(("desk-window", id)));
        if active {
            env.ctx.move_to_top(layer)
        }
        let title = self.panes[&id].title();
        egui::Area::new(layer.id)
            .fixed_pos(rect.min)
            .movable(false)
            .constrain(false)
            .default_size(rect.size())
            .show(env.ctx, |ui| {
                ui.set_min_size(rect.size());
                ui.set_clip_rect(rect);
                let p = ui.painter().clone();
                p.rect_filled(rect, 7., PANEL);
                let bar = Rect::from_min_size(rect.min, vec2(rect.width(), 34.));
                p.rect_filled(
                    bar,
                    egui::CornerRadius {
                        nw: 7,
                        ne: 7,
                        ..Default::default()
                    },
                    if active {
                        ACTIVE
                    } else {
                        Color32::from_rgb(45, 55, 67)
                    },
                );
                p.rect_stroke(
                    rect,
                    7.,
                    Stroke::new(1_f32, if active { SKY } else { Color32::from_gray(89) }),
                    StrokeKind::Inside,
                );
                let title_area =
                    Rect::from_min_max(bar.min + vec2(7., 4.), bar.max - vec2(111., 0.));
                p.with_clip_rect(title_area).text(
                    bar.left_center() + vec2(13., 0.),
                    Align2::LEFT_CENTER,
                    &title,
                    FontId::proportional(14.),
                    Color32::WHITE,
                );
                let mut maximize = ui
                    .interact(title_area, layer.id.with("title"), Sense::click())
                    .double_clicked();
                for (idx, label) in ["×", if frame.maximized { "❐" } else { "□" }, "−"]
                    .iter()
                    .enumerate()
                {
                    let r = Rect::from_center_size(
                        bar.right_center() - vec2(23. + 34. * idx as f32, 0.),
                        vec2(32., 23.),
                    );
                    if ui.put(r, egui::Button::new(*label).frame(false)).clicked() {
                        match idx {
                            0 => {
                                self.close(id);
                                return;
                            }
                            1 => maximize = true,
                            _ => {
                                self.stack.hide(id, false);
                                return;
                            }
                        }
                    }
                }
                if maximize && let Some(f) = self.stack.frames.iter_mut().find(|f| f.id == id) {
                    f.maximized = !f.maximized
                }
                let body = Rect::from_min_max(rect.min + vec2(8., 40.), rect.max - vec2(8., 8.));
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body).id_salt(id));
                child.set_clip_rect(body);
                if let Some(Pane::Stream(_, _, v)) = self.panes.get_mut(&id) {
                    v.tile(
                        &mut child,
                        active
                            && self.dialog.is_none()
                            && !self.start
                            && self.menu.is_none()
                            && self.resizing.is_none(),
                    )
                } else {
                    self.explorer_body(&mut child, env, id)
                }
            });
    }
    fn export_drag(&mut self, items: Vec<Item>) {
        if items.iter().any(|i| i.host.is_some()) {
            self.dialog = Some(Dialog::Confirm(Change::Export(items)));
            return;
        }
        let paths: Vec<_> = items.into_iter().map(|i| i.path.into()).collect();
        self.message = match self.bridge.as_ref().map(|b| b.drag(&paths)) {
            Some(Ok(true)) => crate::i18n::tr("Передано Проводнику Windows").into(),
            Some(Ok(false)) => crate::i18n::tr("Перетаскивание отменено").into(),
            Some(Err(e)) => e.to_string(),
            None => crate::i18n::tr("OLE недоступен").into(),
        }
    }
    fn target(&self, pos: Pos2) -> (Id, Option<Item>) {
        let area = self.area.unwrap();
        let id = self.stack.top(area, pos);
        if !area.contains(pos) {
            return (id, None);
        }
        if !self.grids.get(&id).is_some_and(|clip| clip.contains(pos)) {
            return (id, None);
        }
        let hit = self.tiles.get(&id).and_then(|v| {
            v.iter()
                .rev()
                .find(|(r, i)| r.contains(pos) && i.dir)
                .map(|(_, i)| i.clone())
        });
        (id, hit.or_else(|| self.folder(id)))
    }
    fn drops(&mut self, env: &Env<'_>, icons: &[Item]) {
        let ctx = env.ctx;
        if let Some(d) = self.drag.take() {
            let (pos, down, released) = ctx.input(|i| {
                (
                    i.pointer.interact_pos(),
                    i.pointer.primary_down(),
                    i.pointer.primary_released(),
                )
            });
            if !d.frame
                && let Some(pos) = pos
            {
                let (id, folder) = self.target(pos);
                let desk = id == 0
                    && d.scope == 0
                    && self.area.unwrap().contains(pos)
                    && (folder == self.folder(0)
                        || folder.as_ref().is_some_and(|i| d.items.contains(i)));
                if released {
                    if desk {
                        self.remember(Undo::Layout(self.layout.clone()));
                        self.layout
                            .translate(icons, self.desktop_width, &d.items, pos - d.start);
                        self.dirty = true;
                    } else if let Some(folder) = folder
                        && !d.items.contains(&folder)
                    {
                        self.dialog =
                            Some(Dialog::Confirm(Change::Copy(d.items, folder, false, false)));
                        return;
                    }
                } else if down {
                    if !ctx.screen_rect().contains(pos) {
                        self.export_drag(d.items);
                        return;
                    }
                    let text = if desk {
                        crate::i18n::trs(format!("Переместить · {}", d.items.len()))
                    } else {
                        folder.map_or(crate::i18n::tr("Нет назначения").into(), |f| {
                            crate::i18n::trs(format!("Копировать в {}", f.name()))
                        })
                    };
                    let p =
                        ctx.layer_painter(egui::LayerId::new(Order::Tooltip, "drag-label".into()));
                    let r = Rect::from_min_size(pos + vec2(9., 15.), vec2(240., 30.));
                    p.rect_filled(r, 5., ACTIVE);
                    caption(&p, r.center(), &short(&text, 30), 14., Color32::WHITE);
                }
            }
            if down {
                self.drag = Some(d)
            }
        }
        if self.dialog.is_none()
            && let Some(b) = &self.bridge
            && let Ok(files) = b.rx.try_recv()
        {
            let pos = pos2(files.point[0] as f32, files.point[1] as f32) / ctx.pixels_per_point();
            if let Some(dest) = self.target(pos).1 {
                // Reject UNC and reparse points before any filesystem metadata lookup.
                let items = files
                    .paths
                    .into_iter()
                    .map(|p| -> Result<Item> {
                        let path = p.display().to_string();
                        let local = checked(&path)?;
                        ensure!(
                            local.file_name().is_some(),
                            "Укажите файл или папку, кроме корня диска"
                        );
                        Ok(Item {
                            host: None,
                            path,
                            dir: local.metadata()?.is_dir(),
                        })
                    })
                    .collect::<Result<Vec<_>>>();
                match items {
                    Ok(items) => {
                        self.dialog = Some(Dialog::Confirm(Change::Copy(items, dest, false, false)))
                    }
                    Err(e) => {
                        self.message = crate::i18n::trs(format!("Не удалось принять файлы · {e}"))
                    }
                }
            } else {
                self.message = crate::i18n::tr("Перетащите файлы в папку или на стол").into()
            }
        }
    }
    pub fn show(&mut self, ui: &mut Ui, env: &Env<'_>) {
        let area = ui.available_rect_before_wrap();
        self.area = Some(area);
        self.tick(env);
        self.window_input(env, area);
        if self.bar_new {
            self.explorer(env.node, Item::folder(self.default_host, String::new()));
            self.bar_new = false
        }
        let p = ui.painter();
        p.rect_filled(area, 0., Color32::from_rgb(15, 39, 58));
        if let Some(img) = &self.picture {
            let scale = area.size() / img.size_vec2();
            let size = area.size() / img.size_vec2() / scale.x.max(scale.y);
            p.image(
                img.id(),
                area,
                Rect::from_center_size(pos2(0.5, 0.5), size),
                Color32::from_gray(198),
            );
        } else {
            let center = area.min + area.size() * vec2(0.78, 0.53);
            let radius = area.height() * 0.21;
            for (sign, c) in [
                (-1., Color32::from_rgb(21, 60, 83)),
                (1., Color32::from_rgb(22, 77, 87)),
            ] {
                p.circle_stroke(
                    center + vec2(sign * radius * 0.63, 0.),
                    radius,
                    Stroke::new(radius * 0.24, c),
                );
            }
        }
        if self.dialog.is_none()
            && self.menu.is_none()
            && !self.start
            && let Some(back) = env.ctx.input(|i| {
                ((i.modifiers.alt || i.modifiers.ctrl) && i.key_pressed(egui::Key::Tab))
                    .then_some(i.modifiers.shift)
            })
        {
            self.suspend();
            self.stack.cycle(back);
        }
        self.grids.clear();
        self.tiles.clear();
        let icons = self.items(env, 0);
        self.grid(ui, env, 0, &icons);
        for f in self.stack.frames.clone() {
            if f.minimized {
                if let Some(Pane::Stream(_, _, v)) = self.panes.get_mut(&f.id) {
                    v.blur()
                }
            } else {
                self.window(env, f, area)
            }
        }
        self.shortcuts(env);
        self.drops(env, &icons);
        self.fetch_icons(env.node);
        self.launcher(env);
        self.context(env);
        self.modal(env);
        self.save();
    }
    pub fn status(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            if let Some(export) = &self.export {
                let handle = ui.add(
                    egui::Label::new(
                        egui::RichText::new(crate::i18n::tr("↗ В Windows")).color(MINT),
                    )
                    .sense(Sense::drag()),
                );
                if handle.drag_started()
                    && let Some(b) = &self.bridge
                    && let Err(e) = b.drag(&export.paths)
                {
                    self.message = e.to_string()
                }
                if ui
                    .small_button("×")
                    .on_hover_text(crate::i18n::tr(
                        "Удалить временные копии после завершения переноса",
                    ))
                    .clicked()
                {
                    self.export = None;
                    self.message.clear()
                }
            }
            if self.busy() {
                let (i, total, done, size) = *self.progress.lock().unwrap();
                if total > 0 {
                    ui.add(
                        egui::ProgressBar::new(
                            (i as f32 + done as f32 / size.max(1) as f32) / total as f32,
                        )
                        .desired_width(285.)
                        .text(crate::i18n::trs(format!(
                            "{} / {total} · {done} / {size} Б",
                            (i + 1).min(total)
                        ))),
                    );
                } else {
                    ui.spinner();
                }
            }
            if !self.message.is_empty() {
                ui.add(egui::Label::new(&self.message).truncate())
                    .on_hover_text(&self.message);
            }
        });
    }
}
