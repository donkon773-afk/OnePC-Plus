use super::*;
use egui::{Pos2, Rect, Vec2, vec2};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const CELL: Vec2 = Vec2::new(108., 94.);
pub const TILE: Vec2 = Vec2::new(102., 88.);
pub type Id = u64;
impl Item {
    pub fn key(&self) -> String {
        format!(
            "{}:{}",
            self.host.map_or("local".into(), |p| code(&p.key)),
            self.path
        )
    }
    pub fn name(&self) -> &str {
        Path::new(&self.path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&self.path)
    }
    pub fn child(&self, name: &str, dir: bool) -> Result<Self> {
        shell::leaf(name)?;
        ensure!(
            self.dir && !self.path.is_empty(),
            "Выберите папку назначения"
        );
        Ok(Self {
            host: self.host,
            path: Path::new(&self.path).join(name).display().to_string(),
            dir,
        })
    }
    pub fn destination(&self, folder: &Item) -> Result<Item> {
        let dst = folder.child(self.name(), self.dir)?;
        if self.host == folder.host {
            let src = self.path.to_lowercase();
            let path = dst.path.to_lowercase();
            ensure!(
                src != path && !(self.dir && Path::new(&path).starts_with(&src)),
                "Объект уже здесь или вложен в источник"
            );
        }
        Ok(dst)
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub free: bool,
    pub wallpaper: String,
    pub positions: BTreeMap<String, [f32; 2]>,
}
impl Layout {
    pub fn load(dir: &Path) -> Result<Self> {
        let file = dir.join("desktop-v4.json");
        if !file.try_exists()? {
            return Ok(Self::default());
        }
        let mut layout: Self = serde_json::from_slice(&std::fs::read(file)?)?;
        layout
            .positions
            .retain(|_, v| v.iter().all(|x| x.is_finite() && (0.0..=1e7).contains(x)));
        Ok(layout)
    }
    pub fn save(&self, dir: &Path) -> Result<()> {
        let tmp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(tmp.as_file(), self)?;
        tmp.as_file().sync_all()?;
        tmp.persist(dir.join("desktop-v4.json"))?;
        Ok(())
    }
    pub fn at(&self, i: &Item) -> Pos2 {
        self.positions[&i.key()].into()
    }
    // Snap selected objects first. A displaced neighbour gets the next free cell.
    pub fn arrange(&mut self, items: &[Item], width: f32, priority: &[Item]) -> bool {
        let columns = (width / CELL.x).floor().max(1.) as usize;
        let mut used = HashSet::new();
        let mut fill = vec![];
        let mut changed = false;
        for i in priority
            .iter()
            .chain(items.iter().filter(|i| !priority.contains(i)))
        {
            let key = i.key();
            if let Some(p) = self.positions.get_mut(&key) {
                let prev = *p;
                let x = p[0].min((width - TILE.x).max(0.)).max(0.);
                let y = p[1].max(0.);
                let col = ((x / CELL.x).round() as usize).min(columns - 1);
                let row = (y / CELL.y).round() as usize;
                if used.insert((col, row)) || self.free {
                    *p = if self.free {
                        [x, y]
                    } else {
                        [col as f32 * CELL.x, row as f32 * CELL.y]
                    };
                    changed |= prev != *p;
                    continue;
                }
            }
            fill.push(key)
        }
        let mut next = 0;
        for key in fill {
            while !used.insert((next % columns, next / columns)) {
                next += 1
            }
            self.positions.insert(
                key,
                [
                    (next % columns) as f32 * CELL.x,
                    (next / columns) as f32 * CELL.y,
                ],
            );
            changed = true;
        }
        changed
    }
    pub fn translate(&mut self, items: &[Item], width: f32, selected: &[Item], delta: Vec2) {
        for item in selected {
            if let Some(p) = self.positions.get_mut(&item.key()) {
                p[0] += delta.x;
                p[1] += delta.y
            }
        }
        self.arrange(items, width, selected);
    }
}
#[derive(Default)]
pub struct Selection {
    pub scope: Id,
    pub items: Vec<Item>,
}
impl Selection {
    pub fn pick(&mut self, scope: Id, item: Item, ctrl: bool) {
        if !ctrl || scope != self.scope {
            self.items.clear()
        }
        self.scope = scope;
        if let Some(i) = self.items.iter().position(|v| *v == item) {
            self.items.remove(i);
        } else {
            self.items.push(item)
        }
    }
    pub fn marquee(&mut self, scope: Id, rect: Rect, tiles: &[(Rect, Item)], base: &[Item]) {
        self.scope = scope;
        self.items = base.to_vec();
        for (r, i) in tiles {
            if r.intersects(rect) && !self.items.contains(i) {
                self.items.push(i.clone())
            }
        }
    }
    pub fn arrow(&mut self, scope: Id, tiles: &[(Rect, Item)], direction: Vec2) {
        let current = self
            .items
            .last()
            .and_then(|i| tiles.iter().find(|(_, t)| t == i));
        let next = if let Some((from, _)) = current {
            tiles
                .iter()
                .filter_map(|(r, i)| {
                    let d = r.center() - from.center();
                    let forward = direction.dot(d);
                    (forward > 1.).then_some((forward + direction.rot90().dot(d).abs() * 3., i))
                })
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, i)| i)
        } else {
            tiles.first().map(|(_, i)| i)
        };
        if let Some(i) = next {
            self.pick(scope, i.clone(), false)
        }
    }
}

