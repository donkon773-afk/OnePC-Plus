//! Local-only HTTP/1.1 + SSE integration API server (`/api/v1`) for OnePC Plus.
//! Strictly binds to `127.0.0.1:0` with DPAPI discovery, constant-time Bearer auth,
//! strict `Host` validation, `Origin` blocking, and Windows PID attribution.

use crate::{
    actions::{LinkActivityNotice, LinkAgentMode, LinkDeploySpec, Reply, Request},
    integration::{
        ACTIVITY_LEASE_TTL_SEC, API_VERSION, ActiveWorkload, DEPLOY_RATE_LIMIT_SEC,
        EVENT_BUFFER_SIZE, JobRecord, MAX_HTTP_CLIENTS, MAX_SSE_CLIENTS, MIN_API_VERSION,
        PROTOCOL_VERSION, START_AGENT_RATE_LIMIT_SEC, random_id, sanitize_label,
    },
    node::{Access, Node, Peer, admin},
    release::{VERSION, newer},
    update_v2::{CHANNEL_STABLE, PRODUCT_LINK, unix_now, validate_channel},
    wire::{Key, code},
};
use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
/// Инструменту записи файла нужно тело с самим файлом. Только после проверки токена.
const MAX_TOOL_BODY_BYTES: usize = 24 * 1024 * 1024;
const SSE_HEARTBEAT_SEC: u64 = 15;

struct CounterGuard<'a>(&'a AtomicUsize);
impl Drop for CounterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartAgentBody {
    #[serde(default)]
    mode: LinkAgentMode,
    #[serde(default = "default_wait_ready")]
    wait_ready_sec: u16,
}
fn default_wait_ready() -> u16 {
    15
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployBody {
    action: String,
    #[serde(default = "default_channel")]
    channel: String,
    #[serde(default)]
    target_version: Option<String>,
    #[serde(default)]
    start_agent_after: bool,
}
fn default_channel() -> String {
    CHANNEL_STABLE.into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivityBody {
    active: bool,
    #[serde(default)]
    engine: String,
    #[serde(default)]
    model_label: String,
    #[serde(default)]
    layers: String,
    #[serde(default = "default_ttl")]
    ttl_sec: u32,
}
fn default_ttl() -> u32 {
    ACTIVITY_LEASE_TTL_SEC
}

/// Starts the `127.0.0.1:0` HTTP/1.1 + SSE server and writes the DPAPI discovery file.
pub fn start_server(node: &Arc<Node>) -> Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    node.integration
        .bound_port
        .store(port as u64, Ordering::Release);
    node.integration
        .write_discovery(&node.profile, &code(&node.id.key()), port)?;
    let _ = node.audit(&crate::i18n::trs(format!(
        "Локальный API интеграции запущен на 127.0.0.1:{port}"
    )));

    let weak = Arc::downgrade(node);
    thread::spawn(move || {
        loop {
            let Some(n) = weak.upgrade() else { break };
            if n.stopped() || n.integration.shutting_down.load(Ordering::Acquire) {
                break;
            }
            match listener.accept() {
                Ok((stream, peer_addr)) => {
                    if !peer_addr.ip().is_loopback() {
                        continue;
                    }
                    let cur = n.integration.active_http.fetch_add(1, Ordering::AcqRel);
                    if cur >= MAX_HTTP_CLIENTS {
                        n.integration.active_http.fetch_sub(1, Ordering::AcqRel);
                        let mut s = stream;
                        let _ = write_error(
                            &mut s,
                            429,
                            "RATE_LIMITED",
                            crate::i18n::tr("Превышен лимит одновременных HTTP-соединений."),
                            true,
                            json!({"retry_after_sec": 1}),
                        );
                        continue;
                    }
                    let node_clone = n.clone();
                    thread::spawn(move || {
                        let node_for_guard = node_clone.clone();
                        let _guard = CounterGuard(&node_for_guard.integration.active_http);
                        handle_connection(node_clone, stream, peer_addr, port);
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    drop(n);
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    drop(n);
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    });
    Ok(port)
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        202 => "Accepted",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        421 => "Misdirected Request",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

fn write_json(
    stream: &mut TcpStream,
    status: u16,
    extra_headers: &[(&str, &str)],
    body_str: &str,
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        status_reason(status),
        body_str.len()
    );
    for (k, v) in extra_headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body_str.as_bytes())?;
    stream.flush()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

fn write_error(
    stream: &mut TcpStream,
    status: u16,
    code_str: &str,
    message: &str,
    retryable: bool,
    details: Value,
) -> std::io::Result<()> {
    let body = json!({
        "error": {
            "code": code_str,
            "message": message,
            "retryable": retryable,
            "details": details,
        },
        "request_id": random_id("req"),
    })
    .to_string();
    write_json(stream, status, &[], &body)
}

enum ReadOutcome {
    Ok(HttpRequest),
    /// Тело больше этого предела.
    TooLarge(usize),
    BadRequest(String),
}

fn authorized(node: &Node, headers: &HashMap<String, String>) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|cand| node.integration.verify_token(cand))
}

fn read_http_request(node: &Node, stream: &mut TcpStream) -> ReadOutcome {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end;
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos;
            break;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return ReadOutcome::BadRequest(crate::i18n::tr("Заголовки превышают 16 КиБ").into());
        }
        match stream.read(&mut tmp) {
            Ok(0) => return ReadOutcome::BadRequest(crate::i18n::tr("Пустой запрос").into()),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) => {
                return ReadOutcome::BadRequest(crate::i18n::trs(format!("Ошибка чтения: {e}")));
            }
        }
    }

    let head_str = match std::str::from_utf8(&buf[..header_end]) {
        Ok(s) => s,
        Err(_) => {
            return ReadOutcome::BadRequest(
                crate::i18n::tr("Некорректная кодировка заголовков").into(),
            );
        }
    };
    let mut lines = head_str.split("\r\n");
    let Some(req_line) = lines.next() else {
        return ReadOutcome::BadRequest(crate::i18n::tr("Отсутствует строка запроса").into());
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(target), Some(proto)) = (parts.next(), parts.next(), parts.next())
    else {
        return ReadOutcome::BadRequest(crate::i18n::tr("Некорректная строка запроса").into());
    };
    if !proto.starts_with("HTTP/1.") || parts.next().is_some() {
        return ReadOutcome::BadRequest(crate::i18n::tr("Поддерживается только HTTP/1.1").into());
    }

    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            return ReadOutcome::BadRequest(crate::i18n::tr("Некорректный HTTP-заголовок").into());
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().to_owned();
        headers.insert(key, val);
    }

    let content_len: usize = match headers.get("content-length") {
        None => 0,
        Some(v) => match v.parse::<usize>() {
            Ok(n) => n,
            Err(_) => {
                return ReadOutcome::BadRequest(
                    crate::i18n::tr("Некорректный Content-Length").into(),
                );
            }
        },
    };
    let limit = if target == "/api/v1/agent/tools/call" && authorized(node, &headers) {
        MAX_TOOL_BODY_BYTES
    } else {
        MAX_BODY_BYTES
    };
    if content_len > limit {
        return ReadOutcome::TooLarge(limit);
    }

    let mut body = buf[header_end + 4..].to_vec();
    if body.len() > limit {
        return ReadOutcome::TooLarge(limit);
    }
    while body.len() < content_len {
        let need = (content_len - body.len()).min(tmp.len());
        match stream.read(&mut tmp[..need]) {
            Ok(0) => {
                return ReadOutcome::BadRequest(crate::i18n::tr("Неполное тело запроса").into());
            }
            Ok(n) => body.extend_from_slice(&tmp[..n]),
            Err(e) => {
                return ReadOutcome::BadRequest(crate::i18n::trs(format!(
                    "Ошибка чтения тела: {e}"
                )));
            }
        }
    }
    body.truncate(content_len);

    let (path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q),
        None => (target.to_owned(), ""),
    };
    let mut query = Vec::new();
    if !raw_query.is_empty() {
        for pair in raw_query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            query.push((k.to_owned(), v.to_owned()));
        }
    }

    ReadOutcome::Ok(HttpRequest {
        method: method.to_owned(),
        path,
        query,
        headers,
        body,
    })
}

