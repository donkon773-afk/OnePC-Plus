use super::*;
use crate::{node::Access, release::number, restart::replace, store::Settings};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};

fn signer() -> Ed25519KeyPair {
    Ed25519KeyPair::from_pkcs8(
        Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .unwrap()
            .as_ref(),
    )
    .unwrap()
}

#[test]
fn strict_versions() -> Result<()> {
    assert!(newer("1.2.3+10", "1.2.3+9")?);
    assert!(newer("1.10.0+1", "1.9.0+500")?);
    assert!(!newer("1.0.0-rc.1+10", "1.0.0+1")?);
    assert!(!newer(VERSION, VERSION)?);
    for bad in ["1.0", "1.0.0", "1.0.0+01", "2.0.0+a", "1.2.3+1.0"] {
        assert!(number(bad).is_err())
    }
    Ok(())
}

#[test]
fn package_and_rollback() -> Result<()> {
    let dir = tempfile::tempdir_in("target-v2")?;
    let exe = dir.path().join("app.exe");
    let sig = exe.with_extension("exe.sig");
    fs::write(&exe, b"original")?;
    fs::write(&sig, b"old manifest")?;
    let key = signer();
    let public = code(key.public_key().as_ref());
    let mut pkg = Package {
        manifest: Manifest::sign(&key, "2.0.0+2", b"next"),
        data: b"next".to_vec(),
        key: [0; 32],
        epoch: 0,
        manual: false,
    };
    for version in ["2.0.0+2", "2.0.0+3", "3.0.0+1"] {
        assert!(replace(&exe, &pkg, &public, version, || panic!()).is_err());
    }
    pkg.manifest.version = "3.0.0+4".into();
    assert!(replace(&exe, &pkg, &public, VERSION, || panic!()).is_err());
    pkg.manifest.version = "2.0.0+2".into();
    let current = "1.0.0+1";
    assert!(
        replace(&exe, &pkg, &public, current, || {
            assert_eq!(fs::read(&exe)?, b"next");
            anyhow::bail!("failed start")
        })
        .is_err()
    );
    assert_eq!(fs::read(&exe)?, b"original");
    assert_eq!(fs::read(&sig)?, b"old manifest");
    replace(&exe, &pkg, &public, current, || Ok(()))?;
    assert_eq!(fs::read(&exe)?, b"next");
    assert_eq!(fs::read(exe.with_extension("exe.old"))?, b"original");
    Ok(())
}

#[test]
fn signed_loopback() -> Result<()> {
    let dir = tempfile::tempdir_in("target-v2")?;
    let start = |name: &str| Node::start("127.0.0.1:0".parse()?, &dir.path().join(name));
    let a = start("client")?;
    let b = start("host")?;
    let peer = Peer {
        addr: b.id.addr,
        key: b.id.key(),
    };
    let key = signer();
    let public = code(key.public_key().as_ref());
    let old = "0.0.0+0";
    let data = vec![42; 2 * crate::wire::BLOCK + 5];
    let sig = b.updates.exe.with_extension("exe.sig");
    fs::write(&b.updates.exe, &data)?;
    let manifest = Manifest::sign(&key, VERSION, &data);
    fs::write(&sig, serde_json::to_vec(&manifest)?)?;
    a.manual(peer.addr)?;
    assert_eq!(a.devices()[0].version.as_deref(), Some(VERSION));
    assert!(a.fetch(peer, false, old, &public).is_err());
    let mut s = a.id.dial(peer.addr)?;
    s.write_all(TAG)?;
    let mut c = a.id.update_channel(s, Some(peer.key))?;
    assert!(c.recv().is_err());
    thread::scope(|scope| -> Result<()> {
        let join = scope.spawn(|| a.pair(peer, b.name.clone()));
        let limit = Instant::now();
        loop {
            if let Some(q) = b.prompts.lock().unwrap().pop_front() {
                assert!(q.pairing);
                q.answer.send(Some(Access::Monitor)).unwrap();
                break;
            }
            ensure!(limit.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(10));
        }
        join.join().unwrap()?;
        Ok(())
    })?;
    assert!(
        b.events
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.contains("нет доверия"))
    );
    assert!(a.updates.auto.load(Relaxed));
    a.set_auto(false)?;
    assert!(
        !Updates::new(&a.profile, &Settings::open(&a.profile)?)?
            .auto
            .load(Relaxed)
    );
    assert!(a.fetch(peer, false, old, &public)?.is_none());
    assert_eq!(a.fetch(peer, true, old, &public)?.unwrap().data, data);
    a.set_auto(true)?;
    assert!(a.fetch(peer, true, VERSION, &public)?.is_none());
    assert!(
        a.fetch(peer, true, old, &code(signer().public_key().as_ref()))
            .is_err()
    );
    let mut bad = data.clone();
    bad[0] ^= 1;
    fs::write(&b.updates.exe, bad)?;
    assert!(a.fetch(peer, false, old, &public).is_err());
    fs::write(&b.updates.exe, &data)?;
    let pkg = a.fetch(peer, false, old, &public)?.unwrap();
    assert_eq!(pkg.data, data);
    *a.updates.pending.lock().unwrap() = Some(pkg);
    a.forget(peer.key)?;
    assert!(a.take_update().is_none());
    Ok(())
}
