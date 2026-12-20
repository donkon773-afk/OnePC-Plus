//! Минимальный HTTP/HTTPS клиент поверх системного Windows WinHTTP (`winhttp.dll`).
//! Поддерживает TLS (Schannel), потоковое чтение (SSE / chunked), таймауты и
//! мгновенную отмену активного запроса через `CancelToken`.

use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::c_void,
    net::IpAddr,
    ptr::null,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
const WINHTTP_ACCESS_TYPE_NO_PROXY: u32 = 1;
const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_ADDREQ_FLAG_ADD: u32 = 0x2000_0000;
const WINHTTP_ADDREQ_FLAG_REPLACE: u32 = 0x8000_0000;
const WINHTTP_QUERY_CONTENT_TYPE: u32 = 1;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

#[link(name = "winhttp")]
unsafe extern "system" {
    fn WinHttpOpen(
        psz_agent_w: *const u16,
        dw_access_type: u32,
        psz_proxy_w: *const u16,
        psz_proxy_bypass_w: *const u16,
        dw_flags: u32,
    ) -> *mut c_void;
    fn WinHttpSetTimeouts(
        h_internet: *mut c_void,
        n_resolve_timeout: i32,
        n_connect_timeout: i32,
        n_send_timeout: i32,
        n_receive_timeout: i32,
    ) -> i32;
    fn WinHttpConnect(
        h_session: *mut c_void,
        pswz_server_name: *const u16,
        n_server_port: u16,
        dw_reserved: u32,
    ) -> *mut c_void;
    fn WinHttpOpenRequest(
        h_connect: *mut c_void,
        pwsz_verb: *const u16,
        pwsz_object_name: *const u16,
        pwsz_version: *const u16,
        pwsz_referrer: *const u16,
        ppwsz_accept_types: *const *const u16,
        dw_flags: u32,
    ) -> *mut c_void;
    fn WinHttpAddRequestHeaders(
        h_request: *mut c_void,
        lpsz_headers: *const u16,
        dw_headers_length: u32,
        dw_modifiers: u32,
    ) -> i32;
    fn WinHttpSendRequest(
        h_request: *mut c_void,
        lpsz_headers: *const u16,
        dw_headers_length: u32,
        lp_optional: *const c_void,
        dw_optional_length: u32,
        dw_total_length: u32,
        dw_context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(h_request: *mut c_void, lp_reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        h_request: *mut c_void,
        dw_info_level: u32,
        pwsz_name: *const u16,
        lp_buffer: *mut c_void,
        lpdw_buffer_length: *mut u32,
        lpdw_index: *mut u32,
    ) -> i32;
    fn WinHttpReadData(
        h_request: *mut c_void,
        lp_buffer: *mut c_void,
        dw_number_of_bytes_to_read: u32,
        lpdw_number_of_bytes_read: *mut u32,
    ) -> i32;
    fn WinHttpCloseHandle(h_internet: *mut c_void) -> i32;
}

type CancelHook = (u64, Box<dyn FnOnce() + Send>);

/// Токен отмены для мгновенного прерывания HTTP-запросов, RPC-каналов и команд.
#[derive(Default)]
pub struct CancelToken {
    stopped: AtomicBool,
    next_id: AtomicU64,
    hooks: Mutex<Vec<CancelHook>>,
}

pub struct CancelGuard {
    token: Arc<CancelToken>,
    id: u64,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.token.unregister(self.id);
    }
}

impl CancelToken {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub fn cancel(&self) {
        self.stopped.store(true, Ordering::Release);
        let hooks = std::mem::take(&mut *self.hooks.lock().unwrap());
        for (_, f) in hooks {
            f();
        }
    }

    pub fn register(self: &Arc<Self>, f: impl FnOnce() + Send + 'static) -> CancelGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut guard = self.hooks.lock().unwrap();
        if self.stopped.load(Ordering::Acquire) {
            drop(guard);
            f();
        } else {
            guard.push((id, Box::new(f)));
        }
        CancelGuard {
            token: Arc::clone(self),
            id,
        }
    }

    fn unregister(&self, id: u64) {
        self.hooks.lock().unwrap().retain(|(k, _)| *k != id);
    }
}

#[derive(Debug, Clone)]
pub struct ParsedUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

