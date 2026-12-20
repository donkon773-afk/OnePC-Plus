use super::{model::*, *};
use anyhow::Context;
use base64::{Engine, engine::general_purpose::STANDARD};
use egui::{Pos2, Rect, TextureHandle};
use std::{collections::HashSet, path::PathBuf};

#[derive(Clone)]
pub(super) enum Change {
    Rename(Item, String),
    Create(Item, Option<String>),
    Recycle(Vec<Item>),
    Restore(Vec<Item>),
    Copy(Vec<Item>, Item, bool, bool), // cut, open after copy
    Open(Item),
    Export(Vec<Item>),
}
impl Change {
    pub fn description(&self) -> String {
        let labels = |items: &[Item]| items.iter().map(Item::label).collect::<Vec<_>>().join("\n");
        match self {
            Self::Rename(i, s) => crate::i18n::trs(format!("Переименовать {} → {s}", i.label())),
            Self::Create(i, None) => crate::i18n::trs(format!("Создать папку {}", i.label())),
            Self::Create(i, Some(s)) => crate::i18n::trs(format!("Ярлык {} → {s}", i.label())),
            Self::Restore(items) => crate::i18n::trs(format!(
                "Восстановить на прежнее место без замены?\n{}",
                labels(items)
            )),
            Self::Recycle(items) => crate::i18n::trs(format!(
                "Переместить в корзину на исходном ПК?\n{}",
                labels(items)
            )),
            Self::Open(i) => crate::i18n::trs(format!("Открыть в Windows?\n{}", i.label())),
            Self::Export(items) => crate::i18n::trs(format!(
                "Подготовить локальные копии для Проводника Windows?\n{}",
                labels(items)
            )),
            Self::Copy(items, dest, cut, open) => crate::i18n::trs(format!(
                "Скопировать без замены в {}{}{}?\n{}",
                dest.label(),
                if *cut {
                    crate::i18n::tr(
                        " и после успешного копирования переместить оригиналы в корзину",
                    )
                } else {
                    ""
                },
                if *open {
                    crate::i18n::tr(" и открыть копию")
                } else {
                    ""
                },
                labels(items)
            )),
        }
    }
}
impl Item {
    pub fn folder(host: Target, path: String) -> Self {
        Self {
            host,
            path,
            dir: true,
        }
    }
    pub fn label(&self) -> String {
        format!(
            "{} · {}",
            self.host.map_or(crate::i18n::tr("Этот ПК").into(), |p| p
                .addr
                .to_string()),
            self.path
        )
    }
}
pub(super) enum Undo {
    Layout(Layout),
    Files(Change),
}
pub(super) enum Dialog {
    Confirm(Change),
    Name(Item, Option<String>, String), // existing item for rename, parent for new
    NewFolder(Item, String),
    Message(String),
    Wallpaper(String),
    Windows(Peer, Vec<capture::Window>),
}
pub(super) struct Folder {
    pub root: Item,
    pub address: String,
    pub rows: Vec<Item>,
    pub filter: String,
    pub loading: bool,
    pub generation: u64,
}
pub(super) enum Pane {
    Files(Folder),
    Stream(Peer, String, Box<view::Viewer>),
}
impl Pane {
    pub fn title(&self) -> String {
        match self {
            Self::Files(f) => format!(
                "{} · {}",
                if f.root.path.is_empty() {
                    crate::i18n::tr("Диски")
                } else {
                    f.root.name()
                },
                f.root.host.map_or(crate::i18n::tr("Этот ПК").into(), |p| p
                    .addr
                    .ip()
                    .to_string())
            ),
            Self::Stream(p, t, _) => format!("{t} · {}", p.addr.ip()),
        }
    }
}
pub(super) struct Export {
    pub paths: Vec<PathBuf>,
    pub _dir: tempfile::TempDir,
}
pub(super) enum ResultData {
    Roots(u64, Target, Item, Vec<Item>),
    List(Id, u64, Vec<Item>),
    Icons(Vec<(Item, String)>),
    Changed(Option<Undo>, Option<Item>),
    Export(Export),
    Message(String),
    Link(Id, Item, Option<Target>),
    Windows(Peer, Vec<capture::Window>),
    Wallpaper(String, egui::ColorImage),
}
use ResultData as Data;
struct Task {
    rx: mpsc::Receiver<Result<Data>>,
    write: bool,
    worker: thread::JoinHandle<()>,
    list: Option<(Id, u64)>,
}
pub(super) struct Drag {
    pub scope: Id,
    pub start: Pos2,
    pub items: Vec<Item>,
    pub frame: bool,
}
#[derive(Default)]
pub(super) struct Workspace {
    pub stack: Stack,
    pub panes: HashMap<Id, Pane>,
    pub layout: Layout,
    pub roots: HashMap<Target, Item>,
    pub groups: HashMap<Target, Vec<Item>>,
    pub selection: Selection,
    pub clipboard: Option<(Vec<Item>, bool)>,
    pub undo: Vec<Undo>,
    pub dialog: Option<Dialog>,
    pub drag: Option<Drag>,
    pub resizing: Option<(Id, [i8; 2])>,
    pub grids: HashMap<Id, Rect>,
    pub tiles: HashMap<Id, Vec<(Rect, Item)>>,
    pub icons: HashMap<Item, TextureHandle>,
    pub picture: Option<TextureHandle>,
    pub bridge: Option<ole::Bridge>,
    pub export: Option<Export>,
    pub bar_new: bool,
    pub start: bool,
    pub search: String,
    pub windowed: bool,
    pub message: String,
    pub progress: Progress,
    pub dirty: bool,
    pub default_host: Target,
    pub area: Option<Rect>,
    pub desktop_width: f32,
    pub request: Option<Change>,
    pub refresh: bool,
    pub menu: Option<(Pos2, Id, Option<Item>)>,
    pub scroll_to: Option<Item>,
    pub enumerate: Option<Peer>,
    pub focus_edit: bool,
    pub seen: Vec<Target>,
    refresh_id: u64,
    profile: PathBuf,
    tasks: Vec<Task>,
    icons_requested: HashSet<Item>,
}
fn list(n: &Node, folder: &Item) -> Result<Vec<Item>> {
    let Reply::Entries(rows) = query(n, folder.host, Request::List(folder.path.clone()))? else {
        bail!("Нет каталога")
    };
    rows.into_iter()
        .map(|(path, dir)| {
            if !folder.path.is_empty() {
                ensure!(
                    Path::new(&path).parent() == Some(Path::new(&folder.path)),
                    "Некорректный дочерний путь"
                );
            }
            Ok(Item {
                host: folder.host,
                path,
                dir,
            })
        })
        .collect()
}

