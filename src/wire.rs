use anyhow::{Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde::{Serialize, de::DeserializeOwned};
use snow::{Builder, Keypair, TransportState};
use socket2::{Domain, Socket, Type};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpStream, UdpSocket},
    time::Duration,
};

pub type Addr = SocketAddrV4;
pub type Key = [u8; 32];
pub fn code(k: &[u8]) -> String {
    B64.encode(k)
}
pub fn decode(s: &str) -> Result<Key> {
    B64.decode(s.trim())?
        .try_into()
        .map_err(|_| anyhow::anyhow!("Нужен полный код устройства"))
}
fn builder(discovery: bool) -> Builder<'static> {
    Builder::new("Noise_IK_25519_ChaChaPoly_SHA256".parse().unwrap()).prologue(if discovery {
        b"OnePC/find/1"
    } else {
        b"OnePC/rpc/1"
    })
}
pub struct Identity {
    pair: Keypair,
    pub addr: Addr,
    prefix: u8,
}
impl Identity {
    pub fn new(addr: Addr, prefix: u8) -> Result<Self> {
        ensure!((1..=32).contains(&prefix));
        Ok(Self {
            pair: builder(false).generate_keypair()?,
            addr,
            prefix,
        })
    }
    pub fn key(&self) -> Key {
        self.pair.public.as_slice().try_into().unwrap()
    }
    pub fn allows(&self, ip: Ipv4Addr) -> bool {
        let mine = *self.addr.ip();
        if mine.is_loopback() {
            return ip == mine;
        }
        ip.is_private() && (u32::from(mine) ^ u32::from(ip)).leading_zeros() >= self.prefix.into()
    }
    pub fn discover(&self, key: Key, port: u16) -> Result<Addr> {
        let ip = *self.addr.ip();
        let target = if ip.is_loopback() {
            ip
        } else {
            ensure!(self.prefix <= 30, "Используйте адрес");
            Ipv4Addr::from(u32::from(ip) | (u32::MAX >> self.prefix))
        };
        ensure!(self.allows(target), "Используйте адрес в локальной подсети");
        let sock = UdpSocket::bind((ip, 0))?;
        sock.set_broadcast(true)?;
        sock.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut h = builder(true)
            .local_private_key(&self.pair.private)
            .remote_public_key(&key)
            .build_initiator()?;
        let mut buf = [0; 256];
        let n = h.write_message(b"find", &mut buf)?;
        sock.send_to(&buf[..n], (target, port))?;
        let (n, from) = sock.recv_from(&mut buf)?;
        let std::net::SocketAddr::V4(a) = from else {
            bail!("IPv4")
        };
        ensure!(self.allows(*a.ip()) && a.port() == port);
        let mut out = [0; 16];
        let n = h.read_message(&buf[..n], &mut out)?;
        ensure!(&out[..n] == b"here");
        Ok(a)
    }
    pub fn answer(&self, packet: &[u8]) -> Result<Vec<u8>> {
        let mut h = builder(true)
            .local_private_key(&self.pair.private)
            .build_responder()?;
        let mut out = [0; 256];
        let n = h.read_message(packet, &mut out)?;
        ensure!(&out[..n] == b"find");
        let n = h.write_message(b"here", &mut out)?;
        Ok(out[..n].to_vec())
    }
    pub fn connect(&self, addr: Addr, key: Key) -> Result<Channel> {
        ensure!(self.allows(*addr.ip()), "Адрес вне выбранной подсети");
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
        socket.bind(&Addr::new(*self.addr.ip(), 0).into())?;
        socket.connect_timeout(&addr.into(), Duration::from_secs(3))?;
        self.handshake(socket.into(), Some(key))
    }
    pub fn handshake(&self, mut stream: TcpStream, target: Option<Key>) -> Result<Channel> {
        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let mut buf = [0; 256];
        let b = builder(false).local_private_key(&self.pair.private);
        let mut h = if let Some(ref key) = target {
            b.remote_public_key(key).build_initiator()?
        } else {
            b.build_responder()?
        };
        for _ in 0..2 {
            if h.is_my_turn() {
                let n = h.write_message(&[], &mut buf)?;
                write_packet(&mut stream, &buf[..n])?;
            } else {
                let data = read_packet(&mut stream, 256)?;
                ensure!(h.read_message(&data, &mut buf)? == 0);
            }
        }
        let peer = h.get_remote_static().unwrap().try_into()?;
        if target.is_some() {
            stream.set_read_timeout(Some(Duration::from_secs(100)))?;
        }
        Ok(Channel {
            stream,
            peer,
            noise: h.into_transport_mode()?,
        })
    }
}
fn read_packet(s: &mut TcpStream, max: usize) -> Result<Vec<u8>> {
    let mut size = [0; 2];
    s.read_exact(&mut size)?;
    let n = u16::from_be_bytes(size) as usize;
    ensure!(n > 0 && n <= max);
    let mut data = vec![0; n];
    s.read_exact(&mut data)?;
    Ok(data)
}
fn write_packet(s: &mut TcpStream, data: &[u8]) -> Result<()> {
    s.write_all(&u16::try_from(data.len())?.to_be_bytes())?;
    s.write_all(data)?;
    Ok(())
}
pub struct Channel {
    stream: TcpStream,
    pub peer: Key,
    noise: TransportState,
}
pub const BLOCK: usize = 60 * 1024;
impl Channel {
    pub fn read_timeout(&self, seconds: u64) -> Result<()> {
        self.stream
            .set_read_timeout(Some(Duration::from_secs(seconds)))?;
        Ok(())
    }
    pub fn send(&mut self, bytes: &[u8]) -> Result<()> {
        ensure!(bytes.len() <= BLOCK);
        let mut buf = vec![0; bytes.len() + 16];
        let n = self.noise.write_message(bytes, &mut buf)?;
        write_packet(&mut self.stream, &buf[..n])
    }
    pub fn recv(&mut self) -> Result<Vec<u8>> {
        let data = read_packet(&mut self.stream, BLOCK + 16)?;
        let mut out = vec![0; data.len()];
        let n = self.noise.read_message(&data, &mut out)?;
        out.truncate(n);
        Ok(out)
    }
    pub fn put<T: Serialize>(&mut self, value: &T) -> Result<()> {
        let data = serde_json::to_vec(value)?;
        self.send(&(data.len() as u64).to_be_bytes())?;
        for b in data.chunks(BLOCK) {
            self.send(b)?;
        }
        Ok(())
    }
    pub fn get<T: DeserializeOwned>(&mut self, max: usize) -> Result<T> {
        let bytes = self.recv()?;
        ensure!(bytes.len() == 8);
        let size = u64::from_be_bytes(bytes.try_into().unwrap());
        ensure!(size <= max as u64, "Слишком большой ответ");
        let mut data = Vec::new();
        while data.len() < size as usize {
            let b = self.recv()?;
            ensure!(!b.is_empty());
            data.extend(b);
        }
        ensure!(data.len() == size as usize);
        Ok(serde_json::from_slice(&data)?)
    }
}