pub fn parse_url(raw: &str) -> Result<ParsedUrl> {
    let url = raw.trim();
    ensure!(!url.is_empty(), "Пустой URL");
    ensure!(
        !url.chars().any(|c| c.is_control()),
        "Недопустимые символы в URL"
    );
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("Поддерживаются только схемы http:// и https://");
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => match rest.find('?') {
            Some(idx) => (&rest[..idx], format!("/{}", &rest[idx..])),
            None => (rest, "/".to_string()),
        },
    };
    ensure!(!authority.is_empty(), "Не указан хост в URL");
    ensure!(
        !authority.contains('@'),
        "Учётные данные в URL не поддерживаются"
    );
    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let end = after_bracket
            .find(']')
            .context(crate::i18n::tr("Некорректный IPv6-адрес в URL"))?;
        let host = after_bracket[..end].to_string();
        let rem = &after_bracket[end + 1..];
        let port = if let Some(p) = rem.strip_prefix(':') {
            p.parse::<u16>()
                .context(crate::i18n::tr("Некорректный порт в URL"))?
        } else {
            ensure!(rem.is_empty(), "Некорректный хост в URL");
            default_port
        };
        (host, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .context(crate::i18n::tr("Некорректный порт в URL"))?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), default_port)
    };
    ensure!(!host.is_empty(), "Пустой хост в URL");
    Ok(ParsedUrl {
        https,
        host,
        port,
        path_and_query,
    })
}

fn is_local_or_private(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
            IpAddr::V6(v6) => v6.is_loopback(),
        };
    }
    false
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct Handle(Arc<AtomicUsize>);

impl Handle {
    fn new(raw: *mut c_void) -> Result<Self> {
        if raw.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self(Arc::new(AtomicUsize::new(raw as usize))))
    }

    fn raw(&self) -> *mut c_void {
        self.0.load(Ordering::Acquire) as *mut c_void
    }

    fn close_shared(slot: &AtomicUsize) {
        let h = slot.swap(0, Ordering::AcqRel);
        if h != 0 {
            unsafe {
                WinHttpCloseHandle(h as *mut c_void);
            }
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        Self::close_shared(&self.0);
    }
}

pub struct HttpRequest<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
    pub connect_timeout_ms: i32,
    pub receive_timeout_ms: i32,
}

#[derive(Debug, Clone)]
pub struct HttpMeta {
    pub status: u16,
    pub content_type: String,
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

fn query_status(req: *mut c_void) -> Result<u16> {
    let mut code: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let ok = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&mut code as *mut u32).cast(),
            &mut size,
            std::ptr::null_mut(),
        )
    };
    ensure!(ok != 0, "Не удалось получить HTTP-статус");
    Ok(code as u16)
}

fn query_content_type(req: *mut c_void) -> String {
    let mut buf = vec![0u16; 256];
    let mut bytes = (buf.len() * 2) as u32;
    let ok = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_CONTENT_TYPE,
            null(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return String::new();
    }
    let words = (bytes as usize) / 2;
    String::from_utf16_lossy(&buf[..words.min(buf.len())])
        .trim_end_matches('\0')
        .to_string()
}