fn copy(n: &Node, items: &[Item], folder: &Item, p: &Progress) -> Result<Vec<Item>> {
    let mut dst = vec![];
    for (k, i) in items.iter().enumerate() {
        let to = i.destination(folder)?;
        let progress = |j, total, done, size| {
            *p.lock().unwrap() = (k * total + j, items.len() * total, done, size)
        };
        tree::transfer(
            n,
            (i.host, i.path.clone()),
            (to.host, to.path.clone()),
            i.dir,
            progress,
        )
        .with_context(|| {
            crate::i18n::trs(format!(
                "Не удалось скопировать {}. Уже готово объектов — {k}. Оригиналы сохранены",
                i.name()
            ))
        })?;
        dst.push(to)
    }
    Ok(dst)
}
fn command(n: &Node, host: Target, r: Request) -> Result<()> {
    ensure!(
        matches!(query(n, host, r)?, Reply::Ok(_)),
        "Операция не подтверждена"
    );
    Ok(())
}
fn trash(n: &Node, items: &[Item]) -> Result<()> {
    for i in items {
        command(n, i.host, Request::Recycle(i.path.clone()))
            .with_context(|| crate::i18n::trs(format!("Не перемещено в корзину · {}", i.label())))?
    }
    Ok(())
}
pub(super) fn apply(n: &Node, action: Change, p: &Progress) -> Result<Data> {
    let undo = match action {
        Change::Rename(i, name) => {
            shell::leaf(&name)?;
            let next = Item {
                path: Path::new(&i.path)
                    .with_file_name(&name)
                    .display()
                    .to_string(),
                ..i.clone()
            };
            command(n, i.host, Request::Rename(i.path.clone(), name))?;
            Undo::Files(Change::Rename(next, i.name().into()))
        }
        Change::Create(i, target) => {
            let request = if let Some(path) = target {
                Request::Shortcut(i.path.clone(), path)
            } else {
                Request::MakeDir(i.path.clone())
            };
            command(n, i.host, request)?;
            Undo::Files(Change::Recycle(vec![i]))
        }
        Change::Restore(items) => {
            for i in items {
                command(n, i.host, Request::Restore(i.path))?
            }
            return Ok(Data::Changed(None, None));
        }
        Change::Recycle(items) => {
            trash(n, &items)?;
            Undo::Files(Change::Restore(items))
        }
        Change::Copy(items, dest, cut, open) => {
            let copies = copy(n, &items, &dest, p)?;
            if cut {
                trash(n, &items).context(crate::i18n::tr(
                    "Копии созданы. Не все оригиналы перемещены в корзину",
                ))?
            }
            let undo = if cut {
                Undo::Files(Change::Restore(items))
            } else {
                Undo::Files(Change::Recycle(copies.clone()))
            };
            return Ok(Data::Changed(
                Some(undo),
                if open {
                    copies.into_iter().next()
                } else {
                    None
                },
            ));
        }
        Change::Open(i) => {
            command(n, i.host, Request::OpenFile(i.path))?;
            return Ok(Data::Changed(None, None));
        }
        Change::Export(items) => {
            let dir = tempfile::Builder::new()
                .prefix("drag-")
                .tempdir_in(&n.profile)?;
            let folder = Item::folder(None, dir.path().display().to_string());
            let paths = copy(n, &items, &folder, p)?
                .into_iter()
                .map(|i| i.path.into())
                .collect();
            return Ok(Data::Export(Export { paths, _dir: dir }));
        }
    };
    Ok(Data::Changed(Some(undo), None))
}

