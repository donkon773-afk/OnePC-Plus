#[cfg(test)]
use anyhow::bail;
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde::{Serialize, de::DeserializeOwned};
use snow::{Builder, Keypair, TransportState};
use socket2::{Domain, Socket, Type};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddrV4, TcpStream},
    sync::RwLock,
    time::Duration,
};

pub type Addr = SocketAddrV4;
pub type Key = [u8; 32];
pub fn code(k: &[u8]) -> String {
    B64.encode(k)
}
#[cfg(test)]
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
    /// Адреса, на которых узел сейчас слушает. Меняются на ходу вместе с сетью.
    nets: RwLock<Vec<(Ipv4Addr, u8)>>,
}
pub fn generate() -> Result<Keypair> {
    Ok(builder(false).generate_keypair()?)
}
pub(crate) fn same_subnet(mine: Ipv4Addr, prefix: u8, ip: Ipv4Addr) -> bool {
    if mine.is_loopback() {
        return ip == mine;
    }
    mine.is_private()
        && ip.is_private()
        && (u32::from(mine) ^ u32::from(ip)).leading_zeros() >= prefix.into()
}
impl Identity {
    pub fn load(addr: Addr, nets: Vec<(Ipv4Addr, u8)>, s: &crate::store::Settings) -> Self {
        Self {
            addr,
            nets: RwLock::new(nets),
            pair: Keypair {
                private: s.private.to_vec(),
                public: s.public.to_vec(),
            },
        }
    }
    pub fn nets(&self) -> Vec<(Ipv4Addr, u8)> {
        self.nets.read().unwrap().clone()
    }
    pub fn set_nets(&self, nets: Vec<(Ipv4Addr, u8)>) {
        *self.nets.write().unwrap() = nets;
    }
    /// Адрес для показа: сеть могла появиться уже после запуска.
    pub fn current(&self) -> Addr {
        let nets = self.nets.read().unwrap();
        Addr::new(nets.first().map_or(*self.addr.ip(), |n| n.0), self.addr.port())
    }
    pub fn route(&self, ip: Ipv4Addr) -> Result<Ipv4Addr> {
        self.nets
            .read()
            .unwrap()
            .iter()
            .filter(|(mine, prefix)| same_subnet(*mine, *prefix, ip))
            .max_by_key(|n| n.1)
            .map(|n| n.0)
            .ok_or_else(|| anyhow::anyhow!("Адрес вне локальной подсети"))
    }
    #[cfg(test)]
    pub fn new(addr: Addr, prefix: u8) -> Result<Self> {
        ensure!((1..=32).contains(&prefix));
        Ok(Self {
            pair: builder(false).generate_keypair()?,
            addr,
            nets: RwLock::new(vec![(*addr.ip(), prefix)]),
        })
    }
    pub fn key(&self) -> Key {
        self.pair.public.as_slice().try_into().unwrap()
    }
    pub fn allows(&self, ip: Ipv4Addr) -> bool {
        self.route(ip).is_ok()
    }
    #[cfg(test)]
    pub fn discover(&self, key: Key, port: u16) -> Result<Addr> {
        let ip = *self.addr.ip();
        let target = if ip.is_loopback() {
            ip
        } else {
            let prefix = self.nets()[0].1;
            ensure!(prefix <= 30, "Используйте адрес");
            Ipv4Addr::from(u32::from(ip) | (u32::MAX >> prefix))
        };
        ensure!(self.allows(target), "Используйте адрес в локальной подсети");
        let sock = std::net::UdpSocket::bind((ip, 0))?;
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
        self.handshake(self.dial(addr)?, Some(key))
    }
    pub fn dial(&self, addr: Addr) -> Result<TcpStream> {
        let source = self.route(*addr.ip())?;
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
        socket.bind(&Addr::new(source, 0).into())?;
        socket.connect_timeout(&addr.into(), Duration::from_secs(3))?;
        Ok(socket.into())
    }
    pub fn handshake(&self, stream: TcpStream, target: Option<Key>) -> Result<Channel> {
        self.session(stream, target, builder(false))
    }
    pub fn update_channel(&self, stream: TcpStream, target: Option<Key>) -> Result<Channel> {
        self.session(
            stream,
            target,
            Builder::new("Noise_IK_25519_ChaChaPoly_SHA256".parse()?)
                .prologue(b"OnePC Plus/update/1"),
        )
    }
    pub fn update_v2_channel(&self, stream: TcpStream, target: Option<Key>) -> Result<Channel> {
        self.session(
            stream,
            target,
            Builder::new("Noise_IK_25519_ChaChaPoly_SHA256".parse()?)
                .prologue(b"OnePC Plus/update/2"),
        )
    }
    fn session(
        &self,
        mut stream: TcpStream,
        target: Option<Key>,
        protocol: Builder<'static>,
    ) -> Result<Channel> {
        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let mut buf = [0; 256];
        let b = protocol.local_private_key(&self.pair.private);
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
            noise: std::sync::Arc::new(std::sync::Mutex::new(h.into_transport_mode()?)),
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
    noise: std::sync::Arc<std::sync::Mutex<TransportState>>,
}
pub const BLOCK: usize = 60 * 1024;
/// Буферы сокета для файлов и блоков. Обычным запросам они только добавили бы задержку.
const BULK_BUFFER: usize = 2 * 1024 * 1024;
const BULK_TIMEOUT: Duration = Duration::from_secs(60);
impl Channel {
    /// Режим объёмной передачи: большие буферы, терпеливые таймауты (диск той стороны
    /// может отставать) и keepalive, чтобы пропавший ПК замечался и при долгом ожидании.
    pub fn bulk(&self) -> Result<()> {
        let socket = socket2::SockRef::from(&self.stream);
        let _ = socket.set_recv_buffer_size(BULK_BUFFER);
        let _ = socket.set_send_buffer_size(BULK_BUFFER);
        self.keepalive();
        self.stream.set_read_timeout(Some(BULK_TIMEOUT))?;
        self.stream.set_write_timeout(Some(BULK_TIMEOUT))?;
        Ok(())
    }
    /// Без keepalive выключенный из розетки ПК держал бы долгое чтение до его таймаута.
    pub fn keepalive(&self) {
        let _ = socket2::SockRef::from(&self.stream).set_tcp_keepalive(
            &socket2::TcpKeepalive::new()
                .with_time(Duration::from_secs(15))
                .with_interval(Duration::from_secs(5)),
        );
    }
    /// Ждёт ответа не дольше `wait`, ничего не читая. true — есть что читать (или связь
    /// закрыта: причину сообщит само чтение).
    pub fn answered(&self, wait: Duration) -> bool {
        use std::io::ErrorKind::{TimedOut, WouldBlock};
        let usual = self.stream.read_timeout().ok().flatten();
        let _ = self.stream.set_read_timeout(Some(wait));
        let got = self.stream.peek(&mut [0]);
        let _ = self.stream.set_read_timeout(usual);
        !matches!(got, Err(e) if matches!(e.kind(), TimedOut | WouldBlock))
    }
    /// После отказа дочитывает то, что та сторона уже отправила: закрытие сокета с
    /// непрочитанными данными сбросило бы соединение раньше, чем дойдёт причина отказа.
    pub fn drain(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Write);
        let _ = self
            .stream
            .set_read_timeout(Some(Duration::from_millis(500)));
        let start = std::time::Instant::now();
        let mut buf = vec![0; BLOCK];
        while start.elapsed() < Duration::from_secs(3)
            && matches!(self.stream.read(&mut buf), Ok(n) if n > 0)
        {}
    }
    // Exactly one IO owner per direction. Never hold the Noise lock across socket IO.
    pub fn opposite(&self) -> Result<Self> {
        Ok(Self {
            stream: self.stream.try_clone()?,
            peer: self.peer,
            noise: self.noise.clone(),
        })
    }
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
    pub fn stop_read(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Read);
    }

    pub fn read_timeout(&self, seconds: u64) -> Result<()> {
        self.stream
            .set_read_timeout(Some(Duration::from_secs(seconds)))?;
        Ok(())
    }
    /// Неблокирующая проверка: закрыл ли удалённый узел соединение или прислал сигнал отмены.
    /// Вызывать только когда канал ожидает завершения операции и не читает полезные данные.
    pub fn peer_disconnected(&self) -> bool {
        if self.stream.set_nonblocking(true).is_err() {
            return false;
        }
        let mut buf = [0u8; 1];
        let closed = match self.stream.peek(&mut buf) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(_) => true,
        };
        let _ = self.stream.set_nonblocking(false);
        closed
    }
    pub fn send(&mut self, bytes: &[u8]) -> Result<()> {
        ensure!(bytes.len() <= BLOCK);
        // Длина и данные одной записью: при TCP_NODELAY длина уходила бы отдельным пакетом.
        let mut buf = vec![0; 2 + bytes.len() + 16];
        let n = self
            .noise
            .lock()
            .unwrap()
            .write_message(bytes, &mut buf[2..])?;
        buf[..2].copy_from_slice(&u16::try_from(n)?.to_be_bytes());
        self.stream.write_all(&buf[..2 + n])?;
        Ok(())
    }
    pub fn recv(&mut self) -> Result<Vec<u8>> {
        let data = read_packet(&mut self.stream, BLOCK + 16)?;
        let mut out = vec![0; data.len()];
        let n = self.noise.lock().unwrap().read_message(&data, &mut out)?;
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

// Each scan uses a fresh receiver key. Noise X hides the responder's name
// and binds it to its static key. Discovery never creates a grant.
fn announcement() -> Builder<'static> {
    Builder::new("Noise_X_25519_ChaChaPoly_SHA256".parse().unwrap())
        .prologue(b"OnePC Plus/announcement/4")
}
impl Identity {
    pub fn announce(&self, recipient: &[u8], name: &str) -> Result<Vec<u8>> {
        ensure!(recipient.len() == 32);
        let mut state = announcement()
            .local_private_key(&self.pair.private)
            .remote_public_key(recipient)
            .build_initiator()?;
        let mut buf = vec![0; 512];
        let n = state.write_message(name.as_bytes(), &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }
}
pub fn announcement_info(private: &[u8], packet: &[u8]) -> Result<(Key, String)> {
    let mut state = announcement()
        .local_private_key(private)
        .build_responder()?;
    let mut buf = [0; 1024];
    let n = state.read_message(packet, &mut buf)?;
    let key = state
        .get_remote_static()
        .ok_or_else(|| anyhow::anyhow!("Нет ключа"))?
        .try_into()?;
    Ok((key, std::str::from_utf8(&buf[..n])?.to_owned()))
}

// Video gets independent keys. The second IK transcript and both ephemeral
// port numbers travel inside the authenticated RPC, never in clear UDP.
impl Identity {
    pub(crate) fn video_socket(
        &self,
        c: &mut Channel,
        viewer: bool,
    ) -> Result<Option<(std::net::UdpSocket, snow::StatelessTransportState)>> {
        let std::net::SocketAddr::V4(remote) = c.stream.peer_addr()? else {
            anyhow::bail!("IPv4")
        };
        let local = self.route(*remote.ip())?;
        let socket = std::net::UdpSocket::bind((local, 0)).ok();
        let port = socket
            .as_ref()
            .and_then(|s| s.local_addr().ok())
            .map_or(0, |s| s.port());
        let b = Builder::new("Noise_IK_25519_ChaChaPoly_SHA256".parse()?)
            .prologue(b"OnePC Plus/video/1")
            .local_private_key(&self.pair.private);
        let mut h = if viewer {
            b.remote_public_key(&c.peer).build_initiator()?
        } else {
            b.build_responder()?
        };
        let mut buf = [0u8; 256];
        let mut peer_port = 0;
        for _ in 0..2 {
            if h.is_my_turn() {
                let n = h.write_message(&port.to_be_bytes(), &mut buf)?;
                c.send(&buf[..n])?;
            } else {
                let data = c.recv()?;
                ensure!(data.len() <= 256 && h.read_message(&data, &mut buf)? == 2);
                ensure!(
                    h.get_remote_static() == Some(c.peer.as_slice()),
                    "Ключ видеоканала изменился"
                );
                peer_port = u16::from_be_bytes([buf[0], buf[1]]);
            }
        }
        let Some(socket) = socket.filter(|_| peer_port != 0) else {
            return Ok(None);
        };
        socket.connect(Addr::new(*remote.ip(), peer_port))?;
        let _ = socket2::SockRef::from(&socket).set_recv_buffer_size(4 * 1024 * 1024);
        socket.set_read_timeout(Some(Duration::from_millis(15)))?;
        let noise = h.into_stateless_transport_mode()?;
        if viewer {
            // Prime the outbound UDP flow for stateful LAN firewalls. Directional
            // keys are independent. This side sends no other video datagrams.
            let n = noise.write_message(0, b"ready", &mut buf[8..])?;
            buf[..8].fill(0);
            let _ = socket.send(&buf[..8 + n]);
        }
        Ok(Some((socket, noise)))
    }
}