fn validate_client_header(headers: &HashMap<String, String>) -> String {
    let Some(val) = headers.get("x-onepc-client") else {
        return "unknown".into();
    };
    if !val.is_empty()
        && val.len() <= 64
        && val
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
    {
        val.clone()
    } else {
        "invalid".into()
    }
}

fn validate_idempotency_key(headers: &HashMap<String, String>) -> Option<String> {
    let val = headers.get("idempotency-key")?;
    if !val.is_empty() && val.len() <= 64 && val.bytes().all(|b| b.is_ascii_graphic()) {
        Some(val.clone())
    } else {
        None
    }
}

fn handle_connection(node: Arc<Node>, mut stream: TcpStream, peer_addr: SocketAddr, port: u16) {
    if node.stopped() || node.integration.shutting_down.load(Ordering::Acquire) {
        let _ = write_error(
            &mut stream,
            503,
            "NODE_SHUTTING_DOWN",
            crate::i18n::tr("Локальный узел OnePC Plus останавливается или перезапускается."),
            true,
            json!({}),
        );
        return;
    }

    let req = match read_http_request(&node, &mut stream) {
        ReadOutcome::Ok(r) => r,
        ReadOutcome::TooLarge(limit) => {
            let _ = write_error(
                &mut stream,
                413,
                "PAYLOAD_TOO_LARGE",
                &crate::i18n::trs(format!("Тело запроса превышает {} КиБ.", limit / 1024)),
                false,
                json!({"max_bytes": limit}),
            );
            return;
        }
        ReadOutcome::BadRequest(msg) => {
            let _ = write_error(&mut stream, 400, "BAD_REQUEST", &msg, false, json!({}));
            return;
        }
    };

    // 1. Block any browser Origin header immediately (no CORS ever).
    if req.headers.contains_key("origin") {
        let _ = write_error(
            &mut stream,
            403,
            "BROWSER_ORIGIN_FORBIDDEN",
            crate::i18n::tr("Доступ из браузера (заголовок Origin) запрещён."),
            false,
            json!({}),
        );
        return;
    }

    // 2. Strict Host check to block DNS rebinding.
    let expected_host = format!("127.0.0.1:{port}");
    match req.headers.get("host") {
        Some(h) if h == &expected_host => {}
        _ => {
            let _ = write_error(
                &mut stream,
                421,
                "MISDIRECTED_REQUEST",
                crate::i18n::tr("Заголовок Host должен строго совпадать с 127.0.0.1:<port>."),
                false,
                json!({}),
            );
            return;
        }
    }

    // 3. Reject tokens in URL query parameters (log without secret value).
    if req.query.iter().any(|(k, _)| {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "token" | "access_token" | "bearer"
        )
    }) {
        let _ = node.audit(&crate::i18n::trs(format!(
            "API отклонено: попытка передать токен в URL ({})",
            req.path
        )));
        let _ = write_error(
            &mut stream,
            400,
            "BAD_REQUEST",
            crate::i18n::tr(
                "Передача токена в URL запрещена. Используйте заголовок Authorization: Bearer.",
            ),
            false,
            json!({}),
        );
        return;
    }

    // 4. Mandatory constant-time Bearer token verification on ALL routes.
    if !authorized(&node, &req.headers) {
        let _ = write_error(
            &mut stream,
            401,
            "UNAUTHORIZED",
            crate::i18n::tr("Отсутствует или неверный заголовок Authorization: Bearer."),
            true,
            json!({}),
        );
        return;
    }

    let client_hdr = validate_client_header(&req.headers);

    // 5. Audit & Windows PID attribution on all mutating POST requests.
    if req.method == "POST" {
        let (pid, exe) = resolve_local_client_process(peer_addr.port(), port);
        let _ = node.audit(&format!(
            "API POST {} · client={client_hdr} pid={} exe={exe}",
            req.path,
            pid.map_or_else(|| "?".into(), |p| p.to_string())
        ));
    }

    // 6. Route dispatch.
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/v1/info") => handle_info(&node, &mut stream),
        ("GET", "/api/v1/devices") => handle_devices(&node, &req, &mut stream),
        ("GET", "/api/v1/events") => handle_events(node, req, stream),
        _ => dispatch_dynamic(node, req, &client_hdr, &mut stream),
    }
}

fn handle_info(node: &Node, stream: &mut TcpStream) {
    let profile_name = node
        .profile
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("default");
    let body = json!({
        "api_version": API_VERSION,
        "min_api_version": MIN_API_VERSION,
        "session_id": node.integration.session_id,
        "onepc_version": VERSION,
        "protocol_version": PROTOCOL_VERSION,
        "profile": profile_name,
        "self_device_id": code(&node.id.key()),
        "self_name": node.name,
        "is_admin": admin() || cfg!(test),
        "seq": node.integration.current_seq(),
        "capabilities": [
            "devices.v1",
            "devices.state.v1",
            "node.speed_profile.v1",
            "gpu.full_vram.v1",
            "events.sse.v1",
            "link.start_agent.v1",
            "link.deploy.v1",
            "link.activity.v1"
        ],
        "limits": {
            "max_sse_clients": MAX_SSE_CLIENTS,
            "event_buffer_size": EVENT_BUFFER_SIZE,
            "activity_lease_ttl_sec": ACTIVITY_LEASE_TTL_SEC,
        }
    })
    .to_string();
    let _ = write_json(stream, 200, &[], &body);
}