impl Workspace {
    pub fn transferring(&self) -> bool {
        self.tasks
            .iter()
            .any(|t| t.write && !t.worker.is_finished())
    }
    pub fn busy(&self) -> bool {
        self.tasks.iter().any(|t| t.write)
    }
    pub fn remember(&mut self, undo: Undo) {
        if self.undo.len() >= 32 {
            self.undo.remove(0);
        }
        self.undo.push(undo);
    }
    fn spawn(
        &mut self,
        n: &Arc<Node>,
        write: bool,
        list: Option<(Id, u64)>,
        work: impl FnOnce(&Node) -> Result<Data> + Send + 'static,
    ) {
        let n = n.clone();
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let _ = tx.send(work(&n));
        });
        self.tasks.push(Task {
            rx,
            write,
            worker,
            list,
        });
    }
    pub fn navigate(&mut self, n: &Arc<Node>, id: Id, folder: Item) {
        let Some(Pane::Files(f)) = self.panes.get_mut(&id) else {
            return;
        };
        f.address = folder.path.clone();
        f.root = folder.clone();
        f.rows.clear();
        f.filter.clear();
        f.loading = true;
        f.generation += 1;
        let generation = f.generation;
        if self.selection.scope == id {
            self.selection.items.clear()
        }
        self.spawn(n, false, Some((id, generation)), move |n| {
            Ok(Data::List(id, generation, list(n, &folder)?))
        })
    }
    pub fn explorer(&mut self, n: &Arc<Node>, folder: Item) {
        let id = self.stack.open(self.area.unwrap());
        self.panes.insert(
            id,
            Pane::Files(Folder {
                root: folder.clone(),
                address: String::new(),
                rows: vec![],
                filter: String::new(),
                loading: false,
                generation: 0,
            }),
        );
        self.navigate(n, id, folder)
    }
    pub fn inspect(&mut self, n: &Arc<Node>, id: Id, i: Item, open: bool, wanted: Option<Target>) {
        self.spawn(n, false, None, move |n| {
            let Reply::FileInfo(size, time, ro, target) =
                query(n, i.host, Request::Inspect(i.path.clone()))?
            else {
                bail!("Нет свойств")
            };
            if open {
                let (path, dir) = target.context(crate::i18n::tr(
                    "Нужен доступный локальный ярлык без аргументов",
                ))?;
                return Ok(Data::Link(
                    id,
                    Item {
                        host: i.host,
                        path,
                        dir,
                    },
                    wanted,
                ));
            }
            Ok(Data::Message(crate::i18n::trs(format!(
                "{}\n{}\nИзменён (Unix) · {time}\nТолько чтение · {}{}",
                i.label(),
                if i.dir {
                    crate::i18n::tr("Папка").into()
                } else {
                    crate::i18n::trs(format!("Размер · {size} байт"))
                },
                if ro {
                    crate::i18n::tr("да")
                } else {
                    crate::i18n::tr("нет")
                },
                target.map_or(String::new(), |(s, _)| crate::i18n::trs(format!(
                    "\nЦель · {s}"
                )))
            ))))
        })
    }
    pub fn wallpaper(&mut self, n: &Arc<Node>, path: String) {
        if path.is_empty() {
            self.picture = None;
            self.layout.wallpaper.clear();
            self.dirty = true;
            return;
        }
        self.spawn(n, false, None, move |_| {
            let mut reader = image::ImageReader::open(checked(&path)?)?;
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(8192);
            limits.max_image_height = Some(8192);
            limits.max_alloc = Some(128 << 20);
            reader.limits(limits);
            let img = reader.decode()?.thumbnail(3840, 2160).to_rgba8();
            Ok(Data::Wallpaper(
                path,
                egui::ColorImage::from_rgba_unmultiplied(
                    [img.width() as usize, img.height() as usize],
                    &img,
                ),
            ))
        })
    }
    pub fn fetch_icons(&mut self, n: &Arc<Node>) {
        if self.tasks.len() > 3 || self.icons_requested.len() > 2048 {
            return;
        }
        let mut items = vec![];
        for (_, i) in self.tiles.iter().flat_map(|(id, tiles)| {
            let clip = self.grids.get(id).copied().unwrap_or(Rect::NOTHING);
            tiles.iter().filter(move |(r, _)| clip.intersects(*r))
        }) {
            if self.icons_requested.contains(i)
                || items.first().is_some_and(|a: &Item| a.host != i.host)
            {
                continue;
            }
            self.icons_requested.insert(i.clone());
            items.push(i.clone());
            if items.len() == 32 {
                break;
            }
        }
        if let Some(first) = items.first() {
            let host = first.host;
            self.spawn(n, false, None, move |n| {
                let Reply::Icons(icons) = query(
                    n,
                    host,
                    Request::Icons(items.iter().map(|i| i.path.clone()).collect()),
                )?
                else {
                    bail!("Нет значков")
                };
                ensure!(icons.len() == items.len());
                Ok(Data::Icons(items.into_iter().zip(icons).collect()))
            })
        }
    }
    pub fn save(&mut self) {
        if self.dirty {
            if let Err(e) = self.layout.save(&self.profile) {
                self.message = crate::i18n::trs(format!("Раскладка не сохранена · {e}"))
            }
            self.dirty = false
        }
    }
    pub fn leave(&mut self) {
        self.save();
        self.bridge = None;
        self.drag = None;
        self.menu = None;
        self.start = false;
        self.dialog = None;
        self.request = None;
        self.suspend();
        let ids = self
            .panes
            .iter()
            .filter_map(|(&k, v)| matches!(v, Pane::Stream(..)).then_some(k))
            .collect::<Vec<_>>();
        for id in ids {
            self.close(id)
        }
    }
    pub fn suspend(&mut self) {
        for v in self.panes.values_mut() {
            if let Pane::Stream(_, _, view) = v {
                view.blur()
            }
        }
    }
    pub fn close(&mut self, id: Id) {
        self.panes.remove(&id);
        self.stack.hide(id, true)
    }
    pub fn tick(&mut self, env: &Env<'_>) {
        let n = env.node;
        if self.profile != n.profile {
            let bridge = self.bridge.take();
            self.leave();
            *self = Self {
                bridge,
                profile: n.profile.clone(),
                windowed: self.windowed,
                area: self.area,
                ..Default::default()
            };
            match Layout::load(&n.profile) {
                Ok(l) => {
                    self.layout = l;
                    if !self.layout.wallpaper.is_empty() {
                        self.wallpaper(n, self.layout.wallpaper.clone())
                    }
                }
                Err(e) => self.message = crate::i18n::trs(format!("Ошибка раскладки · {e}")),
            }
        }
        let online: Vec<_> = env.hosts.iter().map(|h| h.id).collect();
        if self.seen != online {
            self.seen = online.clone();
            self.refresh = true;
            self.roots.retain(|k, _| online.contains(k));
            self.groups.retain(|k, _| online.contains(k));
            if !online.contains(&self.default_host) {
                self.default_host = None
            }
            let gone = self
                .panes
                .iter()
                .filter_map(|(&id, p)| {
                    let host = match p {
                        Pane::Files(f) => f.root.host,
                        Pane::Stream(p, _, _) => Some(*p),
                    };
                    (!online.contains(&host)).then_some(id)
                })
                .collect::<Vec<_>>();
            for id in gone {
                self.close(id)
            }
            self.selection.items.retain(|i| online.contains(&i.host));
        }
        if self.refresh {
            self.refresh = false;
            self.refresh_id += 1;
            let generation = self.refresh_id;
            self.selection.items.clear();
            self.icons.clear();
            self.icons_requested.clear();
            for &host in &online {
                self.spawn(n, false, None, move |n| {
                    let Reply::Entries(roots) = query(n, host, Request::DesktopRoots)? else {
                        bail!("Нет рабочего стола")
                    };
                    let user = Item::folder(
                        host,
                        roots
                            .first()
                            .context(crate::i18n::tr("Нет личного стола"))?
                            .0
                            .clone(),
                    );
                    let mut all = vec![];
                    for (path, _) in roots.into_iter().take(2) {
                        all.extend(
                            list(n, &Item::folder(host, path))?
                                .into_iter()
                                .filter(|i| !i.name().eq_ignore_ascii_case("desktop.ini")),
                        );
                    }
                    Ok(Data::Roots(generation, host, user, all))
                })
            }
            let folders = self
                .panes
                .iter()
                .filter_map(|(&id, p)| {
                    if let Pane::Files(f) = p {
                        Some((id, f.root.clone()))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            for (id, folder) in folders {
                self.navigate(n, id, folder)
            }
        }
        if let Some(p) = self.enumerate.take() {
            self.message = crate::i18n::tr("Ожидание списка окон…").into();
            self.spawn(n, false, None, move |n| {
                let Reply::Windows(rows) = query(n, Some(p), Request::Windows)? else {
                    bail!("Нет окон")
                };
                Ok(Data::Windows(p, rows))
            })
        }
        if !self.busy()
            && let Some(action) = self.request.take()
        {
            self.message = crate::i18n::tr("Выполняется операция…").into();
            *self.progress.lock().unwrap() = Default::default();
            let p = self.progress.clone();
            self.spawn(n, true, None, move |n| apply(n, action, &p));
        }
        let mut results = vec![];
        self.tasks.retain(|t| {
            let result = match t.rx.try_recv() {
                Ok(v) => v,
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(_) => Err(anyhow::anyhow!("Фоновая задача прервана")),
            };
            results.push((t.write, t.list, result));
            false
        });
        for (write, listing, result) in results {
            if let Some((id, g)) = listing {
                let Some(Pane::Files(f)) = self.panes.get_mut(&id) else {
                    continue;
                };
                if g != f.generation {
                    continue;
                }
                f.loading = false;
            }
            match result {
                Err(e) => {
                    self.message = format!("{e:#}");
                    self.refresh |= write;
                }
                Ok(Data::Roots(generation, host, root, items))
                    if generation == self.refresh_id && online.contains(&host) =>
                {
                    self.roots.insert(host, root);
                    self.groups.insert(host, items);
                }
                Ok(Data::List(id, g, rows)) => {
                    if let Some(Pane::Files(f)) = self.panes.get_mut(&id)
                        && f.generation == g
                    {
                        f.rows = rows
                    }
                }
                Ok(Data::Icons(icons)) => {
                    for (i, s) in icons {
                        if let Ok(bytes) = STANDARD.decode(s)
                            && bytes.len() == shell::SIDE * shell::SIDE * 4
                        {
                            let image =
                                egui::ColorImage::from_rgba_premultiplied([shell::SIDE; 2], &bytes);
                            self.icons.insert(
                                i,
                                env.ctx.load_texture("shell", image, Default::default()),
                            );
                        }
                    }
                }
                Ok(Data::Changed(undo, next)) => {
                    self.message = crate::i18n::tr("Готово").into();
                    self.refresh = true;
                    if let Some(undo) = undo {
                        if let Undo::Files(Change::Rename(new, old)) = &undo {
                            let prev = Item {
                                path: Path::new(&new.path)
                                    .with_file_name(old)
                                    .display()
                                    .to_string(),
                                ..new.clone()
                            };
                            if let Some(pos) = self.layout.positions.remove(&prev.key()) {
                                self.layout.positions.insert(new.key(), pos);
                                self.dirty = true
                            }
                        }
                        self.remember(undo);
                        self.selection.items.clear();
                    }
                    if let Some(i) = next {
                        self.open(env, 0, i, None)
                    }
                }
                Ok(Data::Export(e)) => {
                    self.export = Some(e);
                    self.message = crate::i18n::tr("Перетащите «В Windows» в Проводник").into()
                }
                Ok(Data::Message(s)) => self.dialog = Some(Dialog::Message(s)),
                Ok(Data::Link(id, i, wanted)) => self.open(env, id, i, wanted),
                Ok(Data::Windows(p, list)) if online.contains(&Some(p)) => {
                    self.message.clear();
                    self.dialog = Some(Dialog::Windows(p, list))
                }
                Ok(Data::Wallpaper(path, img)) => {
                    self.layout.wallpaper = path;
                    self.dirty = true;
                    self.picture = Some(env.ctx.load_texture("wallpaper", img, Default::default()))
                }
                _ => (),
            }
        }
        if !self.tasks.is_empty() {
            env.ctx.request_repaint_after(Duration::from_millis(45))
        }
    }
}
pub(super) struct Env<'a> {
    pub ctx: &'a egui::Context,
    pub node: &'a Arc<Node>,
    pub hosts: &'a [Host],
    pub data: &'a HashMap<Target, Snapshot>,
}
impl Env<'_> {
    pub fn label(&self, id: Target) -> &str {
        self.hosts
            .iter()
            .find(|h| h.id == id)
            .map_or(crate::i18n::tr("Нет связи"), |h| h.label.as_str())
    }
}
impl Drop for Pane {
    fn drop(&mut self) {
        if let Pane::Stream(_, _, v) = self {
            v.stop()
        }
    }
}

#[cfg(test)]
#[path = "frame_tests.rs"]
mod tests;
