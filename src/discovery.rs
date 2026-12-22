use crate::{
    node::{Node, Peer, VERSION_ERROR},
    wire::{Addr, announcement_info, generate, same_subnet},
};
use anyhow::{Context, Result, ensure};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const FIND: &[u8] = b"OnePC Plus/find/4";
const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 45, 31);
#[derive(Clone)]
pub struct Seen {
    pub version: Option<String>,
    pub peer: Peer,
    pub name: String,
    pub last: Instant,
}

pub fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "-_. ".contains(c))
}
impl Node {
    fn record(&self, addr: Addr, private: &[u8], data: &[u8]) -> Result<()> {
        let (key, payload) = announcement_info(private, data).context(VERSION_ERROR)?;
        let (name, version) = if let Some((name, v)) = payload.split_once('|') {
            crate::release::number(v)?;
            (name.to_owned(), Some(v.to_owned()))
        } else {
            (payload, None)
        };
        ensure!(
            valid(&name) && self.id.allows(*addr.ip()) && key != self.id.key(),
            "Недопустимое устройство или собственный адрес"
        );
        let mut list = self.seen.lock().unwrap();
        list.retain(|d| {
            d.last.elapsed().as_secs() < 12 && d.peer.key != key && d.peer.addr != addr
        });
        if list.len() < 128 {
            list.push(Seen {
                version,
                peer: Peer { addr, key },
                name,
                last: Instant::now(),
            })
        }
        Ok(())
    }
    pub fn devices(&self) -> Vec<Seen> {
        let mut list = self.seen.lock().unwrap();
        list.retain(|d| d.last.elapsed().as_secs() < 12);
        list.sort_by_key(|d| d.peer.addr);
        list.clone()
    }
    // Reserved prefix outside the Noise frame length range. Never serves RPCs.
    pub fn accept(&self, mut s: TcpStream, a: Addr) -> Result<()> {
        s.set_nonblocking(false)?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut b = [0];
        if s.peek(&mut b)? == 1 && b == [255] {
            let mut tag = [0; 4];
            s.read_exact(&mut tag)?;
            if tag == *crate::update::TAG {
                let mut c = self.id.update_channel(s, None)?;
                return self.serve_update(&mut c, a);
            }
            if tag == *crate::update::TAG_V2 {
                let mut c = self.id.update_v2_channel(s, None)?;
                return self.serve_update_v2(&mut c, a);
            }
            ensure!(tag == *b"\xffOP4");
            let mut recipient = [0; 32];
            s.read_exact(&mut recipient)?;
            s.write_all(&self.id.announce(&recipient, &self.advertisement())?)?;
            return Ok(());
        }
        let mut c = self.id.handshake(s, None)?;
        self.serve(&mut c, a)
    }
    pub fn manual(&self, addr: Addr) -> Result<()> {
        let mut s = self.id.dial(addr)?;
        s.set_read_timeout(Some(Duration::from_secs(4)))?;
        s.write_all(b"\xffOP4")?;
        let scan = generate()?;
        s.write_all(&scan.public)?;
        let mut data = vec![];
        s.take(1024).read_to_end(&mut data).context(VERSION_ERROR)?;
        self.record(addr, &scan.private, &data)
    }
    pub fn search(&self, ip: Ipv4Addr, prefix: u8, port: u16) -> Result<()> {
        let scan = generate()?;
        let query = [FIND, &scan.public].concat();
        let sock = UdpSocket::bind((ip, 0))?;
        if ip.is_loopback() {
            sock.send_to(&query, (ip, port))?;
        } else {
            socket2::SockRef::from(&sock).set_multicast_if_v4(&ip)?;
            sock.set_multicast_ttl_v4(1)?;
            sock.send_to(&query, (GROUP, port))?;
        }
        let start = Instant::now();
        let mut data = [0; 1024];
        while start.elapsed() < Duration::from_millis(650) {
            sock.set_read_timeout(Some(Duration::from_millis(160)))?;
            match sock.recv_from(&mut data) {
                Ok((len, SocketAddr::V4(from)))
                    if from.port() == port && same_subnet(ip, prefix, *from.ip()) =>
                {
                    let _ = self.record(from, &scan.private, &data[..len]);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => return Err(e.into()),
                _ => (),
            }
        }
        Ok(())
    }
    pub fn listen(
        self: &Arc<Self>,
        udp: UdpSocket,
        ip: Ipv4Addr,
        prefix: u8,
        alive: &Arc<AtomicBool>,
    ) {
        let port = self.id.addr.port();
        if !ip.is_loopback() {
            if let Err(e) = udp.join_multicast_v4(&GROUP, &ip) {
                let _ = self.audit(&crate::i18n::trs(format!("Поиск {ip}: {e}")));
            }
            let weak = Arc::downgrade(self);
            let alive = alive.clone();
            thread::spawn(move || {
                while let Some(n) = weak.upgrade() {
                    if n.stopped() || !alive.load(Ordering::Acquire) {
                        break;
                    }
                    if let Err(e) = n.search(ip, prefix, port) {
                        let _ = n.audit(&crate::i18n::trs(format!("Поиск {ip}: {e}")));
                    }
                    drop(n);
                    thread::sleep(Duration::from_secs(3));
                }
            });
        }
        let weak = Arc::downgrade(self);
        let alive = alive.clone();
        thread::spawn(move || {
            let mut buf = [0; 512];
            loop {
                let packet = udp.recv_from(&mut buf);
                let Some(n) = weak.upgrade() else { break };
                if n.stopped() || !alive.load(Ordering::Acquire) {
                    break;
                }
                if let Ok((len, SocketAddr::V4(from))) = packet
                    && same_subnet(ip, prefix, *from.ip())
                {
                    let data = &buf[..len];
                    let reply = if let Some(recipient) = data.strip_prefix(FIND) {
                        n.id.announce(recipient, &n.advertisement())
                    } else {
                        n.id.answer(data)
                    };
                    if let Ok(bytes) = reply {
                        let _ = udp.send_to(&bytes, from);
                    }
                }
            }
        });
    }
}