fn query_bool(req: &HttpRequest, name: &str, default: bool) -> bool {
    req.query
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| match v.as_str() {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => default,
        })
        .unwrap_or(default)
}

fn handle_devices(node: &Node, req: &HttpRequest, stream: &mut TcpStream) {
    let include_self = query_bool(req, "include_self", true);
    let only_link_allowed = query_bool(req, "only_link_allowed", false);
    let seq = node.integration.current_seq();
    let etag = format!("\"seq-{seq}\"");
    if let Some(inm) = req.headers.get("if-none-match")
        && inm.trim() == etag
    {
        let resp = format!(
            "HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
        return;
    }
    let devices = node.list_trusted_devices_json(include_self, only_link_allowed);
    let body = json!({
        "seq": seq,
        "generated_at_unix": unix_now(),
        "devices": devices,
    })
    .to_string();
    let _ = write_json(stream, 200, &[("ETag", &etag)], &body);
}

fn handle_events(node: Arc<Node>, req: HttpRequest, mut stream: TcpStream) {
    let cur = node.integration.active_sse.fetch_add(1, Ordering::AcqRel);
    if cur >= MAX_SSE_CLIENTS {
        node.integration.active_sse.fetch_sub(1, Ordering::AcqRel);
        let _ = write_error(
            &mut stream,
            429,
            "RATE_LIMITED",
            crate::i18n::tr("Исчерпан лимит одновременных SSE-подключений (8)."),
            true,
            json!({"retry_after_sec": 5}),
        );
        return;
    }
    let _sse_guard = CounterGuard(&node.integration.active_sse);

    let metrics_interval_ms: u64 = req
        .query
        .iter()
        .find(|(k, _)| k == "metrics_interval_ms")
        .and_then(|(_, v)| v.parse::<u64>().ok())
        .unwrap_or(3000)
        .clamp(1000, 30_000);

    // Subscribe BEFORE taking replay/snapshot so no event between snapshot and loop is lost.
    let rx = node.integration.subscribe();
    let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nX-Accel-Buffering: no\r\nConnection: close\r\n\r\n";
    if stream.write_all(header.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut sent_seq = 0u64;
    let replayed = req
        .headers
        .get("last-event-id")
        .and_then(|id| node.integration.replay_since(id));
    if let Some(missed) = replayed {
        for ev in missed {
            if write_sse_event(
                &mut stream,
                &node.integration.session_id,
                ev.seq,
                &ev.event_type,
                &ev.data_json,
            )
            .is_err()
            {
                return;
            }
            sent_seq = sent_seq.max(ev.seq);
        }
    } else {
        let seq = node.integration.current_seq();
        let devices = node.list_trusted_devices_json(true, false);
        let snap = json!({
            "seq": seq,
            "devices": devices,
        })
        .to_string();
        if write_sse_event(
            &mut stream,
            &node.integration.session_id,
            seq,
            "snapshot",
            &snap,
        )
        .is_err()
        {
            return;
        }
        sent_seq = seq;
    }

    let mut last_heartbeat = Instant::now();
    let mut last_metrics_sent = Instant::now() - Duration::from_millis(metrics_interval_ms);
    loop {
        if node.stopped() || node.integration.shutting_down.load(Ordering::Acquire) {
            break;
        }
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(ev) => {
                if ev.seq <= sent_seq {
                    continue;
                }
                if ev.is_metrics_only
                    && last_metrics_sent.elapsed() < Duration::from_millis(metrics_interval_ms)
                {
                    continue;
                }
                if ev.is_metrics_only {
                    last_metrics_sent = Instant::now();
                }
                if write_sse_event(
                    &mut stream,
                    &node.integration.session_id,
                    ev.seq,
                    &ev.event_type,
                    &ev.data_json,
                )
                .is_err()
                {
                    break;
                }
                sent_seq = ev.seq;
                last_heartbeat = Instant::now();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if last_heartbeat.elapsed() >= Duration::from_secs(SSE_HEARTBEAT_SEC) {
                    let hb = format!(": heartbeat {}\n\n", unix_now());
                    if stream.write_all(hb.as_bytes()).is_err() || stream.flush().is_err() {
                        break;
                    }
                    last_heartbeat = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn write_sse_event(
    stream: &mut TcpStream,
    session_id: &str,
    seq: u64,
    event_type: &str,
    data_json: &str,
) -> std::io::Result<()> {
    let frame = format!("id: {session_id}:{seq}\nevent: {event_type}\ndata: {data_json}\n\n");
    stream.write_all(frame.as_bytes())?;
    stream.flush()
}

fn dispatch_dynamic(node: Arc<Node>, req: HttpRequest, client_hdr: &str, stream: &mut TcpStream) {
    let segs: Vec<&str> = req
        .path
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    match segs.as_slice() {
        ["api", "v1", "agent", "tools", "call"] => {
            if req.method != "POST" {
                let _ = write_error(
                    stream,
                    405,
                    "METHOD_NOT_ALLOWED",
                    crate::i18n::tr("Недопустимый HTTP-метод."),
                    false,
                    json!({}),
                );
                return;
            }
            let (status, body) = crate::agent::mcp::api_call(&node, &req.body, client_hdr);
            let _ = write_json(stream, status, &[], &body.to_string());
        }
        ["api", "v1", "cluster", rest @ ..] => {
            let (status, body) = cluster_route(&node, &req, rest, client_hdr);
            let _ = write_json(stream, status, &[], &body.to_string());
        }
        ["api", "v1", "devices", dev_id] => match req.method.as_str() {
            "GET" => handle_get_device(&node, dev_id, stream),
            "PATCH" | "PUT" => {
                let _ = write_error(
                    stream,
                    403,
                    "LINK_PERMISSION_UI_ONLY",
                    crate::i18n::tr(
                        "Изменение разрешения BlackFox Link возможно только человеком в интерфейсе OnePC Plus.",
                    ),
                    false,
                    json!({"device_id": dev_id}),
                );
            }
            _ => {
                let _ = write_error(
                    stream,
                    405,
                    "METHOD_NOT_ALLOWED",
                    crate::i18n::tr("Недопустимый HTTP-метод."),
                    false,
                    json!({}),
                );
            }
        },
        ["api", "v1", "devices", dev_id, "link"] => {
            if matches!(req.method.as_str(), "PATCH" | "PUT" | "POST") {
                let _ = write_error(
                    stream,
                    403,
                    "LINK_PERMISSION_UI_ONLY",
                    crate::i18n::tr(
                        "Изменение разрешения BlackFox Link возможно только человеком в интерфейсе OnePC Plus.",
                    ),
                    false,
                    json!({"device_id": dev_id}),
                );
            } else {
                let _ = write_error(
                    stream,
                    405,
                    "METHOD_NOT_ALLOWED",
                    crate::i18n::tr("Недопустимый HTTP-метод."),
                    false,
                    json!({}),
                );
            }
        }
        ["api", "v1", "devices", dev_id, "link", "start-agent"] => {
            if req.method == "POST" {
                handle_start_agent(node, dev_id, &req, stream);
            } else {
                let _ = write_error(
                    stream,
                    405,
                    "METHOD_NOT_ALLOWED",
                    crate::i18n::tr("Требуется метод POST."),
                    false,
                    json!({}),
                );
            }
        }
        ["api", "v1", "devices", dev_id, "link", "deploy"] => {
            if req.method == "POST" {
                handle_deploy(node, dev_id, &req, stream);
            } else {
                let _ = write_error(
                    stream,
                    405,
                    "METHOD_NOT_ALLOWED",
                    crate::i18n::tr("Требуется метод POST."),
                    false,
                    json!({}),
                );
            }
        }
        ["api", "v1", "devices", dev_id, "link", "activity"] => {
            if req.method == "POST" {
                handle_activity(&node, dev_id, &req, client_hdr, stream);
            } else {
                let _ = write_error(
                    stream,
                    405,
                    "METHOD_NOT_ALLOWED",
                    crate::i18n::tr("Требуется метод POST."),
                    false,
                    json!({}),
                );
            }
        }
        ["api", "v1", "jobs", job_id] => {
            if req.method == "GET" {
                handle_get_job(&node, job_id, stream);
            } else {
                let _ = write_error(
                    stream,
                    405,
                    "METHOD_NOT_ALLOWED",
                    crate::i18n::tr("Требуется метод GET."),
                    false,
                    json!({}),
                );
            }
        }
        ["api", "v1", "jobs", job_id, "cancel"] => {
            if req.method == "POST" {
                handle_cancel_job(&node, job_id, stream);
            } else {
                let _ = write_error(
                    stream,
                    405,
                    "METHOD_NOT_ALLOWED",
                    crate::i18n::tr("Требуется метод POST."),
                    false,
                    json!({}),
                );
            }
        }
        _ => {
            let _ = write_error(
                stream,
                404,
                "NOT_FOUND",
                crate::i18n::tr("Маршрут не найден."),
                false,
                json!({"path": req.path}),
            );
        }
    }
}

/// Кластер для приложений этого ПК. Менять что-либо можно только при включённом доступе
/// приложений, а запуск задания каждый раз подтверждает владелец.
fn cluster_route(node: &Arc<Node>, req: &HttpRequest, rest: &[&str], client: &str) -> (u16, Value) {
    let error = |status: u16, code: &str, text: String| {
        (
            status,
            json!({"error": {"code": code, "message": text, "retryable": false}}),
        )
    };
    let find = |id: &str| id.parse().ok().and_then(|id| node.cluster.job(id));
    let missing = || {
        error(
            404,
            "JOB_NOT_FOUND",
            crate::i18n::tr("Задание не найдено").into(),
        )
    };
    if req.method == "POST" && !node.agent_mcp_enabled() {
        return error(
            403,
            "MCP_DISABLED",
            crate::i18n::tr(
                "Доступ приложений нейросетей (MCP) выключен в OnePC Plus: вкладка «Нейросети».",
            )
            .into(),
        );
    }
    match (req.method.as_str(), rest) {
        ("GET", []) => (200, crate::cluster::status(node)),
        ("GET", ["jobs", id]) => {
            find(id).map_or_else(missing, |j| (200, crate::cluster::job_json(&j)))
        }
        ("POST", ["jobs"]) => {
            let spec = std::str::from_utf8(&req.body)
                .map_err(anyhow::Error::from)
                .and_then(crate::cluster::Spec::parse);
            let who = if client.is_empty() {
                crate::i18n::tr("Приложение")
            } else {
                client
            };
            match spec {
                Err(e) => error(400, "BAD_REQUEST", crate::i18n::trs(format!("{e:#}"))),
                Ok(s) => match crate::cluster::submit_asked(node, who, &s) {
                    Ok(j) => (202, crate::cluster::job_json(&j)),
                    Err(e) => error(409, "NOT_STARTED", crate::i18n::trs(format!("{e:#}"))),
                },
            }
        }
        ("POST", ["jobs", id, "cancel"]) => find(id).map_or_else(missing, |j| {
            j.cancel();
            (200, json!({"id": j.id, "cancelled": true}))
        }),
        ("GET" | "POST", _) => error(
            404,
            "NOT_FOUND",
            crate::i18n::tr("Маршрут не найден.").into(),
        ),
        _ => error(
            405,
            "METHOD_NOT_ALLOWED",
            crate::i18n::tr("Недопустимый HTTP-метод.").into(),
        ),
    }
}

fn handle_get_device(node: &Node, dev_id: &str, stream: &mut TcpStream) {
    let Some((is_self, key, _, _)) = node.lookup_trusted_peer(dev_id) else {
        let _ = write_error(
            stream,
            404,
            "DEVICE_NOT_FOUND",
            crate::i18n::tr("Устройство не найдено среди доверенных."),
            false,
            json!({"device_id": dev_id}),
        );
        return;
    };
    let dev = if is_self {
        node.build_self_device_json()
    } else {
        match node.build_peer_device_json(key) {
            Some(v) => v,
            None => {
                let _ = write_error(
                    stream,
                    404,
                    "DEVICE_NOT_FOUND",
                    crate::i18n::tr("Устройство не найдено среди доверенных."),
                    false,
                    json!({"device_id": dev_id}),
                );
                return;
            }
        }
    };
    let _ = write_json(stream, 200, &[], &dev.to_string());
}

fn ensure_device_ready_for_link(
    node: &Node,
    dev_id: &str,
    stream: &mut TcpStream,
) -> Option<(bool, Key, Option<Peer>, Value)> {
    let Some((is_self, key, peer_opt, out_access)) = node.lookup_trusted_peer(dev_id) else {
        let _ = write_error(
            stream,
            404,
            "DEVICE_NOT_FOUND",
            crate::i18n::tr("Устройство не найдено среди доверенных."),
            false,
            json!({"device_id": dev_id}),
        );
        return None;
    };
    if !is_self && let Some(p) = peer_opt {
        let _ = node.refresh_peer_link_state(p);
    }
    let dev = if is_self {
        node.build_self_device_json()
    } else {
        match node.build_peer_device_json(key) {
            Some(v) => v,
            None => {
                let _ = write_error(
                    stream,
                    404,
                    "DEVICE_NOT_FOUND",
                    crate::i18n::tr("Устройство не найдено среди доверенных."),
                    false,
                    json!({"device_id": dev_id}),
                );
                return None;
            }
        }
    };
    if dev["online"].as_bool() != Some(true) {
        let _ = write_error(
            stream,
            409,
            "DEVICE_OFFLINE",
            crate::i18n::tr("Доверенное устройство сейчас не в сети."),
            true,
            json!({"device_id": dev_id}),
        );
        return None;
    }
    let allowed = dev["link"]["allowed"].as_bool() == Some(true);
    if !allowed {
        let _ = write_error(
            stream,
            403,
            "LINK_NOT_ALLOWED",
            crate::i18n::tr(
                "Использование устройства для BlackFox Link выключено пользователем в интерфейсе OnePC Plus.",
            ),
            false,
            json!({
                "device_id": dev_id,
                "allowed_local": dev["link"]["allowed_local"],
                "allowed_remote": dev["link"]["allowed_remote"],
            }),
        );
        return None;
    }
    if !is_self {
        let has_full = matches!(out_access, Some(Access::Full | Access::Control));
        let remote_admin = dev["trust"]["remote_is_admin"].as_bool() == Some(true);
        if !has_full || !remote_admin {
            let _ = write_error(
                stream,
                403,
                "INSUFFICIENT_ACCESS",
                crate::i18n::tr(
                    "Для управления BlackFox Link нужен полный доступ и запуск принимающего OnePC от администратора.",
                ),
                false,
                json!({
                    "device_id": dev_id,
                    "access_outgoing": dev["trust"]["access_outgoing"],
                    "remote_is_admin": dev["trust"]["remote_is_admin"],
                }),
            );
            return None;
        }
    }
    Some((is_self, key, peer_opt, dev))
}

fn handle_start_agent(node: Arc<Node>, dev_id: &str, req: &HttpRequest, stream: &mut TcpStream) {
    let idem = validate_idempotency_key(&req.headers);
    if let Some(ref k) = idem
        && let Some(cached) = node
            .integration
            .check_idempotency(&format!("start:{dev_id}:{k}"))
    {
        let _ = write_json(stream, cached.status, &[], &cached.body);
        return;
    }

    let body: StartAgentBody = if req.body.is_empty() {
        StartAgentBody {
            mode: LinkAgentMode::Agent,
            wait_ready_sec: 15,
        }
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(b) => b,
            Err(e) => {
                let _ = write_error(
                    stream,
                    400,
                    "BAD_REQUEST",
                    &crate::i18n::trs(format!("Некорректный JSON запроса start-agent: {e}")),
                    false,
                    json!({}),
                );
                return;
            }
        }
    };
    if !(5..=30).contains(&body.wait_ready_sec) {
        let _ = write_error(
            stream,
            400,
            "BAD_REQUEST",
            crate::i18n::tr("Параметр wait_ready_sec должен быть в диапазоне 5..=30."),
            false,
            json!({}),
        );
        return;
    }

    let Some((is_self, key, peer_opt, dev)) = ensure_device_ready_for_link(&node, dev_id, stream)
    else {
        return;
    };

    if dev["link"]["installed"].as_bool() != Some(true) {
        let _ = write_error(
            stream,
            409,
            "LINK_NOT_INSTALLED",
            crate::i18n::tr(
                "BlackFox Link не установлен на этом устройстве. Вызовите POST /link/deploy.",
            ),
            false,
            json!({"device_id": dev_id}),
        );
        return;
    }

    // Idempotent 200 OK if already running.
    let already_running = match body.mode {
        LinkAgentMode::Agent => dev["link"]["agent_running"].as_bool() == Some(true),
        LinkAgentMode::BfmoeWorker => dev["link"]["bfmoe_worker_running"].as_bool() == Some(true),
    };
    if already_running {
        let resp = json!({
            "status": "already_running",
            "device_id": dev_id,
            "mode": body.mode,
            "agent_port": dev["link"]["agent_port"],
            "link_version": dev["versions"]["link"],
        })
        .to_string();
        if let Some(k) = idem {
            node.integration
                .store_idempotency(format!("start:{dev_id}:{k}"), 200, resp.clone());
        }
        let _ = write_json(stream, 200, &[], &resp);
        return;
    }

    if let Some(active_id) = node.integration.active_job_for(key) {
        let _ = write_error(
            stream,
            409,
            "JOB_IN_PROGRESS",
            crate::i18n::tr("Для этого устройства уже выполняется операция BlackFox Link."),
            true,
            json!({"active_job_id": active_id}),
        );
        return;
    }
    if let Some(retry_after) =
        node.integration
            .check_rate_limit(key, "start-agent", START_AGENT_RATE_LIMIT_SEC)
    {
        let _ = write_error(
            stream,
            429,
            "RATE_LIMITED",
            crate::i18n::tr("Слишком частые запросы start-agent для этого устройства."),
            true,
            json!({"retry_after_sec": retry_after}),
        );
        return;
    }

    let job_id = random_id("job");
    let now = unix_now();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let job = JobRecord {
        job_id: job_id.clone(),
        device_id: dev_id.to_owned(),
        kind: "link_start_agent".into(),
        action: None,
        state: "queued".into(),
        progress_percent: 0,
        message: crate::i18n::tr("Запуск агента BlackFox Link поставлен в очередь").into(),
        started_at_unix: now,
        updated_at_unix: now,
        result: None,
        error: None,
        device_key: key,
        cancel: cancel_flag.clone(),
    };
    node.integration.insert_job(job);

    let accepted = json!({
        "status": "accepted",
        "job_id": job_id,
        "device_id": dev_id,
        "kind": "link_start_agent",
        "state": "queued",
        "poll_url": format!("/api/v1/jobs/{job_id}"),
    })
    .to_string();
    if let Some(k) = idem {
        node.integration
            .store_idempotency(format!("start:{dev_id}:{k}"), 202, accepted.clone());
    }
    let _ = write_json(stream, 202, &[], &accepted);

    let mode = body.mode;
    let wait_ready = body.wait_ready_sec;
    let node_bg = node.clone();
    let dev_id_owned = dev_id.to_owned();
    thread::spawn(move || {
        node_bg.integration.update_job(
            &job_id,
            "starting",
            25,
            crate::i18n::tr("Запуск агента BlackFox Link").into(),
            None,
            None,
        );
        if cancel_flag.load(Ordering::Acquire) {
            return;
        }
        node_bg.integration.update_job(
            &job_id,
            "waiting_ready",
            60,
            crate::i18n::tr("Ожидание готовности агента BlackFox Link").into(),
            None,
            None,
        );
        let outcome: Result<(u16, String)> = if is_self {
            node_bg
                .start_local_link_agent(mode, wait_ready)
                .map(|(_, port, ver)| (port, ver))
        } else if let Some(peer) = peer_opt {
            match node_bg.call(peer, Request::LinkStartAgent(mode, wait_ready), "") {
                Ok(Reply::Ok(text)) => {
                    let parts: Vec<&str> = text.splitn(3, ':').collect();
                    let port = parts
                        .get(1)
                        .and_then(|s| s.parse::<u16>().ok())
                        .unwrap_or(50060);
                    let ver = parts.get(2).copied().unwrap_or_default().to_owned();
                    let _ = node_bg.refresh_peer_link_state(peer);
                    Ok((port, ver))
                }
                Ok(Reply::Error(e)) => Err(anyhow::anyhow!("{e}")),
                Ok(_) => Err(anyhow::anyhow!(
                    "REMOTE_PROTOCOL_ERROR: неожиданный ответ RPC"
                )),
                Err(e) => Err(e),
            }
        } else {
            Err(anyhow::anyhow!("DEVICE_OFFLINE"))
        };
        if cancel_flag.load(Ordering::Acquire) {
            return;
        }
        match outcome {
            Ok((port, ver)) => {
                node_bg.integration.update_job(
                    &job_id,
                    "succeeded",
                    100,
                    crate::i18n::tr("Агент BlackFox Link запущен").into(),
                    Some(json!({
                        "agent_running": true,
                        "agent_port": port,
                        "link_version": ver,
                    })),
                    None,
                );
                if !is_self && let Some(dev_json) = node_bg.build_peer_device_json(key) {
                    node_bg.integration.emit(
                        "device_updated",
                        json!({
                            "device_id": dev_id_owned,
                            "changed_fields": ["link.agent_running"],
                            "device": dev_json,
                        }),
                        false,
                    );
                }
            }
            Err(e) => {
                let msg = e.to_string();
                let code_str = map_error_code(&msg, "AGENT_START_TIMEOUT");
                let state = if code_str == "USER_REJECTED" {
                    "rejected_by_user"
                } else {
                    "failed"
                };
                node_bg.integration.update_job(
                    &job_id,
                    state,
                    100,
                    msg.clone(),
                    None,
                    Some(json!({"code": code_str, "message": msg})),
                );
            }
        }
    });
}

fn map_error_code(msg: &str, default_code: &str) -> &'static str {
    if msg.contains("USER_REJECTED") || crate::i18n::contains_any(msg, "Отклонено владельцем")
    {
        "USER_REJECTED"
    } else if msg.contains("LINK_NOT_ALLOWED") {
        "LINK_NOT_ALLOWED"
    } else if msg.contains("LINK_NOT_INSTALLED") {
        "LINK_NOT_INSTALLED"
    } else if msg.contains("ALREADY_INSTALLED") {
        "ALREADY_INSTALLED"
    } else if msg.contains("PACKAGE_UNAVAILABLE") {
        "PACKAGE_UNAVAILABLE"
    } else if msg.contains("UPDATE_VERIFICATION_FAILED")
        || msg.contains("manifest_expired")
        || crate::i18n::contains_any(msg, "подпис")
        || crate::i18n::contains_any(msg, "откат")
        || msg.contains("SHA-256")
    {
        "UPDATE_VERIFICATION_FAILED"
    } else if msg.contains("AGENT_START_TIMEOUT") {
        "AGENT_START_TIMEOUT"
    } else if msg.contains("INSUFFICIENT_ACCESS") || crate::i18n::contains_any(msg, "администратора")
    {
        "INSUFFICIENT_ACCESS"
    } else {
        match default_code {
            "AGENT_START_TIMEOUT" => "AGENT_START_TIMEOUT",
            _ => "REMOTE_PROTOCOL_ERROR",
        }
    }
}

fn handle_deploy(node: Arc<Node>, dev_id: &str, req: &HttpRequest, stream: &mut TcpStream) {
    let idem = validate_idempotency_key(&req.headers);
    if let Some(ref k) = idem
        && let Some(cached) = node
            .integration
            .check_idempotency(&format!("deploy:{dev_id}:{k}"))
    {
        let _ = write_json(stream, cached.status, &[], &cached.body);
        return;
    }

    let body: DeployBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => {
            let _ = write_error(
                stream,
                400,
                "BAD_REQUEST",
                &crate::i18n::trs(format!("Некорректный JSON запроса deploy: {e}")),
                false,
                json!({}),
            );
            return;
        }
    };
    if !matches!(body.action.as_str(), "install" | "update" | "ensure")
        || validate_channel(&body.channel).is_err()
    {
        let _ = write_error(
            stream,
            400,
            "BAD_REQUEST",
            crate::i18n::tr(
                "Недопустимое значение action (install|update|ensure) или channel (stable|beta).",
            ),
            false,
            json!({}),
        );
        return;
    }

    let Some((is_self, key, peer_opt, dev)) = ensure_device_ready_for_link(&node, dev_id, stream)
    else {
        return;
    };

    let installed = dev["link"]["installed"].as_bool() == Some(true);
    let installed_ver = dev["versions"]["link"].as_str().map(str::to_owned);
    if body.action == "install" && installed {
        let _ = write_error(
            stream,
            409,
            "ALREADY_INSTALLED",
            crate::i18n::tr("BlackFox Link уже установлен на этом устройстве."),
            false,
            json!({"installed_version": installed_ver}),
        );
        return;
    }
    if body.action == "update" && !installed {
        let _ = write_error(
            stream,
            409,
            "LINK_NOT_INSTALLED",
            crate::i18n::tr("BlackFox Link не установлен на этом устройстве."),
            false,
            json!({"device_id": dev_id}),
        );
        return;
    }

    // Check if local cache has a signed package (and if already up to date).
    let cached_manifest = node
        .updates
        .cache
        .lock()
        .unwrap()
        .get_manifest(PRODUCT_LINK, &body.channel)
        .ok()
        .flatten();
    if let Some(ref m) = cached_manifest {
        if let Some(ref iv) = installed_ver
            && body.target_version.as_deref().is_none_or(|tv| tv == iv)
            && !newer(&m.signed.version, iv).unwrap_or(false)
        {
            let resp = json!({
                "status": "up_to_date",
                "device_id": dev_id,
                "installed_version": iv,
            })
            .to_string();
            let _ = write_json(stream, 200, &[], &resp);
            return;
        }
    } else if is_self && node.known().0.is_empty() && node.known().1.is_empty() {
        let _ = write_error(
            stream,
            409,
            "PACKAGE_UNAVAILABLE",
            crate::i18n::tr(
                "Подписанный пакет blackfox-link не найден в локальном кэше или у доверенных узлов.",
            ),
            true,
            json!({"channel": body.channel}),
        );
        return;
    }

    if let Some(active_id) = node.integration.active_job_for(key) {
        let _ = write_error(
            stream,
            409,
            "JOB_IN_PROGRESS",
            crate::i18n::tr("Для этого устройства уже выполняется операция BlackFox Link."),
            true,
            json!({"active_job_id": active_id}),
        );
        return;
    }
    if let Some(retry_after) =
        node.integration
            .check_rate_limit(key, "deploy", DEPLOY_RATE_LIMIT_SEC)
    {
        let _ = write_error(
            stream,
            429,
            "RATE_LIMITED",
            crate::i18n::tr("Слишком частые запросы deploy для этого устройства."),
            true,
            json!({"retry_after_sec": retry_after}),
        );
        return;
    }

    let job_id = random_id("job");
    let now = unix_now();
    let initial_state = if !installed {
        "awaiting_user_approval"
    } else {
        "queued"
    };
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let job = JobRecord {
        job_id: job_id.clone(),
        device_id: dev_id.to_owned(),
        kind: "link_deploy".into(),
        action: Some(body.action.clone()),
        state: initial_state.into(),
        progress_percent: 0,
        message: if !installed {
            crate::i18n::tr("Ожидание подтверждения установки BlackFox Link пользователем").into()
        } else {
            crate::i18n::tr("Подготовка обновления BlackFox Link").into()
        },
        started_at_unix: now,
        updated_at_unix: now,
        result: None,
        error: None,
        device_key: key,
        cancel: cancel_flag.clone(),
    };
    node.integration.insert_job(job);

    let accepted = json!({
        "status": "accepted",
        "job_id": job_id,
        "device_id": dev_id,
        "kind": "link_deploy",
        "action": body.action,
        "state": initial_state,
        "poll_url": format!("/api/v1/jobs/{job_id}"),
    })
    .to_string();
    if let Some(k) = idem {
        node.integration
            .store_idempotency(format!("deploy:{dev_id}:{k}"), 202, accepted.clone());
    }
    let _ = write_json(stream, 202, &[], &accepted);

    let spec = LinkDeploySpec {
        action: body.action,
        channel: body.channel,
        target_version: body.target_version,
        start_agent_after: body.start_agent_after,
        source_port: node.id.addr.port(),
    };
    let node_bg = node.clone();
    let dev_id_owned = dev_id.to_owned();
    thread::spawn(move || {
        if cancel_flag.load(Ordering::Acquire) {
            return;
        }
        node_bg.integration.update_job(
            &job_id,
            if !installed {
                "awaiting_user_approval"
            } else {
                "transferring"
            },
            20,
            if !installed {
                crate::i18n::tr("Запрос подтверждения установки на целевом устройстве").into()
            } else {
                crate::i18n::tr("Передача подписанного пакета blackfox-link").into()
            },
            None,
            None,
        );
        let outcome: Result<(String, bool, u16)> = if is_self {
            let prompt = (!installed).then(|| (node_bg.id.key(), "127.0.0.1 (API)".into()));
            node_bg.deploy_local_link(&spec, None, prompt)
        } else if let Some(peer) = peer_opt {
            match node_bg.call(peer, Request::LinkDeploy(spec), "") {
                Ok(Reply::Ok(text)) => {
                    let parts: Vec<&str> = text.splitn(4, ':').collect();
                    let ver = parts.get(1).copied().unwrap_or_default().to_owned();
                    let running = parts.get(2).is_some_and(|s| *s == "true");
                    let port = parts
                        .get(3)
                        .and_then(|s| s.parse::<u16>().ok())
                        .unwrap_or(50060);
                    let _ = node_bg.refresh_peer_link_state(peer);
                    Ok((ver, running, port))
                }
                Ok(Reply::Error(e)) => Err(anyhow::anyhow!("{e}")),
                Ok(_) => Err(anyhow::anyhow!(
                    "REMOTE_PROTOCOL_ERROR: неожиданный ответ RPC"
                )),
                Err(e) => Err(e),
            }
        } else {
            Err(anyhow::anyhow!("DEVICE_OFFLINE"))
        };
        if cancel_flag.load(Ordering::Acquire) {
            return;
        }
        match outcome {
            Ok((ver, running, port)) => {
                node_bg.integration.update_job(
                    &job_id,
                    "succeeded",
                    100,
                    crate::i18n::trs(format!("BlackFox Link {ver} установлен")),
                    Some(json!({
                        "installed_version": ver,
                        "agent_running": running,
                        "agent_port": port,
                    })),
                    None,
                );
                if !is_self && let Some(dev_json) = node_bg.build_peer_device_json(key) {
                    node_bg.integration.emit(
                        "device_updated",
                        json!({
                            "device_id": dev_id_owned,
                            "changed_fields": ["versions.link", "link.installed", "link.agent_running"],
                            "device": dev_json,
                        }),
                        false,
                    );
                }
            }
            Err(e) => {
                let msg = e.to_string();
                let code_str = map_error_code(&msg, "REMOTE_PROTOCOL_ERROR");
                let state = if code_str == "USER_REJECTED" {
                    "rejected_by_user"
                } else {
                    "failed"
                };
                node_bg.integration.update_job(
                    &job_id,
                    state,
                    100,
                    msg.clone(),
                    None,
                    Some(json!({"code": code_str, "message": msg})),
                );
            }
        }
    });
}

fn handle_activity(
    node: &Node,
    dev_id: &str,
    req: &HttpRequest,
    client_hdr: &str,
    stream: &mut TcpStream,
) {
    let body: ActivityBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => {
            let _ = write_error(
                stream,
                400,
                "BAD_REQUEST",
                &crate::i18n::trs(format!("Некорректный JSON activity: {e}")),
                false,
                json!({}),
            );
            return;
        }
    };
    let Some((is_self, key, peer_opt, dev)) = ensure_device_ready_for_link(node, dev_id, stream)
    else {
        return;
    };
    let _ = dev;

    let ttl = body.ttl_sec.clamp(1, ACTIVITY_LEASE_TTL_SEC) as u64;
    let now = unix_now();
    let expires = now.saturating_add(ttl);
    if body.active {
        let Ok(engine) = sanitize_label(&body.engine, 64) else {
            let _ = write_error(
                stream,
                400,
                "BAD_REQUEST",
                crate::i18n::tr("Некорректное поле engine (до 64 символов, без управляющих)."),
                false,
                json!({}),
            );
            return;
        };
        let Ok(model_label) = sanitize_label(&body.model_label, 64) else {
            let _ = write_error(
                stream,
                400,
                "BAD_REQUEST",
                crate::i18n::tr("Некорректное поле model_label (до 64 символов, без управляющих)."),
                false,
                json!({}),
            );
            return;
        };
        let Ok(layers) = sanitize_label(&body.layers, 64) else {
            let _ = write_error(
                stream,
                400,
                "BAD_REQUEST",
                crate::i18n::tr("Некорректное поле layers (до 64 символов, без управляющих)."),
                false,
                json!({}),
            );
            return;
        };
        let w = ActiveWorkload {
            engine: engine.clone(),
            model_label: model_label.clone(),
            layers: layers.clone(),
            started_at_unix: now,
            expires_at_unix: expires,
            client: client_hdr.to_owned(),
        };
        node.integration.set_workload(key, Some(w));
        if !is_self && let Some(peer) = peer_opt {
            let _ = node.call(
                peer,
                Request::LinkActivity(LinkActivityNotice {
                    active: true,
                    engine,
                    model_label,
                    layers,
                    ttl_sec: ttl as u32,
                }),
                "",
            );
        }
    } else {
        node.integration.set_workload(key, None);
        if !is_self && let Some(peer) = peer_opt {
            let _ = node.call(
                peer,
                Request::LinkActivity(LinkActivityNotice {
                    active: false,
                    ..Default::default()
                }),
                "",
            );
        }
    }

    let updated_dev = if is_self {
        Some(node.build_self_device_json())
    } else {
        node.build_peer_device_json(key)
    };
    if let Some(d) = updated_dev {
        node.integration.emit(
            "device_updated",
            json!({
                "device_id": dev_id,
                "changed_fields": ["link.active_workload"],
                "device": d,
            }),
            false,
        );
    }

    let resp = json!({
        "ok": true,
        "expires_at_unix": if body.active { expires } else { now },
    })
    .to_string();
    let _ = write_json(stream, 200, &[], &resp);
}

fn handle_get_job(node: &Node, job_id: &str, stream: &mut TcpStream) {
    let Some(job) = node.integration.get_job(job_id) else {
        let _ = write_error(
            stream,
            404,
            "JOB_NOT_FOUND",
            crate::i18n::tr("Задача не найдена или истёк срок её хранения."),
            false,
            json!({"job_id": job_id}),
        );
        return;
    };
    let body = serde_json::to_string(&job).unwrap_or_else(|_| "{}".into());
    let _ = write_json(stream, 200, &[], &body);
}

fn handle_cancel_job(node: &Node, job_id: &str, stream: &mut TcpStream) {
    let found = {
        let mut jobs = node.integration.jobs.lock().unwrap();
        if let Some(j) = jobs.iter_mut().find(|j| j.job_id == job_id) {
            if j.is_active() {
                j.cancel.store(true, Ordering::Release);
                j.state = "cancelled".into();
                j.message = crate::i18n::tr("Отменено клиентом API").into();
                j.updated_at_unix = unix_now();
            }
            Some(j.clone())
        } else {
            None
        }
    };
    let Some(job) = found else {
        let _ = write_error(
            stream,
            404,
            "JOB_NOT_FOUND",
            crate::i18n::tr("Задача не найдена."),
            false,
            json!({"job_id": job_id}),
        );
        return;
    };
    node.integration.emit(
        "job_updated",
        json!({
            "job_id": job.job_id,
            "device_id": job.device_id,
            "kind": job.kind,
            "state": job.state,
            "progress_percent": job.progress_percent,
            "message": job.message,
        }),
        false,
    );
    let body = serde_json::to_string(&job).unwrap_or_else(|_| "{}".into());
    let _ = write_json(stream, 200, &[], &body);
}

// --- Windows local TCP client PID & EXE attribution via GetExtendedTcpTable ---

const AF_INET: u32 = 2;
const TCP_TABLE_OWNER_PID_CONNECTIONS: u32 = 4;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

#[repr(C)]
struct MibTcpRowOwnerPid {
    state: u32,
    local_addr: u32,
    local_port: u32,
    remote_addr: u32,
    remote_port: u32,
    owning_pid: u32,
}

#[link(name = "iphlpapi")]
unsafe extern "system" {
    fn GetExtendedTcpTable(
        p_tcp_table: *mut u8,
        pdw_size: *mut u32,
        b_order: i32,
        ul_af: u32,
        table_class: u32,
        reserved: u32,
    ) -> u32;
}

fn resolve_local_client_process(client_port: u16, server_port: u16) -> (Option<u32>, String) {
    let pid = lookup_loopback_client_pid(client_port, server_port);
    let exe = pid
        .and_then(process_exe_name)
        .unwrap_or_else(|| "unknown".into());
    (pid, exe)
}

fn lookup_loopback_client_pid(client_port: u16, server_port: u16) -> Option<u32> {
    let mut size: u32 = 0;
    let first = unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            AF_INET,
            TCP_TABLE_OWNER_PID_CONNECTIONS,
            0,
        )
    };
    if first != ERROR_INSUFFICIENT_BUFFER || size < 4 {
        return None;
    }
    let mut buf = vec![0u8; (size as usize).saturating_add(256)];
    let mut actual = buf.len() as u32;
    let rc = unsafe {
        GetExtendedTcpTable(
            buf.as_mut_ptr(),
            &mut actual,
            0,
            AF_INET,
            TCP_TABLE_OWNER_PID_CONNECTIONS,
            0,
        )
    };
    if rc != 0 || (actual as usize) < 4 {
        return None;
    }
    let count = u32::from_ne_bytes(buf[0..4].try_into().ok()?) as usize;
    let row_size = std::mem::size_of::<MibTcpRowOwnerPid>();
    let loopback_net = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
    for i in 0..count {
        let offset = 4 + i * row_size;
        if offset + row_size > buf.len() {
            break;
        }
        let row = unsafe {
            std::ptr::read_unaligned(buf.as_ptr().add(offset).cast::<MibTcpRowOwnerPid>())
        };
        let lport = u16::from_be(row.local_port as u16);
        let rport = u16::from_be(row.remote_port as u16);
        if row.local_addr == loopback_net
            && row.remote_addr == loopback_net
            && lport == client_port
            && rport == server_port
        {
            return Some(row.owning_pid);
        }
    }
    None
}

fn process_exe_name(pid: u32) -> Option<String> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let _owned = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut buf = vec![0u16; 512];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
    if ok == 0 || len == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    Some(
        std::path::Path::new(&full)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&full)
            .to_owned(),
    )
}