/// Выполняет HTTP/HTTPS-запрос с потоковой передачей тела ответа в `on_chunk`.
pub fn send_stream(
    req: &HttpRequest<'_>,
    cancel: Option<&Arc<CancelToken>>,
    mut on_chunk: impl FnMut(&HttpMeta, &[u8]) -> Result<bool>,
) -> Result<HttpMeta> {
    if cancel.is_some_and(|c| c.is_stopped()) {
        bail!("Остановлено пользователем");
    }
    let parsed = parse_url(req.url)?;
    ensure!(
        matches!(
            req.method,
            "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD"
        ),
        "Неподдерживаемый HTTP-метод"
    );

    let agent = to_wide("OnePC-Plus-Agent/1.0");
    let access_type = if is_local_or_private(&parsed.host) {
        WINHTTP_ACCESS_TYPE_NO_PROXY
    } else {
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
    };
    let mut raw_session = unsafe { WinHttpOpen(agent.as_ptr(), access_type, null(), null(), 0) };
    if raw_session.is_null() && access_type == WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY {
        raw_session = unsafe {
            WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                null(),
                null(),
                0,
            )
        };
    }
    let session = Handle::new(raw_session).context(crate::i18n::tr("WinHttpOpen не удался"))?;

    let send_ms = req.connect_timeout_ms.max(5_000);
    unsafe {
        WinHttpSetTimeouts(
            session.raw(),
            req.connect_timeout_ms,
            req.connect_timeout_ms,
            send_ms,
            req.receive_timeout_ms,
        );
    }

    let host_w = to_wide(&parsed.host);
    let connect =
        Handle::new(unsafe { WinHttpConnect(session.raw(), host_w.as_ptr(), parsed.port, 0) })
            .context(crate::i18n::tr("WinHttpConnect не удался"))?;

    let verb_w = to_wide(req.method);
    let path_w = to_wide(&parsed.path_and_query);
    let flags = if parsed.https { WINHTTP_FLAG_SECURE } else { 0 };
    let request = Handle::new(unsafe {
        WinHttpOpenRequest(
            connect.raw(),
            verb_w.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            null(),
            flags,
        )
    })
    .context(crate::i18n::tr("WinHttpOpenRequest не удался"))?;

    let _cancel_guard = cancel.map(|c| {
        let slot = Arc::clone(&request.0);
        c.register(move || Handle::close_shared(&slot))
    });

    for (name, value) in req.headers {
        ensure!(
            !name.is_empty() && !name.contains(['\r', '\n', ':']) && !value.contains(['\r', '\n']),
            "Недопустимый HTTP-заголовок"
        );
        let line = to_wide(&format!("{name}: {value}\r\n"));
        let ok = unsafe {
            WinHttpAddRequestHeaders(
                request.raw(),
                line.as_ptr(),
                (line.len() - 1) as u32,
                WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
            )
        };
        ensure!(ok != 0, "WinHttpAddRequestHeaders не удался");
    }

    let body_len = u32::try_from(req.body.len())
        .context(crate::i18n::tr("Слишком большое тело HTTP-запроса"))?;
    let body_ptr = if req.body.is_empty() {
        null()
    } else {
        req.body.as_ptr().cast()
    };

    let sent =
        unsafe { WinHttpSendRequest(request.raw(), null(), 0, body_ptr, body_len, body_len, 0) };
    if sent == 0 {
        if cancel.is_some_and(|c| c.is_stopped()) {
            bail!("Остановлено пользователем");
        }
        return Err(std::io::Error::last_os_error())
            .context(crate::i18n::tr("Ошибка отправки HTTP-запроса"));
    }

    let recv = unsafe { WinHttpReceiveResponse(request.raw(), std::ptr::null_mut()) };
    if recv == 0 {
        if cancel.is_some_and(|c| c.is_stopped()) {
            bail!("Остановлено пользователем");
        }
        return Err(std::io::Error::last_os_error())
            .context(crate::i18n::tr("Ошибка получения HTTP-ответа"));
    }

    let meta = HttpMeta {
        status: query_status(request.raw())?,
        content_type: query_content_type(request.raw()),
    };

    let mut buf = vec![0u8; 8192];
    loop {
        if cancel.is_some_and(|c| c.is_stopped()) {
            bail!("Остановлено пользователем");
        }
        let mut read: u32 = 0;
        let ok = unsafe {
            WinHttpReadData(
                request.raw(),
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut read,
            )
        };
        if ok == 0 {
            if cancel.is_some_and(|c| c.is_stopped()) {
                bail!("Остановлено пользователем");
            }
            return Err(std::io::Error::last_os_error())
                .context(crate::i18n::tr("Ошибка чтения HTTP-ответа"));
        }
        if read == 0 {
            break;
        }
        if !on_chunk(&meta, &buf[..read as usize])? {
            break;
        }
    }

    Ok(meta)
}

/// Выполняет HTTP/HTTPS-запрос и собирает тело ответа до `max_bytes`.
pub fn send_bytes(
    req: &HttpRequest<'_>,
    cancel: Option<&Arc<CancelToken>>,
    max_bytes: usize,
) -> Result<HttpResponse> {
    let mut body = Vec::new();
    let meta = send_stream(req, cancel, |_meta, chunk| {
        let keep = chunk.len().min(max_bytes.saturating_sub(body.len()));
        body.extend_from_slice(&chunk[..keep]);
        Ok(body.len() < max_bytes)
    })?;
    Ok(HttpResponse {
        status: meta.status,
        content_type: meta.content_type,
        body,
    })
}
