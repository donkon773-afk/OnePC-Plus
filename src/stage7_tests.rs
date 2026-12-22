//! Stage 7 offline integration tests:
//! - Local Integration API (DPAPI discovery, Bearer auth, localhost-only, Host, Origin, ETag, SSE)
//! - Human-only `allow_link` toggle + visible workload banners
//! - Starting BlackFox Link agent on a local stub (never touching port 50060)
//! - TUF-inspired manifest v2 (signature, paths, rollback, freeze/expiry, clock rollback, root rotation, multi-file rollback)
//! - Multi-product (`blackfox-link`) LAN distribution over `\xffUP2` + API `deploy`

use crate::{
    integration::{DPAPI_ENTROPY, LinkStubConfig, read_discovery_file},
    node::{Access, Node, Peer},
    store::{Settings, protect_with_entropy},
    update_v2::*,
    wire::{Addr, code},
};
use anyhow::{Context, Result, ensure};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

fn gen_key() -> Ed25519KeyPair {
    Ed25519KeyPair::from_pkcs8(
        Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .unwrap()
            .as_ref(),
    )
    .unwrap()
}

fn make_root_v1(key: &Ed25519KeyPair) -> RootV2 {
    let pub_b64 = code(key.public_key().as_ref());
    RootV2::bootstrap_from_public(&pub_b64).unwrap()
}

type HttpResp = (u16, Vec<(String, String)>, String);

fn http_raw(
    port: u16,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<HttpResp> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut req = format!("{method} {target} HTTP/1.1\r\n");
    let has_host = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host"));
    if !has_host {
        req.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
    let mut resp = Vec::new();
    let _ = stream.read_to_end(&mut resp);
    let text = String::from_utf8_lossy(&resp).into_owned();
    let (head, body_out) = text.split_once("\r\n\r\n").context("no HTTP separator")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().context("no status line")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .context("no status code")?
        .parse()?;
    let mut resp_headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            resp_headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    Ok((status, resp_headers, body_out.to_owned()))
}

fn pair_nodes(a: &Arc<Node>, b: &Arc<Node>, access: Access) -> Result<Peer> {
    let pb = Peer {
        addr: b.id.addr,
        key: b.id.key(),
    };
    thread::scope(|s| -> Result<()> {
        let h = s.spawn(|| a.pair(pb, b.name.clone()));
        let start = Instant::now();
        loop {
            if let Some(q) = b.prompts.lock().unwrap().pop_front() {
                q.answer.send(Some(access)).unwrap();
                break;
            }
            ensure!(start.elapsed() < Duration::from_secs(5), "pair timeout");
            thread::sleep(Duration::from_millis(10));
        }
        h.join().unwrap()?;
        Ok(())
    })?;
    Ok(pb)
}

fn read_sse_event(reader: &mut BufReader<TcpStream>) -> Result<(String, String, Value)> {
    let mut id = String::new();
    let mut event = String::new();
    let mut data = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        ensure!(n > 0, "SSE stream closed");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if !event.is_empty() || !data.is_empty() {
                let parsed: Value = serde_json::from_str(&data)?;
                return Ok((id, event, parsed));
            }
            continue;
        }
        if trimmed.starts_with(':') {
            continue;
        }
        if let Some(v) = trimmed.strip_prefix("id:") {
            id = v.trim().to_owned();
        } else if let Some(v) = trimmed.strip_prefix("event:") {
            event = v.trim().to_owned();
        } else if let Some(v) = trimmed.strip_prefix("data:") {
            data = v.trim().to_owned();
        }
    }
}

