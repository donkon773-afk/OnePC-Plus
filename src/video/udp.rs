use crate::capture::Frame;
use anyhow::{Context, Result, ensure};
use snow::StatelessTransportState;
use std::{
    net::UdpSocket,
    time::{Duration, Instant},
};

pub type Link = (UdpSocket, StatelessTransportState);
const MTU: usize = 1200;
const HEADER: usize = 16; // frame u64, length u32, chunk u32 (high bit = parity)
const PAYLOAD: usize = MTU - 8 - 16 - HEADER;
const GROUP: usize = 8;
const PARITY: u32 = 1 << 31;
const LIMIT: usize = 8 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_millis(45);
#[derive(Default)]
struct Replay {
    high: u64,
    seen: [u64; 16],
}
impl Replay {
    fn accept(&mut self, n: u64) -> bool {
        if self.high.saturating_sub(n) >= 1024 {
            return false;
        }
        if n > self.high {
            for i in self.high.max(n.saturating_sub(1024))..n {
                self.seen[((i + 1) % 1024 / 64) as usize] &= !(1 << ((i + 1) % 64));
            }
            self.high = n;
        }
        let word = &mut self.seen[(n % 1024 / 64) as usize];
        let bit = 1 << (n % 64);
        let fresh = *word & bit == 0;
        *word |= bit;
        fresh
    }
}
fn xor(buf: &mut [u8], data: &[u8]) {
    for (a, b) in buf.iter_mut().zip(data) {
        *a ^= *b
    }
}
pub struct Sender {
    link: Link,
    nonce: u64,
}
impl Sender {
    pub fn new(link: Link) -> Self {
        Self { link, nonce: 0 }
    }
    pub fn frame(
        &mut self,
        f: &Frame,
        bytes: &[u8],
        allowed: &impl Fn() -> Result<()>,
    ) -> Result<()> {
        let mut body = serde_json::to_vec(f)?;
        body.push(0);
        body.extend_from_slice(bytes);
        let (socket, noise) = &self.link;
        let start = Instant::now();
        let chunks = body.len().div_ceil(PAYLOAD);
        let packets = chunks + chunks.div_ceil(GROUP);
        let mut sent = 0usize;
        fragments(f.number, &body, |plain| {
            if sent.is_multiple_of(8) {
                allowed()?;
            }
            let mut wire = [0; MTU];
            let nonce = self.nonce;
            self.nonce = nonce
                .checked_add(1)
                .context(crate::i18n::tr("Исчерпаны nonce"))?;
            wire[..8].copy_from_slice(&nonce.to_be_bytes());
            let n = noise.write_message(nonce, plain, &mut wire[8..])?;
            // Spread the burst over up to 1.5 ms. Avoid millisecond timer rounding.
            let target = Duration::from_nanos((sent * 1_500_000 / packets) as u64);
            while start.elapsed() < target {
                std::thread::yield_now()
            }
            ensure!(socket.send(&wire[..8 + n])? == 8 + n);
            sent += 1;
            Ok(())
        })
    }
}
fn fragments(number: u64, body: &[u8], mut emit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    ensure!((1..=LIMIT).contains(&body.len()));
    let mut packet = [0; HEADER + PAYLOAD];
    packet[..8].copy_from_slice(&number.to_be_bytes());
    packet[8..12].copy_from_slice(&(body.len() as u32).to_be_bytes());
    for (g, group) in body.chunks(PAYLOAD * GROUP).enumerate() {
        let mut parity = [0u8; PAYLOAD];
        for (i, data) in group.chunks(PAYLOAD).enumerate() {
            xor(&mut parity, data);
            packet[12..16].copy_from_slice(&((g * GROUP + i) as u32).to_be_bytes());
            packet[HEADER..HEADER + data.len()].copy_from_slice(data);
            emit(&packet[..HEADER + data.len()])?;
        }
        packet[12..16].copy_from_slice(&(PARITY | g as u32).to_be_bytes());
        packet[HEADER..].copy_from_slice(&parity);
        emit(&packet)?;
    }
    Ok(())
}
struct Partial {
    number: u64,
    started: Instant,
    bytes: Vec<u8>,
    seen: Vec<bool>,
    left: usize,
    parity: Vec<Option<Box<[u8; PAYLOAD]>>>,
}
impl Partial {
    fn insert(&mut self, index: u32, data: &[u8]) -> Result<()> {
        let g = if index & PARITY != 0 {
            let g = (index ^ PARITY) as usize;
            ensure!(g < self.parity.len() && data.len() == PAYLOAD);
            self.parity[g] = Some(Box::new(data.try_into()?));
            g
        } else {
            let i = index as usize;
            ensure!(i < self.seen.len());
            let tail = &mut self.bytes[i * PAYLOAD..];
            ensure!(data.len() == tail.len().min(PAYLOAD));
            if !self.seen[i] {
                tail[..data.len()].copy_from_slice(data);
                self.seen[i] = true;
                self.left -= 1;
            }
            i / GROUP
        };
        if self.parity[g].is_some() {
            let range = g * GROUP..((g + 1) * GROUP).min(self.seen.len());
            let mut missing = range.clone().filter(|i| !self.seen[*i]);
            if let Some(i) = missing.next()
                && missing.next().is_none()
            {
                let mut recovered = self.parity[g].take().unwrap();
                for j in range.filter(|j| *j != i) {
                    xor(&mut *recovered, &self.bytes[j * PAYLOAD..]);
                }
                let n = PAYLOAD.min(self.bytes.len() - i * PAYLOAD);
                self.bytes[i * PAYLOAD..][..n].copy_from_slice(&recovered[..n]);
                self.seen[i] = true;
                self.left -= 1;
            }
        }
        Ok(())
    }
}
#[derive(Default)]
struct Assembly {
    last: u64,
    current: Option<Partial>,
}
impl Assembly {
    fn expire(&mut self) -> Option<u64> {
        if self
            .current
            .as_ref()
            .is_some_and(|p| p.started.elapsed() > DEADLINE)
        {
            self.last = self.current.take()?.number;
            Some(self.last)
        } else {
            None
        }
    }
    fn push(&mut self, packet: &[u8]) -> Result<Option<Vec<u8>>> {
        ensure!(packet.len() > HEADER && packet.len() <= HEADER + PAYLOAD);
        let number = u64::from_be_bytes(packet[..8].try_into()?);
        let len = u32::from_be_bytes(packet[8..12].try_into()?) as usize;
        let index = u32::from_be_bytes(packet[12..16].try_into()?);
        ensure!((1..=LIMIT).contains(&len));
        if number <= self.last || self.current.as_ref().is_some_and(|p| p.number > number) {
            return Ok(None);
        }
        if self.current.as_ref().is_none_or(|p| p.number != number) {
            let count = len.div_ceil(PAYLOAD);
            self.current = Some(Partial {
                number,
                started: Instant::now(),
                bytes: vec![0; len],
                seen: vec![false; count],
                left: count,
                parity: vec![None; count.div_ceil(GROUP)],
            });
        }
        let frame = self.current.as_mut().unwrap();
        ensure!(frame.bytes.len() == len);
        frame.insert(index, &packet[HEADER..])?;
        if frame.left != 0 {
            return Ok(None);
        }
        self.last = number;
        Ok(Some(self.current.take().unwrap().bytes))
    }
}
#[derive(Default)]
pub struct Receiver {
    replay: Replay,
    assembly: Assembly,
}
pub enum Event {
    Frame(Frame, Vec<u8>),
    Lost(u64),
    Idle,
}
impl Receiver {
    pub fn receive(&mut self, (socket, noise): &Link) -> Result<Event> {
        let mut wire = [0; MTU + 1];
        let mut buf = [0; MTU];
        loop {
            if let Some(n) = self.assembly.expire() {
                return Ok(Event::Lost(n));
            }
            let n = match socket.recv(&mut wire) {
                Ok(n) if (24 + HEADER + 1..=MTU).contains(&n) => n,
                Ok(_) => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(Event::Idle);
                }
                Err(e) => return Err(e.into()),
            };
            let nonce = u64::from_be_bytes(wire[..8].try_into()?);
            let Ok(len) = noise.read_message(nonce, &wire[8..n], &mut buf) else {
                continue;
            };
            if !self.replay.accept(nonce) {
                continue;
            }
            if let Some(mut body) = self.assembly.push(&buf[..len])? {
                let pos = body
                    .iter()
                    .take(2048)
                    .position(|v| *v == 0)
                    .context(crate::i18n::tr("Видео: заголовок"))?;
                let f: Frame = serde_json::from_slice(&body[..pos])?;
                ensure!(f.number == self.assembly.last && f.len == body.len() - pos - 1 && f.nvenc);
                return Ok(Event::Frame(f, body.split_off(pos + 1)));
            }
        }
    }
}
pub struct Rate {
    pub mbps: u32,
    cap: u32,
    last: Instant,
}
impl Rate {
    pub fn new(cap: u32) -> Self {
        Self {
            mbps: cap,
            cap,
            last: Instant::now(),
        }
    }
    pub fn feedback(&mut self, loss: bool, rtt_ms: u64) {
        if loss || rtt_ms > 80 {
            if self.last.elapsed() >= Duration::from_millis(200) {
                self.mbps = (self.mbps * 7 / 10).max(1);
                self.last = Instant::now();
            }
        } else if self.last.elapsed() >= Duration::from_secs(1) {
            self.mbps = (self.mbps + 1).min(self.cap);
            self.last = Instant::now();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reorder_fec_replay_and_timeout() -> Result<()> {
        let data: Vec<_> = (0..PAYLOAD * 17 + 9).map(|i| (i * 53) as u8).collect();
        let mut packets = vec![];
        fragments(9, &data, |p| {
            assert!(p.len() + 24 <= 1200);
            packets.push(p.to_owned());
            Ok(())
        })?;
        let mut a = Assembly::default();
        let mut frame = None;
        for (i, p) in packets.iter().enumerate().rev() {
            if ![0, 12, 19].contains(&i) {
                frame = frame.or(a.push(p)?);
            }
        }
        assert_eq!(frame.unwrap(), data);
        assert!(a.push(&packets[0])?.is_none());
        let mut a = Assembly::default();
        for p in &packets[2..] {
            assert!(a.push(p)?.is_none())
        }
        a.current.as_mut().unwrap().started -= DEADLINE;
        assert_eq!(a.expire(), Some(9));
        assert!(a.push(&packets[1])?.is_none());
        let mut r = Replay::default();
        assert!(
            r.accept(0)
                && r.accept(1023)
                && r.accept(5)
                && !r.accept(0)
                && !r.accept(5)
                && r.accept(1024)
                && !r.accept(0)
                && r.accept(9999)
                && !r.accept(1024)
        );
        let mut rate = Rate::new(40);
        rate.last -= Duration::from_secs(1);
        rate.feedback(true, 3);
        assert_eq!(rate.mbps, 28);
        rate.last -= Duration::from_secs(1);
        rate.feedback(false, 1);
        assert_eq!(rate.mbps, 29);
        Ok(())
    }
}

#[test]
fn authenticated_datagrams() -> Result<()> {
    use crate::wire::{Addr, Identity};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr: Addr = listener.local_addr()?.to_string().parse()?;
    let a = Identity::new(addr, 8)?;
    let b = Identity::new(addr, 8)?;
    let (rx, tx) = std::thread::scope(|s| -> Result<_> {
        let host = s.spawn(|| -> Result<_> {
            let mut c = b.handshake(listener.accept()?.0, None)?;
            ensure!(c.peer == a.key());
            Ok(b.video_socket(&mut c, false)?.unwrap())
        });
        let mut c = a.connect(addr, b.key())?;
        let rx = a.video_socket(&mut c, true)?.unwrap();
        Ok((rx, host.join().unwrap()?))
    })?;
    let mut receiver = Receiver::default();
    let f = Frame {
        number: 1,
        len: 43,
        nvenc: true,
        ..Default::default()
    };
    let mut body = serde_json::to_vec(&f)?;
    body.push(0);
    body.extend_from_slice(&[77; 43]);
    let mut seq = 10;
    fragments(1, &body, |p| {
        let mut data = [0u8; MTU];
        let n = tx.1.write_message(seq, p, &mut data[8..])? + 8;
        data[..8].copy_from_slice(&seq.to_be_bytes());
        let mut bad = data;
        bad[n - 1] ^= 1;
        tx.0.send(&bad[..n])?;
        tx.0.send(&data[..n])?;
        tx.0.send(&data[..n])?;
        seq += 1;
        Ok(())
    })?;
    let Event::Frame(f, bytes) = receiver.receive(&rx)? else {
        anyhow::bail!("Нет кадра")
    };
    assert_eq!(f.number, 1);
    assert_eq!(bytes, vec![77; 43]);
    assert!(matches!(receiver.receive(&rx)?, Event::Idle));
    Ok(())
}