#[derive(Clone, Copy)]
pub struct Frame {
    pub id: Id,
    pub rect: Rect,
    pub minimized: bool,
    pub maximized: bool,
}
impl Frame {
    pub fn bounds(&self, area: Rect) -> Rect {
        if self.maximized {
            return area;
        }
        let size = self.rect.size().min(area.size());
        Rect::from_min_size(self.rect.min.max(area.min).min(area.max - size), size)
    }
    pub fn change(&mut self, area: Rect, edge: [i8; 2], delta: Vec2) {
        if self.maximized {
            return;
        }
        self.rect = self.bounds(area);
        if edge == [0, 0] {
            self.rect = self.rect.translate(delta);
            self.rect = self.bounds(area);
            return;
        }
        for a in 0..2 {
            let min = [320.0_f32, 190.][a].min(area.size()[a]);
            if edge[a] < 0 {
                self.rect.min[a] = (self.rect.min[a] + delta[a])
                    .max(area.min[a])
                    .min(self.rect.max[a] - min)
            }
            if edge[a] > 0 {
                self.rect.max[a] = (self.rect.max[a] + delta[a])
                    .min(area.max[a])
                    .max(self.rect.min[a] + min)
            }
        }
    }
}
#[derive(Default)]
pub struct Stack {
    next: Id,
    pub frames: Vec<Frame>, // bottom to top
    pub active: Id,         // 0 = desktop
}
impl Stack {
    pub fn open(&mut self, area: Rect) -> Id {
        self.next += 1;
        let offset = (self.next % 7) as f32 * 22.;
        self.active = self.next;
        self.frames.push(Frame {
            id: self.next,
            rect: Rect::from_min_size(area.min + vec2(42. + offset, offset), vec2(655., 425.)),
            minimized: false,
            maximized: false,
        });
        self.next
    }
    pub fn focus(&mut self, id: Id) {
        if id == 0 {
            self.active = 0;
            return;
        }
        if let Some(i) = self.frames.iter().position(|f| f.id == id) {
            let mut f = self.frames.remove(i);
            f.minimized = false;
            self.frames.push(f);
            self.active = id;
        }
    }
    pub fn hide(&mut self, id: Id, close: bool) {
        if close {
            self.frames.retain(|f| f.id != id)
        } else if let Some(f) = self.frames.iter_mut().find(|f| f.id == id) {
            f.minimized = true
        }
        if self.active == id {
            self.active = self
                .frames
                .iter()
                .rev()
                .find(|f| !f.minimized)
                .map_or(0, |f| f.id)
        }
    }
    pub fn cycle(&mut self, back: bool) {
        let mut ids: Vec<_> = self.frames.iter().map(|f| f.id).collect();
        ids.sort_unstable();
        let next = if back {
            ids.iter()
                .rev()
                .find(|&&id| id < self.active)
                .or(ids.last())
        } else {
            ids.iter().find(|&&id| id > self.active).or(ids.first())
        };
        if let Some(&id) = next {
            self.focus(id)
        }
    }
    pub fn top(&self, area: Rect, p: Pos2) -> Id {
        self.frames
            .iter()
            .rev()
            .find(|f| !f.minimized && f.bounds(area).contains(p))
            .map_or(0, |f| f.id)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;
    fn sample(name: &str) -> Item {
        Item {
            host: None,
            path: format!("C:\\{name}"),
            dir: true,
        }
    }
    #[test]
    fn layout_selection_drag() -> Result<()> {
        let icons = [sample("a"), sample("b"), sample("c")];
        let mut l = Layout::default();
        l.arrange(&icons, 220., &[]);
        assert_eq!(l.at(&icons[2]), pos2(0., 94.));
        let tiles = icons
            .iter()
            .map(|i| (Rect::from_min_size(l.at(i), TILE), i.clone()))
            .collect::<Vec<_>>();
        let mut s = Selection::default();
        s.marquee(
            0,
            Rect::from_two_pos(pos2(125., 12.), pos2(20., 64.)),
            &tiles,
            &[],
        );
        assert_eq!(s.items, icons[..2]);
        s.pick(0, icons[1].clone(), true);
        s.arrow(0, &tiles, Vec2::Y);
        assert_eq!(s.items, [icons[2].clone()]);
        l.translate(&icons, 220., &s.items, vec2(82., -82.));
        assert_eq!(l.at(&icons[2]), pos2(108., 0.));
        assert_ne!(l.at(&icons[1]), l.at(&icons[2]));
        l.free = true;
        l.translate(&icons, 220., &s.items, vec2(-11., 15.));
        let d = tempfile::tempdir()?;
        l.save(d.path())?;
        assert_eq!(Layout::load(d.path())?.at(&icons[2]), pos2(97., 15.));
        assert!(icons[0].destination(&sample("A\\child")).is_err());
        assert_eq!(icons[0].destination(&icons[1])?.path, r"C:\b\a");
        Ok(())
    }
    #[test]
    fn z_order_resize_alt_tab() {
        let mut stack = Stack::default();
        let area = Rect::from_min_size(pos2(0., 0.), vec2(1000., 700.));
        let a = stack.open(area);
        let b = stack.open(area);
        let c = stack.open(area);
        stack.focus(a);
        assert_eq!(stack.top(area, pos2(200., 200.)), a);
        stack.cycle(false);
        assert_eq!(stack.active, b);
        stack.hide(b, false);
        assert_eq!(stack.active, a);
        stack.cycle(true);
        assert_eq!(stack.active, c);
        stack.hide(c, true);
        stack.cycle(false);
        assert_eq!(stack.active, b);
        let f = stack.frames.last_mut().unwrap();
        assert!(!f.minimized);
        f.change(area, [-1, -1], vec2(500., 500.));
        assert_eq!(f.rect.size(), vec2(320., 190.));
        f.change(area, [0, 0], vec2(-900., -900.));
        assert_eq!(f.rect.min, area.min);
        f.change(area, [1, 1], vec2(55., 40.));
        let restored = f.rect;
        f.maximized = true;
        assert_eq!(f.bounds(area), area);
        f.maximized = false;
        assert_eq!(f.bounds(area), restored);
    }
}