/// Ignored helper process acting as a safe BlackFox Link agent stub on an ephemeral port.
#[test]
#[ignore = "helper process for start-agent stub test"]
fn link_stub_agent() {
    let port: u16 = std::env::var("ONEPC_TEST_LINK_STUB_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .expect("ONEPC_TEST_LINK_STUB_PORT");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).expect("bind stub");
    let start = Instant::now();
    listener.set_nonblocking(true).unwrap();
    while start.elapsed() < Duration::from_secs(30) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let body = r#"{"app":"bflink-agent","version":"0.3.0+4"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }
}

#[test]
fn api_security_and_discovery() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let prof_a = tmp.path().join("nodeA");
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &prof_a)?;
    let port = a.integration.port();
    assert!(port > 0);

    // Discovery file is encrypted under DPAPI with v1 entropy and does not contain plaintext token.
    let disc_path = prof_a.join("api-v1.dpapi");
    assert!(disc_path.is_file());
    let raw_disc = fs::read(&disc_path)?;
    assert!(
        !raw_disc
            .windows(a.integration.token.len())
            .any(|w| w == a.integration.token.as_bytes()),
        "Bearer token must not appear in plaintext on disk"
    );
    assert!(protect_with_entropy(raw_disc.clone(), Some(b"wrong-entropy"), false).is_err());
    assert!(protect_with_entropy(raw_disc, Some(DPAPI_ENTROPY), false).is_ok());

    let ep = read_discovery_file(&disc_path)?;
    assert_eq!(ep.schema, "onepc.integration.endpoint.v1");
    assert_eq!(ep.api_version, 1);
    assert_eq!(ep.min_api_version, 1);
    assert_eq!(ep.base_url, format!("http://127.0.0.1:{port}"));
    assert_eq!(ep.token, a.integration.token);
    assert_eq!(ep.session_id, a.integration.session_id);
    assert_eq!(ep.node_id, code(&a.id.key()));

    let auth = format!("Bearer {}", ep.token);

    // 1. Missing token -> 401
    let (st, _, _) = http_raw(port, "GET", "/api/v1/info", &[], &[])?;
    assert_eq!(st, 401);

    // 2. Wrong token -> 401
    let (st, _, _) = http_raw(
        port,
        "GET",
        "/api/v1/info",
        &[("Authorization", "Bearer wrong-token-123")],
        &[],
    )?;
    assert_eq!(st, 401);

    // 3. Token in URL query -> 400 and secret never written to audit.log
    let secret_probe = "SUPER_SECRET_QUERY_TOKEN_999";
    let (st, _, body) = http_raw(
        port,
        "GET",
        &format!("/api/v1/info?token={secret_probe}"),
        &[("Authorization", &auth)],
        &[],
    )?;
    assert_eq!(st, 400);
    assert!(body.contains("BAD_REQUEST"));
    let audit = fs::read_to_string(prof_a.join("audit.log"))?;
    assert!(!audit.contains(secret_probe));
    assert!(!audit.contains(&ep.token));

    // 4. Wrong Host -> 421
    let (st, _, body) = http_raw(
        port,
        "GET",
        "/api/v1/info",
        &[("Host", "evil.example:443"), ("Authorization", &auth)],
        &[],
    )?;
    assert_eq!(st, 421);
    assert!(body.contains("MISDIRECTED_REQUEST"));

    // 5. Browser Origin header -> 403 and no CORS headers
    let (st, hdrs, body) = http_raw(
        port,
        "GET",
        "/api/v1/info",
        &[("Origin", "https://evil.example"), ("Authorization", &auth)],
        &[],
    )?;
    assert_eq!(st, 403);
    assert!(body.contains("BROWSER_ORIGIN_FORBIDDEN"));
    assert!(
        !hdrs
            .iter()
            .any(|(k, _)| k.starts_with("access-control-allow-"))
    );

    // 6. Oversized body (> 64 KiB) -> 413
    let big = vec![b'a'; 70 * 1024];
    let (st, _, body) = http_raw(
        port,
        "POST",
        &format!("/api/v1/devices/{}/link/activity", ep.node_id),
        &[("Authorization", &auth)],
        &big,
    )?;
    assert_eq!(st, 413);
    assert!(body.contains("PAYLOAD_TOO_LARGE"));

    // 7. Valid GET /api/v1/info -> 200
    let (st, _, body) = http_raw(
        port,
        "GET",
        "/api/v1/info",
        &[("Authorization", &auth)],
        &[],
    )?;
    assert_eq!(st, 200);
    let info: Value = serde_json::from_str(&body)?;
    assert_eq!(info["api_version"], 1);
    assert_eq!(info["self_device_id"], ep.node_id);
    let caps = info["capabilities"].as_array().unwrap();
    assert!(caps.iter().any(|v| v == "devices.v1"));
    assert!(caps.iter().any(|v| v == "events.sse.v1"));
    // Данные профиля узла и память всей карты отдаются по-настоящему.
    assert!(caps.iter().any(|v| v == "node.speed_profile.v1"));
    assert!(caps.iter().any(|v| v == "gpu.full_vram.v1"));

    // 8. Shutdown cleans up discovery file and restart rotates token & session_id
    let old_token = ep.token.clone();
    let old_session = ep.session_id.clone();
    a.shutdown();
    // Фоновые потоки отпускают профиль не сразу; программа перед перезапуском ждёт так же.
    let left = std::sync::Arc::downgrade(&a);
    drop(a);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while left.strong_count() > 0 && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(!disc_path.exists());

    let a2 = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &prof_a)?;
    let ep2 = read_discovery_file(&disc_path)?;
    assert_ne!(ep2.token, old_token);
    assert_ne!(ep2.session_id, old_session);
    a2.shutdown();
    Ok(())
}

