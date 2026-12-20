use super::*;
use egui::{Event as E, Key, Modifiers, PointerButton, RawInput, pos2, vec2};
use std::fs;

fn run(ws: &mut Workspace, env: &Env<'_>, events: Vec<E>) {
    let modifiers = events
        .iter()
        .find_map(|e| match e {
            E::Key { modifiers, .. } => Some(*modifiers),
            _ => None,
        })
        .unwrap_or_default();
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1080., 740.))),
        events,
        modifiers,
        ..Default::default()
    };
    let output = env.ctx.run(input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| ws.show(ui, env));
    });
    assert!(!output.shapes.is_empty());
}
fn press(k: Key, modifiers: Modifiers) -> Vec<E> {
    [true, false]
        .map(|pressed| E::Key {
            key: k,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        })
        .to_vec()
}
fn mouse(pos: Pos2, button: PointerButton, pressed: bool) -> Vec<E> {
    vec![
        E::PointerMoved(pos),
        E::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Default::default(),
        },
    ]
}
#[test]
fn frames_mouse_keys_and_two_explorers() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let n = Node::start("127.0.0.1:0".parse()?, &dir.path().join("node"))?;
    let root = Item::folder(None, dir.path().display().to_string());
    let a = root.child(crate::i18n::tr("Книга.txt"), false)?;
    let b = root.child(crate::i18n::tr("Архив"), true)?;
    fs::write(&a.path, "abc")?;
    fs::create_dir(&b.path)?;
    let mut desk = Workspace {
        profile: n.profile.clone(),
        seen: vec![None],
        roots: HashMap::from([(None, root.clone())]),
        groups: HashMap::from([(None, vec![a.clone(), b.clone()])]),
        ..Default::default()
    };
    let ctx = egui::Context::default();
    let env = Env {
        node: &n,
        ctx: &ctx,
        hosts: &[Host::new(None, &Stats::default())],
        data: &HashMap::new(),
    };
    for _ in 0..2 {
        run(&mut desk, &env, vec![])
    }
    let point = desk.tiles[&0][0].0.center();
    let frame = |desk: &mut Workspace, events| run(desk, &env, events);
    frame(&mut desk, mouse(point, PointerButton::Primary, true));
    frame(&mut desk, mouse(point, PointerButton::Primary, false));
    assert_eq!(desk.selection.items, std::slice::from_ref(&a));
    frame(&mut desk, vec![E::Copy]);
    assert_eq!(desk.clipboard.as_ref().unwrap().0, std::slice::from_ref(&a));
    frame(&mut desk, press(Key::ArrowRight, Modifiers::NONE));
    assert_eq!(desk.selection.items, std::slice::from_ref(&b));
    frame(&mut desk, press(Key::F2, Modifiers::NONE));
    assert!(matches!(desk.dialog, Some(Dialog::Name(..))));
    desk.escape();
    frame(&mut desk, vec![]);
    frame(&mut desk, press(Key::A, Modifiers::CTRL));
    assert_eq!(desk.selection.items.len(), 2);
    frame(&mut desk, press(Key::Delete, Modifiers::NONE));
    assert!(matches!(
        desk.dialog,
        Some(Dialog::Confirm(Change::Recycle(_)))
    ));
    desk.escape();
    frame(&mut desk, vec![]);
    frame(&mut desk, mouse(point, PointerButton::Secondary, true));
    frame(&mut desk, mouse(point, PointerButton::Secondary, false));
    assert!(desk.menu.is_some());
    desk.escape();
    frame(&mut desk, vec![]);
    desk.selection.pick(0, a.clone(), false);
    frame(&mut desk, mouse(point, PointerButton::Primary, true));
    frame(&mut desk, vec![E::PointerMoved(point + vec2(5., 105.))]);
    frame(
        &mut desk,
        mouse(point + vec2(5., 105.), PointerButton::Primary, false),
    );
    assert_eq!(desk.layout.at(&a), pos2(0., 94.));
    frame(&mut desk, press(Key::Z, Modifiers::CTRL));
    assert_eq!(desk.layout.at(&a), Pos2::ZERO);
    desk.explorer(&n, root.clone());
    let first = desk.stack.active;
    desk.explorer(&n, b.clone());
    let second = desk.stack.active;
    for _ in 0..4 {
        frame(&mut desk, vec![])
    }
    frame(&mut desk, press(Key::Tab, Modifiers::ALT));
    assert_eq!(desk.stack.active, first);
    desk.stack.hide(first, false);
    assert_eq!(desk.stack.active, second);
    let rect = desk
        .stack
        .frames
        .iter()
        .find(|f| f.id == second)
        .unwrap()
        .rect;
    let title = rect.center_top() + vec2(0., 15.);
    frame(&mut desk, mouse(title, PointerButton::Primary, true));
    frame(&mut desk, vec![E::PointerMoved(title + vec2(40., 24.))]);
    frame(
        &mut desk,
        mouse(title + vec2(40., 24.), PointerButton::Primary, false),
    );
    let moved = desk.stack.frames.last().unwrap().rect;
    assert_eq!(moved.min, rect.min + vec2(40., 24.));
    let edge = moved.max - vec2(2., 2.);
    frame(&mut desk, mouse(edge, PointerButton::Primary, true));
    frame(&mut desk, vec![E::PointerMoved(edge + vec2(30., 22.))]);
    frame(
        &mut desk,
        mouse(edge + vec2(30., 22.), PointerButton::Primary, false),
    );
    assert_eq!(
        desk.stack.frames.last().unwrap().rect.size(),
        moved.size() + vec2(30., 22.)
    );
    // Side-by-side: target the second explorer's blank area. The shell
    // must queue a copy to its directory, without changing icon placement.
    desk.stack.focus(first);
    for f in &mut desk.stack.frames {
        let x = if f.id == first { 20. } else { 540. };
        f.rect = Rect::from_min_size(pos2(x, 45.), vec2(470., 490.));
    }
    for _ in 0..100 {
        frame(&mut desk, vec![]);
        if desk.tiles[&first].iter().any(|(_, i)| i == &a) {
            break;
        }
        thread::sleep(Duration::from_millis(5))
    }
    frame(&mut desk, vec![]);
    let from = desk.tiles[&first]
        .iter()
        .find(|(_, i)| i == &a)
        .unwrap()
        .0
        .center();
    let to = desk.grids[&second].center();
    frame(&mut desk, mouse(from, PointerButton::Primary, true));
    frame(&mut desk, vec![E::PointerMoved(from + vec2(14., 0.))]);
    frame(&mut desk, vec![E::PointerMoved(to)]);
    frame(&mut desk, mouse(to, PointerButton::Primary, false));
    assert!(
        matches!(&desk.dialog,Some(Dialog::Confirm(Change::Copy(items,dest,false,false))) if items==std::slice::from_ref(&a) && dest==&b)
    );
    let dest = Path::new(&b.path).join(a.name());
    assert!(!dest.exists());
    assert_eq!(desk.layout.at(&a), Pos2::ZERO);
    let Some(Dialog::Confirm(action)) = desk.dialog.take() else {
        unreachable!()
    };
    desk.request = Some(action);
    for _ in 0..200 {
        frame(&mut desk, vec![]);
        if !desk.busy() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!desk.busy(), "{}", desk.message);
    assert_eq!(fs::read(dest)?, b"abc");
    assert_eq!(fs::read(&a.path)?, b"abc");
    assert_eq!(desk.layout.at(&a), Pos2::ZERO);
    desk.start = true;
    frame(&mut desk, vec![]);
    desk.escape();
    desk.leave();
    n.shutdown();
    Ok(())
}
#[test]
fn transfer_collision_keeps_cut_source_and_undo_rename() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let n = Node::start("127.0.0.1:0".parse()?, &dir.path().join("node"))?;
    let root = Item::folder(None, dir.path().display().to_string());
    let item = root.child("a.txt", false)?;
    let folder = root.child("to", true)?;
    fs::write(&item.path, "original")?;
    fs::create_dir(&folder.path)?;
    let progress = Progress::default();
    let change = |cut| Change::Copy(vec![item.clone()], folder.clone(), cut, false);
    apply(&n, change(false), &progress)?;
    assert_eq!(progress.lock().unwrap().0, 1);
    fs::write(&item.path, "changed")?;
    assert!(apply(&n, change(true), &progress).is_err());
    assert_eq!(fs::read(&item.path)?, b"changed");
    assert_eq!(fs::read(folder.child("a.txt", false)?.path)?, b"original");
    let Data::Changed(Some(Undo::Files(undo)), _) =
        apply(&n, Change::Rename(item.clone(), "b.txt".into()), &progress)?
    else {
        unreachable!()
    };
    apply(&n, undo, &progress)?;
    assert_eq!(fs::read(&item.path)?, b"changed");
    let Data::Export(export) = apply(&n, Change::Export(vec![item]), &progress)? else {
        unreachable!()
    };
    let path = export.paths[0].clone();
    assert_eq!(fs::read(&path)?, b"changed");
    drop(export);
    assert!(!path.exists());
    n.shutdown();
    Ok(())
}

