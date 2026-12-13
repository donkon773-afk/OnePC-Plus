use crate::{
    actions::{Reply, Request},
    node::{Access, Node, Peer},
    wire::Addr,
};
use anyhow::{Result, ensure};
use std::{
    fs,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

#[test]
#[ignore = "spawned by profile_roundtrip"]
fn profile_host() -> Result<()> {
    let Some(path) = std::env::var_os("ONEPC_TEST_HOST") else {
        return Ok(());
    };
    let dir = Path::new(&path);
    let host = Node::start("127.0.0.1:0".parse()?, dir)?;
    let peer = Peer {
        addr: host.id.addr,
        key: host.id.key(),
    };
    fs::write(dir.join("endpoint.tmp"), serde_json::to_vec(&peer)?)?;
    fs::rename(dir.join("endpoint.tmp"), dir.join("endpoint"))?;
    let start = Instant::now();
    while !dir.join("stop").exists() {
        ensure!(start.elapsed().as_secs() < 25, "controller timeout");
        if let Some(q) = host.prompts.lock().unwrap().pop_front() {
            ensure!(
                q.pairing && !dir.join("silent").exists(),
                "unexpected prompt"
            );
            q.answer.send(Some(Access::Monitor)).unwrap();
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn with_host(dir: &Path, work: impl FnOnce(Peer) -> Result<()>) -> Result<()> {
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--ignored",
            "--exact",
            "profile_tests::profile_host",
            "--nocapture",
        ])
        .env("ONEPC_TEST_HOST", dir)
        .spawn()?;
    let start = Instant::now();
    let result = (|| {
        while !dir.join("endpoint").exists() {
            ensure!(
                child.try_wait()?.is_none() && start.elapsed().as_secs() < 12,
                "host failed"
            );
            thread::sleep(Duration::from_millis(20));
        }
        let peer: Peer = serde_json::from_slice(&fs::read(dir.join("endpoint"))?)?;
        println!("host pid={} {}", child.id(), peer.addr);
        work(peer)
    })();
    fs::write(dir.join("stop"), [])?;
    ensure!(child.wait()?.success());
    fs::remove_file(dir.join("stop"))?;
    fs::remove_file(dir.join("endpoint"))?;
    result
}

#[test]
fn profile_roundtrip() -> Result<()> {
    fs::create_dir_all("target")?;
    let tmp = tempfile::tempdir_in("target")?;
    let dir = tmp.path().join("receiver");
    let local: Addr = "127.0.0.1:0".parse()?;
    let client = Node::start(local, &tmp.path().join("client"))?;
    println!("client {}", client.id.addr);
    let mut pinned = None;
    with_host(&dir, |peer| {
        ensure!(Node::start(local, &dir).is_err(), "profile lock");
        ensure!(client.call(peer, Request::Monitor, "").is_err());
        ensure!(matches!(
            client.call(peer, Request::Pair, "")?,
            Reply::Ok(_)
        ));
        pinned = Some(peer.key);
        Ok(())
    })?;
    fs::write(dir.join("silent"), [])?;
    with_host(&dir, |peer| {
        ensure!(Some(peer.key) == pinned);
        // A v3 request must still be rejected even if this key is trusted.
        let mut legacy = client.id.connect(peer.addr, peer.key)?;
        legacy.put(&Request::PlusPair)?;
        ensure!(
            matches!(legacy.get::<Reply>(4096)?,Reply::Error(msg) if msg.contains("обеих машинах"))
        );
        ensure!(matches!(
            client.call(peer, Request::Monitor, "")?,
            Reply::Stats(_)
        ));
        ensure!(client.call(peer, Request::Processes, "").is_err());
        let other = Node::start(local, &tmp.path().join("other"))?;
        ensure!(other.call(peer, Request::Monitor, "").is_err());
        Ok(())
    })?;
    let path = dir.join("trust.dat");
    verify_acl(&path)?;
    let mut data = fs::read(&path)?;
    ensure!(data.len() > 20 && !data.windows(32).any(|bytes| bytes == client.id.key()));
    *data.last_mut().unwrap() ^= 1;
    fs::write(&path, &data)?;
    ensure!(
        Node::start(local, &dir).is_err(),
        "damaged profile must fail closed"
    );
    ensure!(fs::read(&path)? == data);
    Ok(())
}

fn verify_acl(path: &Path) -> Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{Authorization::*, *},
    };
    let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        let mut acl = null_mut();
        let mut sd = null_mut();
        ensure!(
            GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut acl,
                null_mut(),
                &mut sd
            ) == 0
        );
        let mut control = 0;
        let mut rev = 0;
        let mut ace = null_mut();
        let mut token = [0usize; 128];
        let mut size = 0;
        let ok = GetSecurityDescriptorControl(sd, &mut control, &mut rev) != 0
            && control & SE_DACL_PROTECTED != 0
            && !acl.is_null()
            && (*acl).AceCount == 1
            && GetAce(acl, 0, &mut ace) != 0
            && GetTokenInformation(
                (-4isize) as _,
                TokenUser,
                token.as_mut_ptr().cast(),
                std::mem::size_of_val(&token) as u32,
                &mut size,
            ) != 0
            && EqualSid(
                (*token.as_ptr().cast::<TOKEN_USER>()).User.Sid,
                std::ptr::addr_of_mut!((*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast(),
            ) != 0;
        LocalFree(sd);
        ensure!(ok, "Expected a protected DACL for current user only")
    }
    Ok(())
}

#[test]
fn encrypted_discovery() -> Result<()> {
    use crate::wire::*;
    let id = Identity::new("127.0.0.1:0".parse()?, 32)?;
    let scan = generate()?;
    let name = "Test-Ноутбук";
    let mut reply = id.announce(&scan.public, name)?;
    ensure!(!reply.windows(name.len()).any(|w| w == name.as_bytes()));
    ensure!(announcement_info(&scan.private, &reply)? == (id.key(), name.to_owned()));
    ensure!(announcement_info(&generate()?.private, &reply).is_err());
    reply[0] ^= 1;
    ensure!(announcement_info(&scan.private, &reply).is_err());
    Ok(())
}