#[test]
fn api_reports_node_profile_and_who_is_waited_for() -> Result<()> {
    use crate::{metrics::Stats, profile::*};
    let tmp = tempfile::tempdir()?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    let auth = format!("Bearer {}", a.integration.token);
    let get = |id: &str| -> Result<Value> {
        let (st, _, body) = http_raw(
            a.integration.port(),
            "GET",
            &format!("/api/v1/devices/{id}"),
            &[("Authorization", &auth)],
            &[],
        )?;
        ensure!(st == 200, "{st} {body}");
        let v: Value = serde_json::from_str(&body)?;
        Ok(if v["device"].is_object() {
            v["device"].clone()
        } else {
            v
        })
    };
    let pb = pair_nodes(&a, &b, Access::Full)?;
    let (ida, idb) = (code(&a.id.key()), code(&pb.key));
    a.integration.update_remote_stats(pb.key, None);
    let dev = get(&idb)?;
    assert_eq!(dev["state"], "offline");
    assert!(dev["hardware"].is_null() && dev["speed_profile"]["available"] == false);

    let mut stats = Stats {
        gpu: vec![("Карта".into(), Some(5.), Some(1), Some(8))],
        disks: vec![("C:\\".into(), 30, 100)],
        profile: Profile {
            vram: vec![Vram {
                adapter: "Карта".into(),
                used: 1,
                total: 8,
                ..Default::default()
            }],
            battery: Some(Battery {
                present: true,
                percent: 40,
                ac_online: true,
            }),
            speed: Speed {
                hash_mbps: 2000.,
                compress_mbps: 150.,
                measured_at: 77,
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let set = |s: &Stats| a.integration.update_remote_stats(pb.key, Some(s.clone()));
    set(&stats);
    a.note_speed(pb.key, 100 << 20, Duration::from_secs(1));
    let dev = get(&idb)?;
    assert_eq!(dev["state"], "ready");
    assert_eq!(dev["waiting_owner"], false);
    let hw = &dev["hardware"];
    assert_eq!(hw["power"], json!({"on_ac": true, "battery_percent": 40}));
    assert_eq!(hw["disks"][0]["free_bytes"], 70);
    assert_eq!(hw["gpus"][0]["vram_total_bytes"], 8);
    // Память одного процесса за занятую на карте не выдаётся.
    assert!(hw["gpus"][0]["vram_free_bytes"].is_null());
    let speed = &dev["speed_profile"];
    assert_eq!(speed["measured_at_unix"], 77);
    assert_eq!(speed["cpu_score"], 1.0);
    assert_eq!(speed["cpu"]["hash_mbps"], 2000.0);
    assert_eq!(speed["lan_bandwidth_mbps"], 839.0);

    stats.profile.battery.as_mut().unwrap().ac_online = false;
    set(&stats);
    assert_eq!(get(&idb)?["state"], "on_battery");
    stats.profile.fullscreen_game = true;
    set(&stats);
    assert_eq!(get(&idb)?["state"], "game");
    assert_eq!(get(&idb)?["hardware"]["busy"]["fullscreen_game"], true);

    // Пока владелец B не ответил, приложения видят, кого ждёт операция.
    assert_eq!(get(&ida)?["pending_approvals"], 0);
    let dir = tmp.path().join("made").display().to_string();
    thread::scope(|s| -> Result<()> {
        let call = s.spawn(|| a.call(pb, crate::actions::Request::MakeDir(dir), ""));
        let start = Instant::now();
        while get(&idb)?["state"] != "waiting_owner" {
            ensure!(start.elapsed() < Duration::from_secs(20), "нет ожидания");
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(get(&idb)?["waiting_owner"], true);
        let q = b.prompts.lock().unwrap().pop_front().unwrap();
        q.answer.send(Some(Access::Full)).unwrap();
        call.join().unwrap()?;
        Ok(())
    })?;
    assert_eq!(get(&idb)?["waiting_owner"], false);

    // Большое тело принимается только для вызова инструмента и только с верным токеном.
    let big = vec![b' '; 200 * 1024];
    let post = |path: &str, token: &str| {
        http_raw(
            a.integration.port(),
            "POST",
            path,
            &[("Authorization", token)],
            &big,
        )
        .map(|r| r.0)
    };
    assert_eq!(
        post("/api/v1/agent/tools/call", &auth)?,
        403,
        "MCP выключен"
    );
    assert_eq!(post("/api/v1/agent/tools/call", "Bearer x")?, 413);
    assert_eq!(post("/api/v1/other", &auth)?, 413);
    a.shutdown();
    b.shutdown();
    Ok(())
}

#[test]
fn api_devices_etag_allow_link_and_sse() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    let port = a.integration.port();
    let auth = format!("Bearer {}", a.integration.token);
    let b_id = code(&b.id.key());

    // Unpaired Seen peer must NOT appear in GET /api/v1/devices.
    a.manual(b.id.addr)?;
    assert_eq!(a.devices().len(), 1);
    let (st, hdrs, body) = http_raw(
        port,
        "GET",
        "/api/v1/devices",
        &[("Authorization", &auth)],
        &[],
    )?;
    assert_eq!(st, 200);
    let etag = hdrs
        .iter()
        .find(|(k, _)| k == "etag")
        .map(|(_, v)| v.clone())
        .context("missing ETag")?;
    let devs: Value = serde_json::from_str(&body)?;
    assert_eq!(devs["devices"].as_array().unwrap().len(), 1);
    assert_eq!(devs["devices"][0]["self"], true);
    assert_eq!(devs["devices"][0]["link"]["allowed"], false);

    // Conditional polling with If-None-Match -> 304 Not Modified.
    let (st304, _, _) = http_raw(
        port,
        "GET",
        "/api/v1/devices",
        &[("Authorization", &auth), ("If-None-Match", &etag)],
        &[],
    )?;
    assert_eq!(st304, 304);

    // Open SSE subscription and verify snapshot + incremental events.
    let mut sse_stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    sse_stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let sse_req = format!(
        "GET /api/v1/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: {auth}\r\n\r\n"
    );
    sse_stream.write_all(sse_req.as_bytes())?;
    sse_stream.flush()?;
    let mut sse_reader = BufReader::new(sse_stream);
    let mut header_line = String::new();
    let mut headers_ok = false;
    loop {
        header_line.clear();
        sse_reader.read_line(&mut header_line)?;
        if header_line.contains("text/event-stream") {
            headers_ok = true;
        }
        if header_line == "\r\n" {
            break;
        }
    }
    assert!(headers_ok);
    let (snap_id, snap_ev, snap_data) = read_sse_event(&mut sse_reader)?;
    assert_eq!(snap_ev, "snapshot");
    assert_eq!(snap_data["devices"].as_array().unwrap().len(), 1);

    // API cannot toggle allow_link (PATCH/PUT -> 403 LINK_PERMISSION_UI_ONLY).
    let (st_patch, _, body_patch) = http_raw(
        port,
        "PATCH",
        &format!("/api/v1/devices/{}", code(&a.id.key())),
        &[("Authorization", &auth)],
        br#"{"allow_link":true}"#,
    )?;
    assert_eq!(st_patch, 403);
    assert!(body_patch.contains("LINK_PERMISSION_UI_ONLY"));

    let (st_put, _, body_put) = http_raw(
        port,
        "PUT",
        &format!("/api/v1/devices/{}/link", code(&a.id.key())),
        &[("Authorization", &auth)],
        br#"{"allowed":true}"#,
    )?;
    assert_eq!(st_put, 403);
    assert!(body_put.contains("LINK_PERMISSION_UI_ONLY"));

    // Pair A -> B, verify SSE device_added and default allow_link == false.
    let pb = pair_nodes(&a, &b, Access::Full)?;
    let (ev_id_1, ev_name_1, ev_data_1) = read_sse_event(&mut sse_reader)?;
    assert_eq!(ev_name_1, "device_added");
    assert_eq!(ev_data_1["device_id"], b_id);
    assert_eq!(ev_data_1["device"]["link"]["allowed"], false);

    // GUI-only toggle persists in trust.dat and emits SSE link_permission_changed.
    a.set_allow_link_self(true)?;
    let (_, ev_name_2, ev_data_2) = read_sse_event(&mut sse_reader)?;
    assert_eq!(ev_name_2, "link_permission_changed");
    assert_eq!(ev_data_2["allowed"], true);

    a.set_allow_link_peer(pb.key, true)?;
    let (_, ev_name_3, ev_data_3) = read_sse_event(&mut sse_reader)?;
    assert_eq!(ev_name_3, "link_permission_changed");
    assert_eq!(ev_data_3["device_id"], b_id);
    assert_eq!(ev_data_3["allowed_local"], true);
    assert_eq!(ev_data_3["allowed_remote"], false);
    assert_eq!(ev_data_3["allowed"], false);

    let saved = Settings::open(&a.profile)?;
    assert!(saved.allow_link_local);
    assert!(saved.link_allowed_peers.contains(&pb.key));

    // Test SSE Last-Event-ID replay from `snap_id` (same session) and fallback snapshot (wrong session).
    let mut sse2 = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    sse2.set_read_timeout(Some(Duration::from_secs(5)))?;
    let req2 = format!(
        "GET /api/v1/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: {auth}\r\nLast-Event-ID: {snap_id}\r\n\r\n"
    );
    sse2.write_all(req2.as_bytes())?;
    sse2.flush()?;
    let mut r2 = BufReader::new(sse2);
    loop {
        header_line.clear();
        r2.read_line(&mut header_line)?;
        if header_line == "\r\n" {
            break;
        }
    }
    let (rep_id, rep_ev, _) = read_sse_event(&mut r2)?;
    assert_eq!(rep_ev, "device_added");
    assert_eq!(rep_id, ev_id_1);

    let mut sse3 = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    sse3.set_read_timeout(Some(Duration::from_secs(5)))?;
    let req3 = format!(
        "GET /api/v1/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: {auth}\r\nLast-Event-ID: oldsession:1\r\n\r\n"
    );
    sse3.write_all(req3.as_bytes())?;
    sse3.flush()?;
    let mut r3 = BufReader::new(sse3);
    loop {
        header_line.clear();
        r3.read_line(&mut header_line)?;
        if header_line == "\r\n" {
            break;
        }
    }
    let (_, rep3_ev, _) = read_sse_event(&mut r3)?;
    assert_eq!(rep3_ev, "snapshot");

    // Enable remote allow_link on B and test POST /link/activity visible banner propagation to B!
    b.set_allow_link_self(true)?;
    let act_body = json!({
        "active": true,
        "engine": "bfmoe",
        "model_label": "Qwen3-32B-Q4_K_M",
        "layers": "24..40",
        "ttl_sec": 30
    })
    .to_string();
    let (st_act, _, _) = http_raw(
        port,
        "POST",
        &format!("/api/v1/devices/{b_id}/link/activity"),
        &[
            ("Authorization", &auth),
            ("X-OnePC-Client", "blackfox-link/0.3.0"),
        ],
        act_body.as_bytes(),
    )?;
    assert_eq!(st_act, 200);
    assert!(a.integration.active_workload(pb.key).is_some());
    assert!(b.integration.active_workload(b.id.key()).is_some());
    assert_eq!(
        b.integration
            .active_workload(b.id.key())
            .unwrap()
            .model_label,
        "Qwen3-32B-Q4_K_M"
    );

    // Render GUI frame with visible Link banner and allow_link toggles to confirm zero panics.
    let mut app = crate::App::new();
    app.node = Some(b.clone());
    let ctx = eframe::egui::Context::default();
    let out = ctx.run(Default::default(), |ctx| app.render(ctx));
    assert!(!out.shapes.is_empty());

    // Forget B -> removed from /devices and SSE emits device_removed.
    a.forget(pb.key)?;
    loop {
        let (_, ev_name, ev_data) = read_sse_event(&mut sse_reader)?;
        if ev_name == "device_removed" {
            assert_eq!(ev_data["device_id"], b_id);
            assert_eq!(ev_data["reason"], "trust_revoked");
            break;
        }
    }
    let (_, _, body_after) = http_raw(
        port,
        "GET",
        "/api/v1/devices",
        &[("Authorization", &auth)],
        &[],
    )?;
    let devs_after: Value = serde_json::from_str(&body_after)?;
    assert_eq!(devs_after["devices"].as_array().unwrap().len(), 1);

    a.shutdown();
    b.shutdown();
    Ok(())
}

#[test]
fn api_start_agent_on_stub() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    let port = a.integration.port();
    let auth = format!("Bearer {}", a.integration.token);
    let b_id = code(&b.id.key());

    // Pick a free ephemeral port for the stub (never touching 50060).
    let stub_port = {
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        probe.local_addr()?.port()
    };
    unsafe {
        std::env::set_var("ONEPC_TEST_LINK_STUB_PORT", stub_port.to_string());
    }
    let test_exe = std::env::current_exe()?;
    b.integration.configure_link_stub(LinkStubConfig {
        exe_path: test_exe,
        fixed_args: vec![
            "--ignored".into(),
            "--exact".into(),
            "stage7_tests::link_stub_agent".into(),
        ],
        agent_port: stub_port,
        version: "0.3.0+4".into(),
        install_kind: "native_exe".into(),
    });

    // Reject arbitrary exe_path/args in API request body -> 400 BAD_REQUEST!
    let (st_bad, _, body_bad) = http_raw(
        port,
        "POST",
        &format!("/api/v1/devices/{b_id}/link/start-agent"),
        &[("Authorization", &auth)],
        br#"{"mode":"agent","exe_path":"C:\\Windows\\notepad.exe"}"#,
    )?;
    assert_eq!(st_bad, 400);
    assert!(body_bad.contains("BAD_REQUEST"));

    // Pair with Access::Monitor first -> 403 LINK_NOT_ALLOWED when disabled, then 403 INSUFFICIENT_ACCESS when enabled.
    let pb = pair_nodes(&a, &b, Access::Monitor)?;
    let (st_denied, _, body_denied) = http_raw(
        port,
        "POST",
        &format!("/api/v1/devices/{b_id}/link/start-agent"),
        &[("Authorization", &auth)],
        br#"{"mode":"agent","wait_ready_sec":10}"#,
    )?;
    assert_eq!(st_denied, 403);
    assert!(body_denied.contains("LINK_NOT_ALLOWED"));

    a.set_allow_link_peer(pb.key, true)?;
    b.set_allow_link_self(true)?;
    let (st_mon, _, body_mon) = http_raw(
        port,
        "POST",
        &format!("/api/v1/devices/{b_id}/link/start-agent"),
        &[("Authorization", &auth)],
        br#"{"mode":"agent","wait_ready_sec":10}"#,
    )?;
    assert_eq!(st_mon, 403);
    assert!(body_mon.contains("INSUFFICIENT_ACCESS"));

    // Re-pair with Access::Full and enable allow_link on both sides.
    a.forget(pb.key)?;
    b.forget(a.id.key())?;
    let pb = pair_nodes(&a, &b, Access::Full)?;
    a.set_allow_link_peer(pb.key, true)?;
    b.set_allow_link_self(true)?;

    // Start stub agent via API -> 202 Accepted -> job succeeds!
    let (st_acc, _, body_acc) = http_raw(
        port,
        "POST",
        &format!("/api/v1/devices/{b_id}/link/start-agent"),
        &[
            ("Authorization", &auth),
            ("Idempotency-Key", "idem-start-1"),
            ("X-OnePC-Client", "blackfox-link/0.3.0"),
        ],
        br#"{"mode":"agent","wait_ready_sec":15}"#,
    )?;
    assert_eq!(st_acc, 202, "body={body_acc}");
    let acc: Value = serde_json::from_str(&body_acc)?;
    let job_id = acc["job_id"].as_str().unwrap().to_owned();

    // Idempotency replay returns same job_id.
    let (st_idem, _, body_idem) = http_raw(
        port,
        "POST",
        &format!("/api/v1/devices/{b_id}/link/start-agent"),
        &[
            ("Authorization", &auth),
            ("Idempotency-Key", "idem-start-1"),
        ],
        br#"{"mode":"agent","wait_ready_sec":15}"#,
    )?;
    assert_eq!(st_idem, 202);
    assert_eq!(serde_json::from_str::<Value>(&body_idem)?["job_id"], job_id);

    // Poll job until succeeded.
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut final_job = Value::Null;
    while Instant::now() < deadline {
        let (st_j, _, body_j) = http_raw(
            port,
            "GET",
            &format!("/api/v1/jobs/{job_id}"),
            &[("Authorization", &auth)],
            &[],
        )?;
        assert_eq!(st_j, 200);
        final_job = serde_json::from_str(&body_j)?;
        if !matches!(
            final_job["state"].as_str(),
            Some("queued" | "starting" | "waiting_ready")
        ) {
            break;
        }
        thread::sleep(Duration::from_millis(80));
    }
    assert_eq!(final_job["state"], "succeeded", "job={final_job}");
    assert_eq!(final_job["result"]["agent_running"], true);
    assert_eq!(final_job["result"]["agent_port"], stub_port);
    assert_eq!(final_job["result"]["link_version"], "0.3.0+4");
    assert!(b.integration.managed_agent_running().is_some());

    // Second start-agent call (new request) returns 200 already_running!
    let (st_again, _, body_again) = http_raw(
        port,
        "POST",
        &format!("/api/v1/devices/{b_id}/link/start-agent"),
        &[("Authorization", &auth)],
        br#"{"mode":"agent","wait_ready_sec":10}"#,
    )?;
    assert_eq!(st_again, 200, "body={body_again}");
    assert_eq!(
        serde_json::from_str::<Value>(&body_again)?["status"],
        "already_running"
    );

    // Turning OFF allow_link on B immediately stops the managed stub process.
    b.set_allow_link_self(false)?;
    assert!(b.integration.managed_agent_running().is_none());

    // Audit log recorded PID attribution without exposing Bearer token.
    let audit = fs::read_to_string(a.profile.join("audit.log"))?;
    assert!(audit.contains("API POST /api/v1/devices/"));
    assert!(audit.contains("client=blackfox-link/0.3.0"));
    assert!(!audit.contains(&a.integration.token));

    a.shutdown();
    b.shutdown();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn create_dummy_link_release(
    dir: &Path,
    key: &Ed25519KeyPair,
    version: &str,
    seq: u64,
    root_version: u64,
    issued_at: u64,
    expires_at: u64,
    bflink_bytes: &[u8],
    bfmoe_bytes: &[u8],
) -> Result<ManifestV2> {
    fs::create_dir_all(dir.join("docs"))?;
    fs::write(dir.join("bflink.exe"), bflink_bytes)?;
    fs::write(dir.join("bfmoe.exe"), bfmoe_bytes)?;
    fs::write(dir.join("docs").join("CLUSTER.md"), b"# Cluster docs\n")?;
    let mut signed = build_signed_manifest_from_dir(
        dir,
        PRODUCT_LINK,
        CHANNEL_STABLE,
        version,
        seq,
        root_version,
        expires_at.saturating_sub(issued_at),
        "directory",
        "bflink.exe",
        "ready_file_v1",
        None,
    )?;
    signed.issued_at_unix = issued_at;
    signed.expires_at_unix = expires_at;
    ManifestV2::sign(key, signed)
}

#[test]
fn update_v2_manifest_security_and_rotation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let k1 = gen_key();
    let k2 = gen_key();
    let k_evil = gen_key();
    let root_v1 = make_root_v1(&k1);
    let now = 1_800_000_000u64;

    let rel_dir = tmp.path().join("rel-v1");
    let valid = create_dummy_link_release(
        &rel_dir,
        &k1,
        "0.3.0+4",
        10,
        1,
        now - 100,
        now + 86_400 * 90,
        b"bflink-v4-bin",
        b"bfmoe-v4-bin",
    )?;
    verify_manifest(
        &root_v1,
        None,
        &valid,
        PRODUCT_LINK,
        CHANNEL_STABLE,
        now,
        VerifyMode::Install,
    )?;
    verify_files_dir(&rel_dir, &valid)?;

    // 1. Tampering with any field or wrong signing key fails verification.
    let mut tampered = valid.clone();
    tampered.signed.release_seq += 1;
    assert!(
        verify_manifest(
            &root_v1,
            None,
            &tampered,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            now,
            VerifyMode::Install
        )
        .is_err()
    );
    let evil_m = ManifestV2::sign(&k_evil, valid.signed.clone())?;
    assert!(
        verify_manifest(
            &root_v1,
            None,
            &evil_m,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            now,
            VerifyMode::Install
        )
        .is_err()
    );

    // 2. Corrupted file hash fails verify_files_dir.
    let bad_dir = tmp.path().join("bad-hash");
    fs::create_dir_all(bad_dir.join("docs"))?;
    fs::write(bad_dir.join("bflink.exe"), b"bflink-v4-CORRUPTED")?;
    fs::write(bad_dir.join("bfmoe.exe"), b"bfmoe-v4-bin")?;
    fs::write(bad_dir.join("docs").join("CLUSTER.md"), b"# Cluster docs\n")?;
    assert!(verify_files_dir(&bad_dir, &valid).is_err());

    // 3. Path traversal / Windows reserved names / NTFS case collision rejected.
    for bad_path in [
        "../evil.exe",
        "C:\\a.exe",
        "docs\\a.md",
        "CON.txt",
        "COM1.exe",
        "sub/name ",
        "sub/name.",
        "/abs.exe",
    ] {
        assert!(
            validate_rel_path(bad_path).is_err(),
            "expected err for {bad_path}"
        );
    }
    let mut dup_ci = valid.signed.clone();
    dup_ci.files.push(FileEntry {
        path: "BFLINK.EXE".into(),
        role: "asset".into(),
        size: 10,
        sha256: "0".repeat(64),
    });
    dup_ci
        .files
        .sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    dup_ci.total_size = dup_ci.files.iter().map(|f| f.size).sum();
    assert!(dup_ci.validate_structure().is_err());

    // 4. Rollback protection (equal/lower version, equal/lower seq, min_upgradable_version, channel mismatch).
    let state = ProductState {
        channel: CHANNEL_STABLE.into(),
        installed_version: Some("0.3.0+4".into()),
        high_water_seq: 10,
        high_water_version: Some("0.3.0+4".into()),
        last_verified_unix: now,
        failed_version: None,
    };
    // Equal version & seq -> rejected.
    assert!(
        verify_manifest(
            &root_v1,
            Some(&state),
            &valid,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            now,
            VerifyMode::Update
        )
        .is_err()
    );
    // Higher version but same seq=10 -> rejected.
    let same_seq = create_dummy_link_release(
        &tmp.path().join("same-seq"),
        &k1,
        "0.3.0+5",
        10,
        1,
        now - 10,
        now + 86_400,
        b"bflink-v5",
        b"bfmoe-v5",
    )?;
    assert!(
        verify_manifest(
            &root_v1,
            Some(&state),
            &same_seq,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            now,
            VerifyMode::Update
        )
        .is_err()
    );
    // min_upgradable_version higher than installed -> rejected.
    let mut too_new_min = same_seq.signed.clone();
    too_new_min.release_seq = 11;
    too_new_min.min_upgradable_version = Some("0.3.0+5".into());
    let too_new_min = ManifestV2::sign(&k1, too_new_min)?;
    assert!(
        verify_manifest(
            &root_v1,
            Some(&state),
            &too_new_min,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            now,
            VerifyMode::Update
        )
        .is_err()
    );

    // 5. Freeze protection (expired manifest, future issued_at, system clock rollback below last_verified_unix).
    let expired = create_dummy_link_release(
        &tmp.path().join("expired"),
        &k1,
        "0.3.0+5",
        11,
        1,
        now - 2000,
        now - 10,
        b"bflink-v5",
        b"bfmoe-v5",
    )?;
    assert!(
        verify_manifest(
            &root_v1,
            Some(&state),
            &expired,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            now,
            VerifyMode::Update
        )
        .unwrap_err()
        .to_string()
        .contains("manifest_expired")
    );
    // Rolling system clock backwards to `now - 500` must STILL reject expired manifest due to last_verified_unix = now!
    assert!(
        verify_manifest(
            &root_v1,
            Some(&state),
            &expired,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            now - 500,
            VerifyMode::Update
        )
        .is_err()
    );
    // Future issued_at beyond 300s clock skew grace -> rejected.
    let future_m = create_dummy_link_release(
        &tmp.path().join("future"),
        &k1,
        "0.3.0+5",
        11,
        1,
        now + 1000,
        now + 86_400,
        b"bflink-v5",
        b"bfmoe-v5",
    )?;
    assert!(
        verify_manifest(
            &root_v1,
            None,
            &future_m,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            now,
            VerifyMode::Install
        )
        .is_err()
    );

    // 6. Root rotation v1 -> v2 (signed by K1 + K2, revoking K1).
    let k1_id = key_id_from_public(k1.public_key().as_ref());
    let k2_id = key_id_from_public(k2.public_key().as_ref());
    let signed_root_v2 = SignedRoot {
        root_version: 2,
        issued_at_unix: now - 10,
        expires_at_unix: now + 86_400 * 365,
        threshold: 1,
        keys: vec![RootKey {
            key_id: k2_id.clone(),
            alg: "ed25519".into(),
            public: code(k2.public_key().as_ref()),
            products: vec![PRODUCT_ONEPC.into(), PRODUCT_LINK.into()],
        }],
        revoked_key_ids: vec![k1_id.clone()],
    };
    // Missing K1 signature -> rejected.
    let bad_root_no_k1 = RootV2::sign(&[&k2], signed_root_v2.clone())?;
    assert!(verify_root_upgrade(&root_v1, &bad_root_no_k1, now).is_err());
    // Skipped version (v1 -> v3) -> rejected.
    let mut skipped = signed_root_v2.clone();
    skipped.root_version = 3;
    let bad_root_skip = RootV2::sign(&[&k1, &k2], skipped)?;
    assert!(verify_root_upgrade(&root_v1, &bad_root_skip, now).is_err());
    // Valid v1 -> v2 signed by K1 + K2 -> accepted.
    let root_v2 = RootV2::sign(&[&k1, &k2], signed_root_v2)?;
    verify_root_upgrade(&root_v1, &root_v2, now)?;

    // After rotation: K1 manifest rejected, K2 manifest accepted!
    assert!(
        verify_manifest(
            &root_v2,
            None,
            &valid,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            now,
            VerifyMode::Install
        )
        .is_err()
    );
    let k2_manifest = create_dummy_link_release(
        &tmp.path().join("rel-k2"),
        &k2,
        "0.3.0+5",
        11,
        2,
        now - 10,
        now + 86_400 * 90,
        b"bflink-v5-bin",
        b"bfmoe-v5-bin",
    )?;
    verify_manifest(
        &root_v2,
        Some(&state),
        &k2_manifest,
        PRODUCT_LINK,
        CHANNEL_STABLE,
        now,
        VerifyMode::Update,
    )?;

    // 7. Multi-file transactional directory replacement + rollback on ready_check failure.
    let install_dir = tmp.path().join("install-link");
    stage_and_replace_dir(&install_dir, &rel_dir, &valid, |_| Ok(()))?;
    assert_eq!(fs::read(install_dir.join("bflink.exe"))?, b"bflink-v4-bin");
    assert_eq!(fs::read(install_dir.join("bfmoe.exe"))?, b"bfmoe-v4-bin");
    assert!(!install_dir.join(".update-tx.json").exists());

    // Simulate failed startup on v5 -> must restore v4 atomically!
    let rel_v5_dir = tmp.path().join("rel-k2");
    assert!(
        stage_and_replace_dir(&install_dir, &rel_v5_dir, &k2_manifest, |dir| {
            assert_eq!(fs::read(dir.join("bflink.exe"))?, b"bflink-v5-bin");
            anyhow::bail!("simulated crash on startup")
        })
        .is_err()
    );
    assert_eq!(fs::read(install_dir.join("bflink.exe"))?, b"bflink-v4-bin");
    assert_eq!(fs::read(install_dir.join("bfmoe.exe"))?, b"bfmoe-v4-bin");
    assert!(!install_dir.join(".update-tx.json").exists());

    // Succeeding ready_check applies v5 cleanly.
    stage_and_replace_dir(&install_dir, &rel_v5_dir, &k2_manifest, |_| Ok(()))?;
    assert_eq!(fs::read(install_dir.join("bflink.exe"))?, b"bflink-v5-bin");
    assert_eq!(fs::read(install_dir.join("bfmoe.exe"))?, b"bfmoe-v5-bin");
    Ok(())
}

#[test]
fn update_v2_relay_and_deploy_loopback() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let k1 = gen_key();
    let k2 = gen_key();
    let root_v1 = make_root_v1(&k1);
    let now = unix_now();

    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    a.updates
        .cache
        .lock()
        .unwrap()
        .set_root_for_bootstrap(root_v1.clone())?;
    b.updates
        .cache
        .lock()
        .unwrap()
        .set_root_for_bootstrap(root_v1.clone())?;

    // Import signed multi-file blackfox-link v0.3.0+4 into A's cache.
    let rel4 = tmp.path().join("link-0.3.0+4");
    let m4 = create_dummy_link_release(
        &rel4,
        &k1,
        "0.3.0+4",
        10,
        1,
        now - 60,
        now + 86_400 * 90,
        &vec![0xAB; 130_000],
        &vec![0xCD; 70_000],
    )?;
    a.updates
        .cache
        .lock()
        .unwrap()
        .import_package(&m4, &rel4, now)?;

    let pa = Peer {
        addr: a.id.addr,
        key: a.id.key(),
    };
    let pb = Peer {
        addr: b.id.addr,
        key: b.id.key(),
    };

    // Untrusted node B cannot fetch over \xffUP2.
    assert!(
        b.fetch_v2_product(
            pa,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            None,
            VerifyMode::CacheOnly,
            None,
            now
        )
        .is_err()
    );

    // Pair A <-> B bidirectionally with Access::Full.
    pair_nodes(&a, &b, Access::Full)?;
    pair_nodes(&b, &a, Access::Full)?;

    // B fetches blackfox-link v0.3.0+4 from A over \xffUP2!
    let fetched = b
        .fetch_v2_product(
            pa,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            None,
            VerifyMode::CacheOnly,
            None,
            now,
        )?
        .context("expected package from A")?;
    assert_eq!(fetched.signed.version, "0.3.0+4");
    let b_files = b
        .updates
        .cache
        .lock()
        .unwrap()
        .files_dir(PRODUCT_LINK, CHANNEL_STABLE);
    assert_eq!(fs::read(b_files.join("bflink.exe"))?, vec![0xAB; 130_000]);
    assert_eq!(fs::read(b_files.join("bfmoe.exe"))?, vec![0xCD; 70_000]);
    assert_eq!(
        fs::read(b_files.join("docs").join("CLUSTER.md"))?,
        b"# Cluster docs\n"
    );

    // Root rotation propagation over \xffUP2: A rotates root v1 -> v2 (K2) and imports v0.3.0+5 (same bfmoe.exe for delta_skip!).
    let k1_id = key_id_from_public(k1.public_key().as_ref());
    let k2_id = key_id_from_public(k2.public_key().as_ref());
    let root_v2 = RootV2::sign(
        &[&k1, &k2],
        SignedRoot {
            root_version: 2,
            issued_at_unix: now - 10,
            expires_at_unix: now + 86_400 * 365,
            threshold: 1,
            keys: vec![RootKey {
                key_id: k2_id,
                alg: "ed25519".into(),
                public: code(k2.public_key().as_ref()),
                products: vec![PRODUCT_ONEPC.into(), PRODUCT_LINK.into()],
            }],
            revoked_key_ids: vec![k1_id],
        },
    )?;
    a.updates
        .cache
        .lock()
        .unwrap()
        .apply_root_upgrade(root_v2, now)?;

    let rel5 = tmp.path().join("link-0.3.0+5");
    let m5 = create_dummy_link_release(
        &rel5,
        &k2,
        "0.3.0+5",
        11,
        2,
        now - 10,
        now + 86_400 * 90,
        &vec![0xEF; 140_000],
        &vec![0xCD; 70_000], // unchanged -> reused via delta_skip!
    )?;
    a.updates
        .cache
        .lock()
        .unwrap()
        .import_package(&m5, &rel5, now)?;

    // B fetches v0.3.0+5 via \xffUP2, automatically syncing root v1 -> v2 and skipping unchanged bfmoe.exe!
    let fetched5 = b
        .fetch_v2_product(
            pa,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            None,
            VerifyMode::CacheOnly,
            None,
            now,
        )?
        .context("expected v0.3.0+5 from A")?;
    assert_eq!(fetched5.signed.version, "0.3.0+5");
    assert_eq!(b.updates.cache.lock().unwrap().root_version(), 2);
    assert_eq!(fs::read(b_files.join("bflink.exe"))?, vec![0xEF; 140_000]);

    // Test API POST /api/v1/devices/{b_id}/link/deploy (rejecting paths/URLs, requiring user prompt on install).
    let port_a = a.integration.port();
    let auth_a = format!("Bearer {}", a.integration.token);
    let b_id = code(&pb.key);
    a.set_allow_link_peer(pb.key, true)?;
    b.set_allow_link_self(true)?;

    // Reject URL in deploy request -> 400 BAD_REQUEST.
    let (st_url, _, _) = http_raw(
        port_a,
        "POST",
        &format!("/api/v1/devices/{b_id}/link/deploy"),
        &[("Authorization", &auth_a)],
        br#"{"action":"install","channel":"stable","url":"http://evil/link.zip"}"#,
    )?;
    assert_eq!(st_url, 400);

    // First deploy attempt: user rejects prompt on B -> job becomes rejected_by_user!
    let (st_d1, _, body_d1) = http_raw(
        port_a,
        "POST",
        &format!("/api/v1/devices/{b_id}/link/deploy"),
        &[("Authorization", &auth_a)],
        br#"{"action":"install","channel":"stable"}"#,
    )?;
    assert_eq!(st_d1, 202, "body={body_d1}");
    let job1_id = serde_json::from_str::<Value>(&body_d1)?["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let p_start = Instant::now();
    loop {
        if let Some(q) = b.prompts.lock().unwrap().pop_front() {
            q.answer.send(None).unwrap();
            break;
        }
        ensure!(
            p_start.elapsed() < Duration::from_secs(5),
            "no deploy prompt"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut job1 = Value::Null;
    while Instant::now() < deadline {
        let (_, _, bj) = http_raw(
            port_a,
            "GET",
            &format!("/api/v1/jobs/{job1_id}"),
            &[("Authorization", &auth_a)],
            &[],
        )?;
        job1 = serde_json::from_str(&bj)?;
        if job1["state"] == "rejected_by_user" {
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    assert_eq!(job1["state"], "rejected_by_user");
    assert!(!b.link_install_dir().join("bflink.exe").exists());

    // Clear deploy rate-limit for test and test POST /api/v1/jobs/{id}/cancel while awaiting user approval!
    a.integration.rate_limits.lock().unwrap().clear();
    let (st_dc, _, body_dc) = http_raw(
        port_a,
        "POST",
        &format!("/api/v1/devices/{b_id}/link/deploy"),
        &[("Authorization", &auth_a)],
        br#"{"action":"install","channel":"stable"}"#,
    )?;
    assert_eq!(st_dc, 202, "body={body_dc}");
    let job_cancel_id = serde_json::from_str::<Value>(&body_dc)?["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let p_cancel = Instant::now();
    loop {
        if !b.prompts.lock().unwrap().is_empty() {
            break;
        }
        ensure!(
            p_cancel.elapsed() < Duration::from_secs(5),
            "no cancel prompt"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let (st_can, _, body_can) = http_raw(
        port_a,
        "POST",
        &format!("/api/v1/jobs/{job_cancel_id}/cancel"),
        &[("Authorization", &auth_a)],
        &[],
    )?;
    assert_eq!(st_can, 200, "body={body_can}");
    assert_eq!(
        serde_json::from_str::<Value>(&body_can)?["state"],
        "cancelled"
    );
    // Reject the pending prompt on B so its handler thread finishes cleanly.
    if let Some(q) = b.prompts.lock().unwrap().pop_front() {
        let _ = q.answer.send(None);
    }

    // Clear deploy rate-limit for test and approve install prompt on B -> succeeds!
    a.integration.rate_limits.lock().unwrap().clear();
    let (st_d2, _, body_d2) = http_raw(
        port_a,
        "POST",
        &format!("/api/v1/devices/{b_id}/link/deploy"),
        &[("Authorization", &auth_a)],
        br#"{"action":"install","channel":"stable"}"#,
    )?;
    assert_eq!(st_d2, 202, "body={body_d2}");
    let job2_id = serde_json::from_str::<Value>(&body_d2)?["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let p_start2 = Instant::now();
    loop {
        if let Some(q) = b.prompts.lock().unwrap().pop_front() {
            q.answer.send(Some(Access::Full)).unwrap();
            break;
        }
        ensure!(
            p_start2.elapsed() < Duration::from_secs(5),
            "no deploy prompt 2"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let deadline2 = Instant::now() + Duration::from_secs(60);
    let mut job2 = Value::Null;
    while Instant::now() < deadline2 {
        let (_, _, bj) = http_raw(
            port_a,
            "GET",
            &format!("/api/v1/jobs/{job2_id}"),
            &[("Authorization", &auth_a)],
            &[],
        )?;
        job2 = serde_json::from_str(&bj)?;
        if matches!(job2["state"].as_str(), Some("succeeded" | "failed")) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(job2["state"], "succeeded", "job2={job2}");
    assert_eq!(job2["result"]["installed_version"], "0.3.0+5");
    assert_eq!(
        fs::read(b.link_install_dir().join("bflink.exe"))?,
        vec![0xEF; 140_000]
    );
    assert_eq!(
        fs::read(b.link_install_dir().join("bfmoe.exe"))?,
        vec![0xCD; 70_000]
    );
    assert_eq!(
        b.updates
            .cache
            .lock()
            .unwrap()
            .state()
            .products
            .get(PRODUCT_LINK)
            .and_then(|s| s.installed_version.as_deref()),
        Some("0.3.0+5")
    );

    // Revoking trust prevents further \xffUP2 fetches.
    a.forget(pb.key)?;
    assert!(
        b.fetch_v2_product(
            pa,
            PRODUCT_LINK,
            CHANNEL_STABLE,
            None,
            VerifyMode::CacheOnly,
            None,
            now
        )
        .is_err()
    );

    a.shutdown();
    b.shutdown();
    Ok(())
}