#[test]
fn remote_access_and_files() -> Result<()> {
    let d = tempfile::tempdir()?;
    let a = Node::start("127.0.0.1:0".parse()?, &d.path().join("a"))?;
    let b = Node::start("127.0.0.1:0".parse()?, &d.path().join("b"))?;
    let peer = Peer {
        addr: b.id.addr,
        key: b.id.key(),
    };
    let source = d.path().join("example.txt");
    let path = source.display().to_string();
    fs::write(&source, b"data")?;
    let call = |r| query(&a, Some(peer), r);
    assert!(call(Request::DesktopRoots).is_err());
    b.grants
        .lock()
        .unwrap()
        .insert(a.id.key(), (Access::Monitor, "A".into()));
    assert!(call(Request::Inspect(path.clone())).is_err());
    b.grants
        .lock()
        .unwrap()
        .insert(a.id.key(), (Access::Full, "A".into()));
    assert!(matches!(
        call(Request::Inspect(path.clone()))?,
        Reply::FileInfo(4, _, _, None)
    ));
    assert!(
        matches!(call(Request::Icons(vec![path.clone()]))?,Reply::Icons(v) if !v[0].is_empty())
    );
    let approve = |request, allow| {
        thread::scope(|scope| -> Result<Reply> {
            let run = scope.spawn(|| call(request));
            for _ in 0..500 {
                if let Some(q) = b.prompts.lock().unwrap().pop_front() {
                    assert_eq!(q.key, a.id.key());
                    q.answer.send(allow).unwrap();
                    return run.join().unwrap();
                }
                if run.is_finished() {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("Не было подтверждения")
        })
    };
    for r in [
        Request::Recycle(path.clone()),
        Request::Restore(path.clone()),
        Request::OpenFile(path.clone()),
        Request::Shortcut(path.clone(), path.clone()),
    ] {
        assert!(approve(r, None).is_err());
    }
    assert!(source.exists());
    approve(
        Request::Rename(path, "example2.txt".into()),
        Some(Access::Full),
    )?;
    let changed = d.path().join("example2.txt");
    let to = d.path().join("out");
    fs::create_dir(&to)?;
    let src = Item {
        host: Some(peer),
        path: changed.display().to_string(),
        dir: false,
    };
    let folder = Item::folder(None, to.display().to_string());
    apply(
        &a,
        Change::Copy(vec![src], folder, false, false),
        &Default::default(),
    )?;
    assert_eq!(fs::read(to.join("example2.txt"))?, b"data");
    assert!(changed.exists());
    a.shutdown();
    b.shutdown();
    Ok(())
}

#[test]
fn open_uses_profile_and_keeps_machine_identity() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let n = Node::start("127.0.0.1:0".parse()?, dir.path())?;
    let peer = Peer {
        addr: "127.0.0.1:45001".parse()?,
        key: [1; 32],
    };
    let mut hosts = [
        Host::new(None, &Stats::default()),
        Host::new(Some(peer), &Stats::default()),
    ];
    hosts[0].load = 90.;
    hosts[1].load = 5.;
    let data = HashMap::from([(
        Some(peer),
        Snapshot {
            programs: vec![("Editor".into(), r"D:\Apps\Editor.exe".into())],
            ..Default::default()
        },
    )]);
    let item = Item {
        host: None,
        path: r"C:\Editor.exe".into(),
        dir: false,
    };
    let mut remote = item.clone();
    remote.host = Some(peer);
    assert_ne!(remote.key(), item.key());
    let stable = remote.key();
    remote.host.as_mut().unwrap().addr.set_port(45002);
    assert_eq!(remote.key(), stable);
    let ctx = egui::Context::default();
    let route = |hosts: &[Host], wanted| {
        let env = Env {
            node: &n,
            ctx: &ctx,
            hosts,
            data: &data,
        };
        let mut ws = Workspace::default();
        ws.open(&env, 0, item.clone(), wanted);
        let Some(Dialog::Confirm(Change::Open(chosen))) = ws.dialog else {
            panic!("Нет подтверждения")
        };
        chosen
    };
    let picked = route(&hosts, None);
    assert_eq!(picked.host, Some(peer));
    assert_eq!(picked.path, r"D:\Apps\Editor.exe");
    assert_eq!(route(&hosts, Some(None)), item);
    hosts[1].profile.fullscreen_game = true;
    assert_eq!(route(&hosts, None), item);
    n.shutdown();
    Ok(())
}
