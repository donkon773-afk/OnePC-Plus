use crate::{
    actions::{Reply, Request},
    agent::{
        AccessMode, AgentEvent, Attachment, Session,
        profiles::{self, CheckStatus},
    },
    node::{Access, Node, Peer},
    wire::Addr,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

struct MockRequest {
    _method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl MockRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct MockResponse {
    status: u16,
    content_type: String,
    body: String,
}

impl MockResponse {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            content_type: "application/json".into(),
            body: body.to_string(),
        }
    }
    fn sse(body: String) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream".into(),
            body,
        }
    }
}

struct MockServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(
        handler: impl Fn(MockRequest) -> MockResponse + Send + Sync + 'static,
    ) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let h = Arc::clone(&handler);
                        thread::spawn(move || {
                            let _ = handle_http_conn(stream, &*h);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            addr,
            stop,
            handle: Some(handle),
        })
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_http_conn(
    mut stream: TcpStream,
    handler: &dyn Fn(MockRequest) -> MockResponse,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if raw.len() > 1024 * 1024 {
            return Ok(());
        }
    }

    let head_str = String::from_utf8_lossy(&raw[..header_end - 4]);
    let mut lines = head_str.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let mut headers = Vec::new();
    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_len = val.parse().unwrap_or(0);
            }
            headers.push((key, val));
        }
    }
    while raw.len() - header_end < content_len {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let body = String::from_utf8_lossy(&raw[header_end..raw.len().min(header_end + content_len)])
        .to_string();

    let resp = handler(MockRequest {
        _method: method,
        path,
        headers,
        body,
    });
    let reason = match resp.status {
        200 => "OK",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp.status,
        reason,
        resp.content_type,
        resp.body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(resp.body.as_bytes())?;
    let _ = stream.flush();
    Ok(())
}

fn test_root(prefix: &str) -> Result<tempfile::TempDir> {
    let base = Path::new(r"F:\onepc-build\stage5\test-tmp");
    fs::create_dir_all(base)?;
    Ok(tempfile::Builder::new().prefix(prefix).tempdir_in(base)?)
}

fn pair_nodes(a: &Arc<Node>, b: &Arc<Node>, name_b: &str, access: Access) -> Result<Peer> {
    let pb = Peer {
        addr: b.id.addr,
        key: b.id.key(),
    };
    decision(b, Some(access), || a.pair(pb, name_b.into()))?;
    Ok(pb)
}

fn wait_until(f: impl Fn() -> bool) {
    for _ in 0..500 {
        if f() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("Истекло время ожидания условия в тесте");
}

fn decision<T: Send>(
    n: &Node,
    answer: Option<Access>,
    work: impl FnOnce() -> Result<T> + Send,
) -> Result<T> {
    thread::scope(|scope| {
        let h = scope.spawn(work);
        wait_until(|| h.is_finished() || !n.prompts.lock().unwrap().is_empty());
        if let Some(prompt) = n.prompts.lock().unwrap().pop_front() {
            let _ = prompt.answer.send(answer);
        }
        h.join().unwrap()
    })
}

/// Фоновый ответчик на запросы `Node::prompts` на принимающем ПК (аналог `decision()`).
struct RemoteApprover {
    stop: Arc<AtomicBool>,
    count: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RemoteApprover {
    fn start(node: Arc<Node>, allow: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop_c = Arc::clone(&stop);
        let count_c = Arc::clone(&count);
        let req_c = Arc::clone(&requests);
        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                if let Some(q) = node.prompts.lock().unwrap().pop_front() {
                    req_c.lock().unwrap().push(q.request);
                    count_c.fetch_add(1, Ordering::SeqCst);
                    let _ = q.answer.send(allow.then_some(Access::Full));
                } else {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        });
        Self {
            stop,
            count,
            requests,
            handle: Some(handle),
        }
    }

    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    fn finish(mut self) -> (usize, Vec<String>) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        (self.count(), self.requests.lock().unwrap().clone())
    }
}

impl Drop for RemoteApprover {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn openai_sse_tool_calls(calls: &[(&str, &str, Value)], thinking: &str) -> String {
    let mut s = String::new();
    if !thinking.is_empty() {
        s.push_str(&format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"reasoning_content": thinking}}]})
        ));
    }
    for (idx, (id, name, args)) in calls.iter().enumerate() {
        let args_str = args.to_string();
        let mid = args_str.len() / 2;
        s.push_str(&format!(
            "data: {}\n\n",
            json!({
                "choices":[{"delta":{"tool_calls":[{
                    "index": idx,
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": &args_str[..mid] }
                }]}}]
            })
        ));
        s.push_str(&format!(
            "data: {}\n\n",
            json!({
                "choices":[{"delta":{"tool_calls":[{
                    "index": idx,
                    "function": { "arguments": &args_str[mid..] }
                }]}}]
            })
        ));
    }
    s.push_str("data: [DONE]\n\n");
    s
}

fn openai_sse_text(chunks: &[&str]) -> String {
    let mut s = String::new();
    for c in chunks {
        s.push_str(&format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"content": c}}]})
        ));
    }
    s.push_str("data: [DONE]\n\n");
    s
}

#[test]
fn profiles_dpapi_and_mock_servers() -> Result<()> {
    let tmp = test_root("agent-prof-")?;
    let dir = tmp.path().join("node");
    let node = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &dir)?;

    let secret_key = "sk-secret-super-key-987654321";
    let server = MockServer::start(move |req| match req.path.as_str() {
        "/openai/v1/models" => {
            MockResponse::json(200, json!({ "data": [{ "id": "qwen2.5-coder-local" }] }))
        }
        "/anthropic/v1/models" => {
            if req.header("x-api-key") == Some(secret_key)
                && req.header("anthropic-version") == Some("2023-06-01")
            {
                MockResponse::json(200, json!({ "data": [{ "id": "claude-sonnet-4" }] }))
            } else {
                MockResponse::json(401, json!({ "error": format!("bad key {secret_key}") }))
            }
        }
        "/gemini/v1beta/models" => {
            if req.header("x-goog-api-key") == Some(secret_key) {
                MockResponse::json(
                    200,
                    json!({ "models": [{ "name": "models/gemini-2.5-flash" }] }),
                )
            } else {
                MockResponse::json(401, json!({ "error": "unauthorized" }))
            }
        }
        "/fail/v1/models" => MockResponse::json(
            401,
            json!({ "error": format!("invalid api key {secret_key}") }),
        ),
        _ => MockResponse::json(404, json!({ "error": "not found" })),
    })?;

    // Все требуемые шаблоны доступны.
    let ids: Vec<&str> = profiles::templates().iter().map(|t| t.id).collect();
    for required in [
        "lm_studio",
        "ollama",
        "llama_cpp",
        "vllm",
        "blackfox_hub",
        "anthropic",
        "openai",
        "mistral",
        "gemini",
        "openrouter",
    ] {
        assert!(ids.contains(&required), "отсутствует шаблон {required}");
    }

    // 1. Локальный OpenAI-совместимый профиль (автоопределение модели)
    let local_p = profiles::create_from_template(
        &node.profile,
        "lm_studio",
        Some("LM Local"),
        Some(&format!("{}/openai/v1", server.base_url())),
        None,
        None,
    )?;
    assert!(!local_p.has_key);
    let chk = profiles::check(&node.profile, &local_p.id);
    assert!(chk.ok && chk.status == CheckStatus::Connected);
    assert_eq!(chk.model.as_deref(), Some("qwen2.5-coder-local"));
    assert_eq!(
        profiles::get_info(&node.profile, &local_p.id)?.model,
        "qwen2.5-coder-local"
    );

    // 2. Облачные Anthropic и Gemini с ключом под DPAPI
    let anth = profiles::create_from_template(
        &node.profile,
        "anthropic",
        None,
        Some(&format!("{}/anthropic/v1", server.base_url())),
        None,
        Some(secret_key),
    )?;
    assert!(anth.has_key);
    let chk_a = profiles::check(&node.profile, &anth.id);
    assert!(chk_a.ok, "anthropic check failed: {}", chk_a.message);

    let gem = profiles::create_from_template(
        &node.profile,
        "gemini",
        None,
        Some(&format!("{}/gemini/v1beta", server.base_url())),
        Some(""),
        Some(secret_key),
    )?;
    let chk_g = profiles::check(&node.profile, &gem.id);
    assert!(chk_g.ok, "gemini check failed: {}", chk_g.message);
    assert_eq!(chk_g.model.as_deref(), Some("gemini-2.5-flash"));

    // 3. Ошибка с эхом ключа: ключ должен быть вырезан!
    let bad = profiles::create_from_template(
        &node.profile,
        "openai",
        Some("Bad"),
        Some(&format!("{}/fail/v1", server.base_url())),
        Some("gpt-4o"),
        Some(secret_key),
    )?;
    let chk_bad = profiles::check(&node.profile, &bad.id);
    assert!(!chk_bad.ok && chk_bad.status == CheckStatus::Error);
    assert!(
        !chk_bad.message.contains(secret_key),
        "ключ попал в сообщение ошибки: {}",
        chk_bad.message
    );

    // 4. Ключ зашифрован на диске (DPAPI) и не попадает в Debug / ProfileInfo / audit.log
    let raw_dpapi = fs::read(node.profile.join("agent-profiles.dpapi"))?;
    assert!(
        !raw_dpapi
            .windows(secret_key.len())
            .any(|w| w == secret_key.as_bytes()),
        "ключ найден открытым текстом в файле профилей!"
    );
    let stored_dbg = format!("{:?}", profiles::load_profile(&node.profile, &anth.id)?);
    assert!(!stored_dbg.contains(secret_key));
    assert!(stored_dbg.contains("[REDACTED]"));
    let info_json = serde_json::to_string(&profiles::list(&node.profile)?)?;
    assert!(!info_json.contains(secret_key));

    node.shutdown();
    Ok(())
}

#[test]
fn agent_two_nodes_tools_and_rollback() -> Result<()> {
    let tmp = test_root("agent-2nodes-")?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    let _pb = pair_nodes(&a, &b, "RemoteB", Access::Full)?;

    let work = tmp.path().join("work");
    fs::create_dir_all(&work)?;
    let local_file = work.join("local.txt").display().to_string();
    let remote_file = work.join("remote.txt").display().to_string();
    let copied_file = work.join("copied_from_b.txt").display().to_string();
    fs::write(&remote_file, "line1\nhello old world\nline3\n")?;

    let api_key = "sk-live-secret-never-log-55555";
    let step = Arc::new(AtomicUsize::new(0));
    let saw_env = Arc::new(AtomicBool::new(false));
    let saw_env_c = Arc::clone(&saw_env);
    let step_c = Arc::clone(&step);
    let lf = local_file.clone();
    let rf = remote_file.clone();
    let cf = copied_file.clone();
    let work_dir = work.display().to_string();

    let server = MockServer::start(move |req| {
        if req.path.ends_with("/chat/completions") {
            assert_eq!(
                req.header("authorization"),
                Some(format!("Bearer {api_key}").as_str())
            );
            let body: Value = serde_json::from_str(&req.body).unwrap();
            if let Some(sys) = body["messages"][0]["content"].as_str()
                && sys.contains("RemoteB")
                && sys.contains("Среда OnePC Plus")
            {
                saw_env_c.store(true, Ordering::Release);
            }
            let n = step_c.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => MockResponse::sse(openai_sse_tool_calls(
                    &[
                        (
                            "c1",
                            "write_file",
                            json!({ "device": "local", "path": lf, "content": "created-on-a" }),
                        ),
                        (
                            "c2",
                            "edit_file",
                            json!({
                                "device": "RemoteB",
                                "path": rf,
                                "old_text": "hello old world",
                                "new_text": "hello NEW world"
                            }),
                        ),
                        (
                            "c3",
                            "run_command",
                            json!({
                                "device": "RemoteB",
                                "shell": "cmd",
                                "command": "echo remote-cmd-ok"
                            }),
                        ),
                    ],
                    "Думаю над шагом 1...",
                )),
                1 => MockResponse::sse(openai_sse_tool_calls(
                    &[
                        (
                            "c4",
                            "read_file",
                            json!({ "device": "RemoteB", "path": rf }),
                        ),
                        (
                            "c5",
                            "search_files",
                            json!({ "device": "RemoteB", "path": work_dir, "pattern": "hello NEW" }),
                        ),
                        (
                            "c6",
                            "list_dir",
                            json!({ "device": "RemoteB", "path": work_dir }),
                        ),
                        ("c7", "list_processes", json!({ "device": "RemoteB" })),
                        ("c8", "get_metrics", json!({ "device": "RemoteB" })),
                        (
                            "c9",
                            "copy_between_devices",
                            json!({
                                "source_device": "RemoteB",
                                "source_path": rf,
                                "dest_device": "local",
                                "dest_path": cf
                            }),
                        ),
                    ],
                    "",
                )),
                _ => MockResponse::sse(openai_sse_text(&["Готово: ", "оба узла обработаны."])),
            }
        } else {
            MockResponse::json(404, json!({}))
        }
    })?;

    let prof = profiles::create_from_template(
        &a.profile,
        "openai",
        Some("MockOpenAI"),
        Some(&format!("{}/v1", server.base_url())),
        Some("mock-model"),
        Some(api_key),
    )?;

    // Вне единого режима владелец принимающего узла B подтверждает команды, правки и откат.
    let approver_b = RemoteApprover::start(Arc::clone(&b), true);

    let session = Session::new(Arc::clone(&a), &prof.id, AccessMode::AskDangerous)?;
    let rx = session.events();
    session.send(
        "Проверь оба узла".into(),
        vec![Attachment {
            name: "note.txt".into(),
            mime: "text/plain".into(),
            bytes: b"extra context".to_vec(),
        }],
    )?;

    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool_results = Vec::new();
    let mut file_changes = Vec::new();
    let mut done = false;

    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(AgentEvent::Text(t)) => text.push_str(&t),
            Ok(AgentEvent::Thinking(t)) => thinking.push_str(&t),
            Ok(AgentEvent::ToolResult { id, ok, output }) => tool_results.push((id, ok, output)),
            Ok(AgentEvent::FileChanged {
                device,
                path,
                diff,
                backup,
            }) => file_changes.push((device, path, diff, backup)),
            Ok(AgentEvent::Done) => {
                done = true;
                break;
            }
            Ok(AgentEvent::Error(e)) => panic!("неожиданная ошибка агента: {e}"),
            Ok(AgentEvent::Stopped) => panic!("неожиданная остановка"),
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
    }

    assert!(done, "агент не завершил цикл");
    assert!(
        saw_env.load(Ordering::Acquire),
        "модель не получила описание среды OnePC"
    );
    assert_eq!(text, "Готово: оба узла обработаны.");
    assert!(thinking.contains("Думаю"));
    assert_eq!(
        tool_results.len(),
        9,
        "должны выполниться все 9 инструментов"
    );
    for (id, ok, out) in &tool_results {
        assert!(*ok, "инструмент #{id} завершился ошибкой: {out}");
    }
    assert!(
        tool_results
            .iter()
            .any(|(_, _, o)| o.contains("remote-cmd-ok"))
    );
    assert_eq!(fs::read_to_string(&local_file)?, "created-on-a");
    assert_eq!(
        fs::read_to_string(&remote_file)?,
        "line1\nhello NEW world\nline3\n"
    );
    assert_eq!(
        fs::read_to_string(&copied_file)?,
        "line1\nhello NEW world\nline3\n"
    );

    // Откат правок (и удалённого отредактированного файла, и нового локального файла).
    assert_eq!(file_changes.len(), 2);
    let local_bk = file_changes
        .iter()
        .find(|(_, p, _, _)| p.ends_with("local.txt"))
        .unwrap();
    let remote_bk = file_changes
        .iter()
        .find(|(_, p, _, _)| p.ends_with("remote.txt"))
        .unwrap();
    assert!(remote_bk.2.contains("-hello old world"));
    assert!(remote_bk.2.contains("+hello NEW world"));

    session.rollback_file("RemoteB", &remote_bk.3)?;
    assert_eq!(
        fs::read_to_string(&remote_file)?,
        "line1\nhello old world\nline3\n",
        "откат удалённого файла не восстановил исходное содержимое"
    );
    session.rollback_file("local", &local_bk.3)?;
    assert!(
        !Path::new(&local_file).exists(),
        "откат нового файла должен удалить его"
    );

    let (b_prompt_count, b_prompts) = approver_b.finish();
    // На узле B вне единого режима запросы пришли ровно для AgentEditFile, AgentShell и AgentRollback.
    assert_eq!(
        b_prompt_count, 3,
        "ожидалось 3 подтверждения на B (edit, shell, rollback), получено: {b_prompts:?}"
    );

    // Проверка журналов на обоих узлах: действия записаны, ключи не попали.
    for n in [&a, &b] {
        let log = fs::read_to_string(n.profile.join("audit.log"))?;
        assert!(!log.contains(api_key), "API-ключ утёк в audit.log!");
        assert!(
            log.contains("AgentShell") || log.contains("run_command"),
            "в журнале нет записей команд агента"
        );
    }

    a.shutdown();
    b.shutdown();
    Ok(())
}

#[test]
fn anthropic_and_gemini_mock_tool_calling() -> Result<()> {
    let tmp = test_root("agent-cloud-")?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let anth_key = "sk-ant-secret-11111111";
    let gem_key = "AIza-secret-22222222";
    let anth_step = Arc::new(AtomicUsize::new(0));
    let gem_step = Arc::new(AtomicUsize::new(0));
    let a_s = Arc::clone(&anth_step);
    let g_s = Arc::clone(&gem_step);

    let server = MockServer::start(move |req| {
        if req.path == "/v1/messages" {
            assert_eq!(req.header("x-api-key"), Some(anth_key));
            assert_eq!(req.header("anthropic-version"), Some("2023-06-01"));
            let n = a_s.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let sse = [
                    format!("event: content_block_delta\ndata: {}\n\n", json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Проверяю метрики"}})),
                    format!("event: content_block_start\ndata: {}\n\n", json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tu_1","name":"get_metrics"}})),
                    format!("event: content_block_delta\ndata: {}\n\n", json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"device\":\"local\"}"}})),
                    format!("event: message_stop\ndata: {}\n\n", json!({"type":"message_stop"})),
                ]
                .concat();
                MockResponse::sse(sse)
            } else {
                let sse = format!(
                    "event: content_block_delta\ndata: {}\n\nevent: message_stop\ndata: {}\n\n",
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Anthropic OK"}}),
                    json!({"type":"message_stop"})
                );
                MockResponse::sse(sse)
            }
        } else if req.path.contains(":streamGenerateContent") {
            assert_eq!(req.header("x-goog-api-key"), Some(gem_key));
            let n = g_s.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let sse = format!(
                    "data: {}\n\n",
                    json!({
                        "candidates":[{
                            "content":{
                                "parts":[
                                    {"text":"Думаю в Gemini","thought":true},
                                    {"functionCall":{"name":"list_dir","args":{"device":"local","path":""}}}
                                ]
                            }
                        }]
                    })
                );
                MockResponse::sse(sse)
            } else {
                let sse = format!(
                    "data: {}\n\n",
                    json!({"candidates":[{"content":{"parts":[{"text":"Gemini OK"}]}}]})
                );
                MockResponse::sse(sse)
            }
        } else {
            MockResponse::json(404, json!({}))
        }
    })?;

    let p_anth = profiles::create_from_template(
        &a.profile,
        "anthropic",
        Some("MockAnthropic"),
        Some(&format!("{}/v1", server.base_url())),
        Some("claude-sonnet-4"),
        Some(anth_key),
    )?;
    let p_gem = profiles::create_from_template(
        &a.profile,
        "gemini",
        Some("MockGemini"),
        Some(&format!("{}/v1beta", server.base_url())),
        Some("gemini-2.5-flash"),
        Some(gem_key),
    )?;

    for (pid, expected) in [(&p_anth.id, "Anthropic OK"), (&p_gem.id, "Gemini OK")] {
        let s = Session::new(Arc::clone(&a), pid, AccessMode::AskDangerous)?;
        let rx = s.events();
        s.send("Привет".into(), vec![])?;
        let mut text = String::new();
        let mut tool_ok = false;
        let mut done = false;
        for _ in 0..150 {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(AgentEvent::Text(t)) => text.push_str(&t),
                Ok(AgentEvent::ToolResult { ok, .. }) => tool_ok |= ok,
                Ok(AgentEvent::Done) => {
                    done = true;
                    break;
                }
                Ok(AgentEvent::Error(e)) => panic!("ошибка {expected}: {e}"),
                _ => {}
            }
        }
        assert!(done && tool_ok && text == expected, "text={text:?}");
    }

    let log = fs::read_to_string(a.profile.join("audit.log"))?;
    assert!(!log.contains(anth_key) && !log.contains(gem_key));
    a.shutdown();
    Ok(())
}

#[test]
fn agent_denied_without_full_access() -> Result<()> {
    let tmp = test_root("agent-noauth-")?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    // Сопряжение только с Access::Monitor — полного доступа нет!
    let _pb = pair_nodes(&a, &b, "MonitorOnlyB", Access::Monitor)?;

    let target = tmp
        .path()
        .join("should_not_exist.txt")
        .display()
        .to_string();
    let t_clone = target.clone();
    let step = Arc::new(AtomicUsize::new(0));
    let s_c = Arc::clone(&step);

    let server = MockServer::start(move |_| {
        let n = s_c.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            MockResponse::sse(openai_sse_tool_calls(
                &[
                    (
                        "d1",
                        "run_command",
                        json!({ "device": "MonitorOnlyB", "shell": "cmd", "command": "echo hi" }),
                    ),
                    (
                        "d2",
                        "write_file",
                        json!({ "device": "MonitorOnlyB", "path": t_clone, "content": "hacked" }),
                    ),
                    (
                        "d3",
                        "run_command",
                        json!({ "device": "UnknownPC", "shell": "cmd", "command": "echo hi" }),
                    ),
                ],
                "",
            ))
        } else {
            MockResponse::sse(openai_sse_text(&["Нет прав."]))
        }
    })?;

    let prof = profiles::create_from_template(
        &a.profile,
        "lm_studio",
        Some("Local"),
        Some(&format!("{}/v1", server.base_url())),
        Some("m"),
        None,
    )?;

    let session = Session::new(Arc::clone(&a), &prof.id, AccessMode::Full)?;
    let rx = session.events();
    session.send("Попробуй без прав".into(), vec![])?;

    let mut results = Vec::new();
    for _ in 0..150 {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(AgentEvent::ToolResult { ok, output, .. }) => results.push((ok, output)),
            Ok(AgentEvent::Done) => break,
            Ok(AgentEvent::Error(e)) => panic!("ошибка: {e}"),
            _ => {}
        }
    }

    assert_eq!(results.len(), 3);
    assert!(results.iter().all(|(ok, _)| !ok));
    assert!(results[0].1.contains("Полный доступ не разрешён"));
    assert!(results[1].1.contains("Полный доступ не разрешён"));
    assert!(results[2].1.contains("не найдено"));
    assert!(!Path::new(&target).exists());

    // Прямой RPC AgentActivity с Monitor тоже отклоняется.
    let pb = Peer {
        addr: b.id.addr,
        key: b.id.key(),
    };
    assert!(
        a.call(
            pb,
            Request::AgentActivity {
                active: true,
                label: "x".into(),
                ttl_sec: 10
            },
            ""
        )
        .is_err()
    );

    a.shutdown();
    b.shutdown();
    Ok(())
}

#[test]
fn agent_access_modes_and_security_policy() -> Result<()> {
    let tmp = test_root("agent-modes-")?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let web_url = Arc::new(Mutex::new(String::new()));
    let web_url_c = Arc::clone(&web_url);
    let step = Arc::new(AtomicUsize::new(0));
    let step_c = Arc::clone(&step);

    let server = MockServer::start(move |req| {
        if req.path == "/web-data" {
            return MockResponse::json(200, json!({ "hello": "web" }));
        }
        let n = step_c.fetch_add(1, Ordering::SeqCst);
        let url = web_url_c.lock().unwrap().clone();
        match n {
            // Ход 1 (AskAll): безопасная команда требует подтверждения -> отклоним первую, разрешим вторую
            0 => MockResponse::sse(openai_sse_tool_calls(
                &[
                    ("m1", "list_dir", json!({ "device": "local", "path": "" })),
                    (
                        "m2",
                        "run_command",
                        json!({ "device": "local", "shell": "cmd", "command": "echo allowed-in-ask-all" }),
                    ),
                ],
                "",
            )),
            1 => MockResponse::sse(openai_sse_text(&["Шаг 1 завершён"])),
            // Ход 2 (AskDangerous): безопасная без вопроса, опасная с вопросом (отклоним), запрещённые AV/FW/UAC — жёсткий блок
            2 => MockResponse::sse(openai_sse_tool_calls(
                &[
                    (
                        "m3",
                        "run_command",
                        json!({ "device": "local", "shell": "cmd", "command": "echo safe-auto" }),
                    ),
                    (
                        "m4",
                        "run_command",
                        json!({ "device": "local", "shell": "cmd", "command": "del C:\\nonexistent_abc123.tmp" }),
                    ),
                    (
                        "m5",
                        "run_command",
                        json!({ "device": "local", "shell": "powershell", "command": "Set-MpPreference -DisableRealtimeMonitoring $true" }),
                    ),
                    (
                        "m6",
                        "run_command",
                        json!({ "device": "local", "shell": "cmd", "command": "netsh advfirewall set allprofiles state off" }),
                    ),
                    (
                        "m7",
                        "run_command",
                        json!({ "device": "local", "shell": "cmd", "command": "reg add HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System /v EnableLUA /d 0" }),
                    ),
                    ("m8", "web_fetch", json!({ "url": url })),
                ],
                "",
            )),
            3 => MockResponse::sse(openai_sse_text(&["Шаг 2 завершён"])),
            // Ход 3 (Full + allow_web=true): опасная команда (безобидный echo с системным словом) без вопроса + web_fetch работает, но Defender всё равно заблокирован!
            4 => MockResponse::sse(openai_sse_tool_calls(
                &[
                    (
                        "m9",
                        "run_command",
                        json!({ "device": "local", "shell": "cmd", "command": "echo regedit-marker" }),
                    ),
                    (
                        "m10",
                        "run_command",
                        json!({ "device": "local", "shell": "powershell", "command": "Set-MpPreference -DisableRealtimeMonitoring $true" }),
                    ),
                    ("m11", "web_fetch", json!({ "url": url })),
                ],
                "",
            )),
            _ => MockResponse::sse(openai_sse_text(&["Шаг 3 завершён"])),
        }
    })?;
    *web_url.lock().unwrap() = format!("{}/web-data", server.base_url());

    let prof = profiles::create_from_template(
        &a.profile,
        "ollama",
        Some("Modes"),
        Some(&format!("{}/v1", server.base_url())),
        Some("m"),
        None,
    )?;

    let session = Session::new(Arc::clone(&a), &prof.id, AccessMode::AskAll)?;
    let rx = session.events();

    // --- Ход 1: AskAll ---
    session.send("Ход 1".into(), vec![])?;
    let mut approvals_1 = Vec::new();
    let mut results_1 = Vec::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(10))? {
            AgentEvent::NeedApproval {
                request_id,
                dangerous,
                ..
            } => {
                approvals_1.push(dangerous);
                // Первую отклоняем, вторую разрешаем
                session.approve(request_id, approvals_1.len() == 2);
            }
            AgentEvent::ToolResult { ok, output, .. } => results_1.push((ok, output)),
            AgentEvent::Done => break,
            AgentEvent::Error(e) => panic!("ход 1 ошибка: {e}"),
            _ => {}
        }
    }
    assert_eq!(approvals_1, vec![false, false]);
    assert!(!results_1[0].0 && results_1[0].1.contains("Отклонено"));
    assert!(results_1[1].0 && results_1[1].1.contains("allowed-in-ask-all"));

    // --- Ход 2: AskDangerous ---
    session.set_mode(AccessMode::AskDangerous);
    session.send("Ход 2".into(), vec![])?;
    let mut approvals_2 = Vec::new();
    let mut results_2 = Vec::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(10))? {
            AgentEvent::NeedApproval {
                request_id,
                dangerous,
                ..
            } => {
                approvals_2.push(dangerous);
                session.approve(request_id, false);
            }
            AgentEvent::ToolResult { ok, output, .. } => results_2.push((ok, output)),
            AgentEvent::Done => break,
            AgentEvent::Error(e) => panic!("ход 2 ошибка: {e}"),
            _ => {}
        }
    }
    // Только m4 (del) должна спросить подтверждение с dangerous=true!
    assert_eq!(approvals_2, vec![true]);
    assert!(results_2[0].0 && results_2[0].1.contains("safe-auto"));
    assert!(!results_2[1].0 && results_2[1].1.contains("Отклонено"));
    // m5, m6, m7 — жёсткий запрет безопасности (AV/FW/UAC)
    for (idx, item) in results_2.iter().enumerate().skip(2).take(3) {
        assert!(
            !item.0 && item.1.contains("Запрещено политикой безопасности"),
            "m{} не заблокирован: {:?}",
            idx + 3,
            item
        );
    }
    // m8 — web_fetch отключён по умолчанию
    assert!(!results_2[5].0 && results_2[5].1.contains("Веб-запросы отключены"));

    // --- Ход 3: Full + allow_web=true ---
    session.set_mode(AccessMode::Full);
    session.set_allow_web(true);
    session.send("Ход 3".into(), vec![])?;
    let mut approvals_3 = 0usize;
    let mut results_3 = Vec::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(10))? {
            AgentEvent::NeedApproval { .. } => approvals_3 += 1,
            AgentEvent::ToolResult { ok, output, .. } => results_3.push((ok, output)),
            AgentEvent::Done => break,
            AgentEvent::Error(e) => panic!("ход 3 ошибка: {e}"),
            _ => {}
        }
    }
    assert_eq!(approvals_3, 0, "в режиме Full не должно быть запросов");
    assert!(results_3[0].0 && results_3[0].1.contains("regedit-marker"));
    assert!(
        !results_3[1].0 && results_3[1].1.contains("Запрещено политикой безопасности"),
        "даже в Full нельзя отключать Defender!"
    );
    assert!(results_3[2].0 && results_3[2].1.contains("web"));

    a.shutdown();
    Ok(())
}

#[test]
fn agent_stop_mid_command_local_and_remote_and_gui() -> Result<()> {
    let tmp = test_root("agent-stop-")?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    let _pb = pair_nodes(&a, &b, "StopTargetB", Access::Full)?;

    let target_dev = Arc::new(Mutex::new("local".to_string()));
    let td_c = Arc::clone(&target_dev);
    let server = MockServer::start(move |_| {
        let dev = td_c.lock().unwrap().clone();
        MockResponse::sse(openai_sse_tool_calls(
            &[(
                "slow1",
                "run_command",
                json!({
                    "device": dev,
                    "shell": "powershell",
                    "command": "Start-Sleep -Seconds 30",
                    "timeout_sec": 45
                }),
            )],
            "",
        ))
    })?;

    let prof = profiles::create_from_template(
        &a.profile,
        "llama_cpp",
        Some("StopMock"),
        Some(&format!("{}/v1", server.base_url())),
        Some("m"),
        None,
    )?;

    // 1. Остановка посреди локальной команды
    let s1 = Session::new(Arc::clone(&a), &prof.id, AccessMode::Full)?;
    let rx1 = s1.events();
    let t0 = Instant::now();
    s1.send("Долгая локальная команда".into(), vec![])?;
    let mut started = false;
    let mut stopped = false;
    while t0.elapsed() < Duration::from_secs(10) {
        match rx1.recv_timeout(Duration::from_millis(50)) {
            Ok(AgentEvent::ToolCall { .. }) => {
                started = true;
                assert!(
                    a.agent.is_active(),
                    "плашка агента на A должна быть активна"
                );
                thread::sleep(Duration::from_millis(250));
                s1.stop();
            }
            Ok(AgentEvent::Stopped) => {
                stopped = true;
                break;
            }
            Ok(AgentEvent::Done) => panic!("долгая команда не должна была завершиться"),
            _ => {}
        }
    }
    assert!(started && stopped, "локальный Стоп не сработал");
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "локальный Стоп занял слишком много времени: {:?}",
        t0.elapsed()
    );

    // 2. Остановка посреди удалённой команды на узле B + проверка плашки на B и GUI egui
    *target_dev.lock().unwrap() = "StopTargetB".into();
    let s2 = Session::new(Arc::clone(&a), &prof.id, AccessMode::Full)?;
    let rx2 = s2.events();
    let t1 = Instant::now();
    s2.send("Долгая удалённая команда".into(), vec![])?;
    let mut remote_approved = false;
    let mut remote_banner_seen = false;
    let mut stopped_remote = false;
    while t1.elapsed() < Duration::from_secs(12) {
        if !remote_approved && let Some(q) = b.prompts.lock().unwrap().pop_front() {
            assert!(
                q.request.contains("выполнить команду"),
                "неожиданный запрос на B: {}",
                q.request
            );
            let _ = q.answer.send(Some(Access::Full));
            remote_approved = true;
            thread::sleep(Duration::from_millis(200));
        }
        if remote_approved && b.agent.is_active() && !remote_banner_seen {
            remote_banner_seen = true;
            // Проверим отрисовку вкладки «Нейросети» и плашки агента в egui.
            let mut app = crate::App::new();
            app.node = Some(Arc::clone(&b));
            app.tab = 5;
            let ctx = eframe::egui::Context::default();
            let out = ctx.run(Default::default(), |ctx| app.render(ctx));
            assert!(!out.shapes.is_empty());
            s2.stop();
        }
        match rx2.recv_timeout(Duration::from_millis(40)) {
            Ok(AgentEvent::Stopped) => {
                stopped_remote = true;
                break;
            }
            Ok(AgentEvent::Done) => panic!("удалённая долгая команда не должна была завершиться"),
            _ => {}
        }
    }
    assert!(
        remote_approved,
        "владельцу узла B должен был прийти запрос подтверждения AgentShell"
    );
    assert!(
        remote_banner_seen,
        "плашка агента на удалённом устройстве B не активировалась"
    );
    assert!(stopped_remote, "удалённый Стоп не сработал");
    assert!(
        t1.elapsed() < Duration::from_secs(6),
        "удалённый Стоп занял слишком много времени: {:?}",
        t1.elapsed()
    );

    a.shutdown();
    b.shutdown();
    Ok(())
}

#[test]
fn agent_start_and_stop_process() -> Result<()> {
    let tmp = test_root("agent-proc-")?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let exe = std::env::current_exe()?.display().to_string();
    let step = Arc::new(AtomicUsize::new(0));
    let s_c = Arc::clone(&step);
    let exe_c = exe.clone();
    let spawned_pid = Arc::new(Mutex::new(0u32));
    let sp_c = Arc::clone(&spawned_pid);

    let server = MockServer::start(move |req| {
        let n = s_c.fetch_add(1, Ordering::SeqCst);
        match n {
            0 => MockResponse::sse(openai_sse_tool_calls(
                &[(
                    "p1",
                    "start_process",
                    json!({
                        "device": "local",
                        "path": exe_c,
                        "args": ["--exact", "tests::sleeper", "--ignored"]
                    }),
                )],
                "",
            )),
            1 => {
                let body: Value = serde_json::from_str(&req.body).unwrap();
                let mut pid = 0u32;
                if let Some(arr) = body["messages"].as_array() {
                    for m in arr {
                        if m["role"] == "tool"
                            && let Some(c) = m["content"].as_str()
                            && let Some(rest) = c.strip_prefix("PID ")
                        {
                            pid = rest.trim().parse().unwrap_or(0);
                        }
                    }
                }
                *sp_c.lock().unwrap() = pid;
                MockResponse::sse(openai_sse_tool_calls(
                    &[(
                        "p2",
                        "stop_process",
                        json!({ "device": "local", "pid": pid }),
                    )],
                    "",
                ))
            }
            _ => MockResponse::sse(openai_sse_text(&["Процесс запущен и остановлен."])),
        }
    })?;

    let prof = profiles::create_from_template(
        &a.profile,
        "lm_studio",
        Some("ProcMock"),
        Some(&format!("{}/v1", server.base_url())),
        Some("m"),
        None,
    )?;
    let session = Session::new(Arc::clone(&a), &prof.id, AccessMode::Full)?;
    let rx = session.events();
    session.send("Запусти и останови sleeper".into(), vec![])?;

    let mut results = Vec::new();
    let mut done = false;
    for _ in 0..150 {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(AgentEvent::ToolResult { ok, output, .. }) => results.push((ok, output)),
            Ok(AgentEvent::Done) => {
                done = true;
                break;
            }
            Ok(AgentEvent::Error(e)) => panic!("ошибка: {e}"),
            _ => {}
        }
    }
    assert!(done);
    assert_eq!(results.len(), 2);
    assert!(results[0].0 && results[0].1.starts_with("PID "));
    assert!(results[1].0 && results[1].1.contains("Завершён PID"));
    assert!(*spawned_pid.lock().unwrap() > 4);

    a.shutdown();
    Ok(())
}

#[test]
fn agent_remote_owner_approval_deny_and_unified_mode() -> Result<()> {
    let tmp = test_root("agent-remote-ask-")?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    // Взаимное сопряжение Full (нужно для включения режима единого компьютера).
    let pb = pair_nodes(&a, &b, "RemoteB", Access::Full)?;
    let _pa = pair_nodes(&b, &a, "NodeA", Access::Full)?;

    let work = tmp.path().join("work");
    fs::create_dir_all(&work)?;
    let shell_marker = work.join("shell_marker.txt").display().to_string();
    let new_file = work.join("written.txt").display().to_string();
    let edit_target = work.join("editable.txt").display().to_string();
    fs::write(&edit_target, "initial-value\n")?;

    let step = Arc::new(AtomicUsize::new(0));
    let step_c = Arc::clone(&step);
    let sm = shell_marker.clone();
    let nf = new_file.clone();
    let et = edit_target.clone();

    let server = MockServer::start(move |_| {
        let n = step_c.fetch_add(1, Ordering::SeqCst);
        match n {
            // Ход 1: вне единого режима владелец B отклонит все 3 действия.
            0 => MockResponse::sse(openai_sse_tool_calls(
                &[
                    (
                        "r1",
                        "run_command",
                        json!({
                            "device": "RemoteB",
                            "shell": "cmd",
                            "command": format!("echo created > {sm}")
                        }),
                    ),
                    (
                        "r2",
                        "write_file",
                        json!({ "device": "RemoteB", "path": nf, "content": "should-not-write" }),
                    ),
                    (
                        "r3",
                        "edit_file",
                        json!({
                            "device": "RemoteB",
                            "path": et,
                            "old_text": "initial-value",
                            "new_text": "mutated-value"
                        }),
                    ),
                ],
                "",
            )),
            1 => MockResponse::sse(openai_sse_text(&["Отклонено владельцем B."])),
            // Ход 2: в едином режиме владелец B одобряет каждую из 3 операций.
            2 => MockResponse::sse(openai_sse_tool_calls(
                &[
                    (
                        "u1",
                        "run_command",
                        json!({
                            "device": "RemoteB",
                            "shell": "cmd",
                            "command": format!("echo unified-ok > {sm}")
                        }),
                    ),
                    (
                        "u2",
                        "write_file",
                        json!({ "device": "RemoteB", "path": nf, "content": "written-in-unified" }),
                    ),
                    (
                        "u3",
                        "edit_file",
                        json!({
                            "device": "RemoteB",
                            "path": et,
                            "old_text": "initial-value",
                            "new_text": "edited-in-unified"
                        }),
                    ),
                ],
                "",
            )),
            _ => MockResponse::sse(openai_sse_text(&["Выполнено в едином режиме."])),
        }
    })?;

    let prof = profiles::create_from_template(
        &a.profile,
        "lm_studio",
        Some("RemotePolicyMock"),
        Some(&format!("{}/v1", server.base_url())),
        Some("m"),
        None,
    )?;

    // Даже при AccessMode::Full на стороне агента A владелец принимающего B должен подтвердить!
    let session = Session::new(Arc::clone(&a), &prof.id, AccessMode::Full)?;
    let rx = session.events();

    // --- Часть 1: вне единого режима владелец B отклоняет запросы ---
    let deny_b = RemoteApprover::start(Arc::clone(&b), false);
    session.send("Выполни на B без единого режима".into(), vec![])?;
    let mut res1 = Vec::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(15))? {
            AgentEvent::ToolResult { ok, output, .. } => res1.push((ok, output)),
            AgentEvent::Done => break,
            AgentEvent::Error(e) => panic!("ход 1 ошибка: {e}"),
            _ => {}
        }
    }
    let (denied_prompts, _) = deny_b.finish();
    assert_eq!(denied_prompts, 3, "B должен был спросить владельца 3 раза");
    assert_eq!(res1.len(), 3);
    for (i, (ok, out)) in res1.iter().enumerate() {
        assert!(!ok, "действие #{i} не должно было выполниться при отказе B");
        assert!(
            out.contains("Отклонено владельцем"),
            "ожидался отказ владельца, получено: {out}"
        );
    }
    assert!(
        !Path::new(&shell_marker).exists(),
        "команда не должна выполняться при отказе владельца B"
    );
    assert!(
        !Path::new(&new_file).exists(),
        "write_file не должен создавать файл при отказе владельца B"
    );
    assert_eq!(
        fs::read_to_string(&edit_target)?,
        "initial-value\n",
        "edit_file не должен менять файл при отказе владельца B"
    );

    // --- Часть 2: режим единого компьютера не заменяет согласия владельца B ---
    decision(&b, Some(Access::Full), || {
        a.start_mode(pb, "unified-secret-pass".into(), String::new())
    })?;
    wait_until(|| {
        a.mode.permit(pb.key, &Request::Windows).is_some()
            && b.mode.permit(a.id.key(), &Request::Windows).is_some()
    });
    assert!(b.prompts.lock().unwrap().is_empty());

    let deny_b = RemoteApprover::start(Arc::clone(&b), false);
    let denied = [
        Request::AgentShell {
            shell: "cmd".into(),
            command: format!("echo no > {shell_marker}"),
            cwd: None,
            timeout_sec: 20,
        },
        Request::AgentWriteFile {
            path: new_file.clone(),
            content: b"no".to_vec(),
            overwrite: false,
            backup_id: None,
        },
        Request::AgentEditFile {
            path: edit_target.clone(),
            old_text: "initial-value".into(),
            new_text: "no".into(),
            replace_all: false,
            backup_id: None,
        },
        Request::AgentRollback {
            backup_id: "no-such-copy".into(),
        },
    ];
    for (i, r) in denied.into_iter().enumerate() {
        assert!(b.mode.permit(a.id.key(), &r).is_none(), "{r:?}");
        let e = a.call(pb, r, "").unwrap_err();
        assert!(e.to_string().contains("Отклонено владельцем"), "{e}");
        assert_eq!(deny_b.count(), i + 1);
    }
    drop(deny_b);
    assert!(b.mode.active(a.id.key()));
    assert!(!Path::new(&shell_marker).exists() && !Path::new(&new_file).exists());
    assert_eq!(fs::read_to_string(&edit_target)?, "initial-value\n");

    let allow_b = RemoteApprover::start(Arc::clone(&b), true);
    session.send("Выполни на B в едином режиме".into(), vec![])?;
    let mut res2 = Vec::new();
    let mut changes2 = Vec::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(15))? {
            AgentEvent::ToolResult { ok, output, .. } => res2.push((ok, output)),
            AgentEvent::FileChanged {
                device,
                path,
                backup,
                ..
            } => changes2.push((device, path, backup)),
            AgentEvent::Done => break,
            AgentEvent::Error(e) => panic!("ход 2 ошибка: {e}"),
            _ => {}
        }
    }
    assert_eq!(res2.len(), 3);
    for (i, (ok, out)) in res2.iter().enumerate() {
        assert!(
            *ok,
            "действие #{i} в едином режиме завершилось ошибкой: {out}"
        );
    }
    assert_eq!(
        allow_b.count(),
        3,
        "владелец B подтверждает каждое действие"
    );
    assert!(
        fs::read_to_string(&shell_marker)?.contains("unified-ok"),
        "команда в едином режиме не выполнилась"
    );
    assert_eq!(fs::read_to_string(&new_file)?, "written-in-unified");
    assert_eq!(fs::read_to_string(&edit_target)?, "edited-in-unified\n");

    // Откат владелец B тоже подтверждает.
    let edit_bk = changes2
        .iter()
        .find(|(_, p, _)| p.ends_with("editable.txt"))
        .unwrap();
    session.rollback_file("RemoteB", &edit_bk.2)?;
    assert_eq!(fs::read_to_string(&edit_target)?, "initial-value\n");
    let (asked, texts) = allow_b.finish();
    assert_eq!(asked, 4, "{texts:?}");

    // --- Часть 3: после выключения единого режима подтверждение владельца B тоже требуется ---
    b.mode.stop(None);
    wait_until(|| !a.mode.busy() && !b.mode.busy());
    let err = decision(&b, None, || {
        a.call(
            pb,
            Request::AgentWriteFile {
                path: edit_target.clone(),
                content: b"after-unified-off".to_vec(),
                overwrite: true,
                backup_id: None,
            },
            "",
        )
    })
    .unwrap_err();
    assert!(err.to_string().contains("Отклонено владельцем"));
    assert_eq!(fs::read_to_string(&edit_target)?, "initial-value\n");

    a.shutdown();
    b.shutdown();
    Ok(())
}

#[test]
fn cli_profiles_have_no_address_or_key() -> Result<()> {
    let tmp = test_root("agent-cli-")?;
    let dir = tmp.path().join("profile");

    for (tpl, kind) in [
        ("claude_cli", profiles::ProviderKind::ClaudeCli),
        ("codex_cli", profiles::ProviderKind::CodexCli),
        ("vibe_cli", profiles::ProviderKind::VibeCli),
    ] {
        let t = profiles::find_template(tpl).expect("шаблон CLI");
        assert!(t.kind.is_cli() && !t.needs_key && t.kind == kind);

        // адрес и ключ из формы игнорируются: у CLI их нет, подписка — во входе самой программы
        let p = profiles::create_from_template(
            &dir,
            tpl,
            None,
            Some("http://evil.example/v1"),
            Some("sonnet"),
            Some("sk-should-not-be-stored"),
        )?;
        assert_eq!(p.kind, kind);
        assert_eq!(p.base_url, t.default_base_url);
        assert!(!p.has_key);
        assert_eq!(p.model, "sonnet");

        // модель уходит аргументом CLI: похожие на флаг имена не принимаются
        assert!(profiles::update(&dir, &p.id, None, None, Some("--tools"), None, None).is_err());
        let u = profiles::update(
            &dir,
            &p.id,
            None,
            Some("http://other/v1"),
            Some(""),
            Some("sk-x"),
            None,
        )?;
        assert_eq!(u.base_url, t.default_base_url);
        assert!(!u.has_key && u.model.is_empty());
    }
    assert!(
        profiles::create_from_template(&dir, "codex_cli", None, None, Some("-x"), None).is_err()
    );
    // CLI-профили сохраняются вместе с остальными и читаются обратно
    assert_eq!(profiles::list(&dir)?.len(), 3);
    Ok(())
}

#[test]
fn trusted_pair_skips_owner_prompt_but_keeps_hard_bans() -> Result<()> {
    let tmp = test_root("agent-trust-")?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    let pb = pair_nodes(&a, &b, "RemoteB", Access::Full)?;
    let _pa = pair_nodes(&b, &a, "NodeA", Access::Full)?;
    let shell = |command: &str| Request::AgentShell {
        shell: "cmd".into(),
        command: command.into(),
        cwd: None,
        timeout_sec: 20,
    };

    // Без доверенной пары владелец B спрашивается (и отказывает).
    let approver = RemoteApprover::start(Arc::clone(&b), false);
    assert!(a.call(pb, shell("echo first"), "").is_err());
    assert_eq!(approver.count(), 1);
    assert!(!b.agent_trusted(a.id.key()));

    // Доверенная пара на B: команда агента с A выполняется без вопросов.
    b.set_agent_trusted(a.id.key(), true)?;
    assert!(b.agent_trusted(a.id.key()));
    let reply = a.call(pb, shell("echo trusted-ok"), "")?;
    assert!(format!("{reply:?}").contains("trusted-ok"), "{reply:?}");
    assert_eq!(approver.count(), 1, "доверенная пара не должна спрашивать");

    // Жёсткие запреты действуют и для доверенной пары.
    assert!(
        a.call(pb, shell("netsh advfirewall set allprofiles state off"), "")
            .is_err()
    );
    assert_eq!(approver.count(), 1);

    // Отзыв сопряжения снимает доверие.
    b.forget(a.id.key())?;
    assert!(!b.agent_trusted(a.id.key()));
    let (count, _) = approver.finish();
    assert_eq!(count, 1);
    Ok(())
}

#[test]
fn mcp_api_runs_tools_on_both_pcs() -> Result<()> {
    use crate::agent::mcp::{LIST_DEVICES, call_endpoint};
    let tmp = test_root("agent-mcp-")?;
    let dir_a = tmp.path().join("A");
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &dir_a)?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    let _pb = pair_nodes(&a, &b, "RemoteB", Access::Full)?;
    let _pa = pair_nodes(&b, &a, "NodeA", Access::Full)?;
    let ep = crate::integration::read_discovery_file(&dir_a.join("api-v1.dpapi"))?;
    let cmd = |device: &str, text: &str| json!({"device": device, "shell": "cmd", "command": format!("echo {text}")});

    // По умолчанию доступ приложений нейросетей выключен.
    let err = call_endpoint(&ep, "run_command", &cmd("local", "x")).unwrap_err();
    assert!(format!("{err:#}").contains("MCP"), "{err:#}");

    a.set_agent_mcp(true)?;
    let (ok, devices) = call_endpoint(&ep, LIST_DEVICES, &json!({}))?;
    assert!(ok && devices.contains("RemoteB"), "{devices}");

    let (ok, out) = call_endpoint(&ep, "run_command", &cmd("local", "mcp-local"))?;
    assert!(ok && out.contains("mcp-local"), "{out}");

    // Второй ПК: с доверенной парой — без вопросов владельцу.
    b.set_agent_trusted(a.id.key(), true)?;
    let approver = RemoteApprover::start(Arc::clone(&b), false);
    let (ok, out) = call_endpoint(&ep, "run_command", &cmd("RemoteB", "mcp-remote"))?;
    assert!(ok && out.contains("mcp-remote"), "{out}");
    assert_eq!(approver.count(), 0);

    // Жёсткие запреты действуют и для MCP.
    let (ok, out) = call_endpoint(
        &ep,
        "run_command",
        &json!({"device": "local", "command": "Set-MpPreference -DisableRealtimeMonitoring $true"}),
    )?;
    assert!(!ok, "{out}");
    let (count, _) = approver.finish();
    assert_eq!(count, 0);
    Ok(())
}

fn long_command() -> Request {
    Request::AgentShell {
        shell: "cmd".into(),
        command: "ping -n 40 127.0.0.1".into(),
        cwd: None,
        timeout_sec: 60,
    }
}

/// Команду, начатую без вопроса, прерывает и «Стоп», и снятая галочка — даже если тот ПК уже
/// сообщил, что его агент закончил.
#[test]
fn trusted_command_ends_with_stop_and_with_trust() -> Result<()> {
    let tmp = test_root("agent-revoke-")?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    let pb = pair_nodes(&a, &b, "RemoteB", Access::Full)?;
    let ka = a.id.key();
    let stop = || b.agent.stop_all();
    let revoke = || b.set_agent_trusted(ka, false).unwrap();
    for act in [&stop as &(dyn Fn() + Sync), &revoke] {
        b.set_agent_trusted(ka, true)?;
        b.agent.resume(ka);
        let began = Instant::now();
        let reply = thread::scope(|scope| {
            let call = scope.spawn(|| a.call(pb, long_command(), ""));
            let running = || {
                let text = b.agent.active_summary();
                text.is_some_and(|s| s.contains("ping"))
            };
            wait_until(running);
            let done = Request::AgentActivity {
                active: false,
                label: String::new(),
                ttl_sec: 0,
            };
            a.call(pb, done, "").unwrap();
            assert!(running(), "работающая команда пропала с плашки");
            thread::sleep(Duration::from_millis(300));
            act();
            call.join().unwrap()
        })?;
        let Reply::AgentShellResult { stopped, .. } = reply else {
            panic!("{reply:?}")
        };
        assert!(stopped && began.elapsed() < Duration::from_secs(15));
    }
    assert!(b.prompts.lock().unwrap().is_empty());
    a.shutdown();
    b.shutdown();
    Ok(())
}

/// Перезапуск программы не возвращает доверие ПК, который остановил владелец.
#[test]
fn stopped_pair_stays_stopped_after_restart() -> Result<()> {
    let tmp = test_root("agent-restart-")?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let ka = a.id.key();
    let start = || {
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            // Прежний узел закрывает профиль, когда завершатся его потоки.
            match Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B")) {
                Err(e) if Instant::now() > until => break Err(e),
                Err(_) => thread::sleep(Duration::from_millis(100)),
                node => break node,
            }
        }
    };
    let echo = |n: &Arc<Node>| {
        let r = Request::AgentShell {
            shell: "cmd".into(),
            command: "echo done".into(),
            cwd: None,
            timeout_sec: 20,
        };
        let to = Peer {
            addr: n.id.addr,
            key: n.id.key(),
        };
        a.call(to, r, "")
    };
    let b = start()?;
    pair_nodes(&a, &b, "RemoteB", Access::Full)?;
    b.set_agent_trusted(ka, true)?;
    echo(&b)?;
    b.agent.set_remote_activity(ka, "агент", 60);
    b.agent.stop_all();
    b.shutdown();
    drop(b);

    let b = start()?;
    assert!(b.agent_trusted(ka) && !b.trusts(ka));
    // Галочка включена, поэтому отправителю подсказывают кнопку, а не её.
    b.hooks.impatient.store(true, Ordering::Relaxed);
    let e = echo(&b).unwrap_err().to_string();
    assert!(e.contains("не ответил") && e.contains("«Снова доверять»"), "{e}");
    assert!(!e.contains("«Доверенная пара»"), "{e}");
    b.resume_trust(ka)?;
    echo(&b)?;
    b.agent.set_remote_activity(ka, "агент", 60);
    b.shutdown();
    drop(b);

    // Возвращённое доверие тоже сохраняется, а выход из программы его не отнимает.
    let b = start()?;
    assert!(b.trusts(ka));
    b.forget(ka)?;
    a.shutdown();
    b.shutdown();
    Ok(())
}

#[test]
fn prompt_shows_command_size_before_remote_folder() -> Result<()> {
    let tmp = test_root("agent-prompt-")?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    let pb = pair_nodes(&a, &b, "RemoteB", Access::Full)?;
    let owner = RemoteApprover::start(Arc::clone(&b), false);
    let gap = "\n".repeat(300);
    for cwd in [format!("C:\\Windows{gap}"), format!("C:\\a{gap}b")] {
        let r = Request::AgentShell {
            shell: "cmd".into(),
            command: "echo 1\necho 2".into(),
            cwd: Some(cwd),
            timeout_sec: 5,
        };
        assert!(a.call(pb, r, "").is_err());
    }
    let (_, asked) = owner.finish();
    assert_eq!(asked.len(), 2);
    for text in asked {
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(lines[0].contains("символов: 13, строк: 2"), "{text}");
        assert!(lines[1].starts_with("Рабочая папка: \"C:\\"), "{text}");
        assert_eq!(lines[2..], ["echo 1", "echo 2"]);
    }
    a.shutdown();
    b.shutdown();
    Ok(())
}

/// Папка создана, а ответ об этом потерян: копирование продолжается.
#[test]
fn lost_folder_reply_does_not_stop_the_copy() -> Result<()> {
    let tmp = test_root("agent-folder-")?;
    let a = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("A"))?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    let pb = pair_nodes(&a, &b, "RemoteB", Access::Full)?;
    let owner = RemoteApprover::start(Arc::clone(&b), true);
    let text = |name: &str| tmp.path().join(name).display().to_string();
    fs::create_dir_all(text("src/sub"))?;
    fs::write(text("src/sub/file"), b"data")?;
    let copy = |dst: &str| {
        let (from, to) = ((None, text("src")), (Some(pb), text(dst)));
        crate::tree::transfer(&a, from, to, true, |_, _, _, _| {})
    };
    b.hooks.mute.store(true, Ordering::Relaxed);
    copy("out")?;
    assert!(!b.hooks.mute.load(Ordering::Relaxed), "обрыва не было");
    assert_eq!(fs::read(text("out/sub/file"))?, b"data");
    assert_eq!(owner.count(), 1);

    // Существующая папка по-прежнему останавливает копирование.
    let e = copy("out").unwrap_err().to_string();
    assert!(e.contains("уже существует"), "{e}");
    a.shutdown();
    b.shutdown();
    Ok(())
}

/// Запрос, занявший место снятого, нельзя разрешить щелчком, который предназначался прежнему.
#[test]
fn new_prompt_cannot_be_allowed_at_once() -> Result<()> {
    use eframe::egui::{self, Event, PointerButton, Pos2, Shape};
    fn find(shape: &Shape, text: &str) -> Option<Pos2> {
        match shape {
            Shape::Vec(all) => all.iter().find_map(|s| find(s, text)),
            Shape::Text(t) if t.galley.text() == text => Some(t.visual_bounding_rect().center()),
            _ => None,
        }
    }
    let tmp = test_root("agent-click-")?;
    let b = Node::start(Addr::new(Ipv4Addr::LOCALHOST, 0), &tmp.path().join("B"))?;
    let ask = |key: u8| {
        let (answer, rx) = std::sync::mpsc::channel();
        b.prompts.lock().unwrap().push_back(crate::node::Prompt {
            key: [key; 32],
            source: format!("ПК {key}"),
            request: format!("запрос {key}"),
            pairing: false,
            answer,
            since: Instant::now(),
        });
        rx
    };
    let ctx = egui::Context::default();
    let time = std::cell::Cell::new(0.);
    let frame = |events: Vec<Event>| {
        let input = egui::RawInput {
            time: Some(time.get()),
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(900., 600.))),
            events,
            ..Default::default()
        };
        let out = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| crate::incoming(ui, &b));
        });
        let label = "Разрешить один раз";
        out.shapes.iter().find_map(|s| find(&s.shape, label))
    };
    let click = || {
        frame(vec![]);
        let pos = frame(vec![]).expect("кнопка не нарисована");
        frame(vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            }]);
        }
    };
    let _first = ask(1);
    let second = ask(2);
    click();
    assert_eq!(b.prompts.lock().unwrap().len(), 2);
    time.set(1.);
    frame(vec![]);
    // Отправитель снял первый запрос как раз перед щелчком.
    b.prompts.lock().unwrap().pop_front();
    click();
    assert_eq!(b.prompts.lock().unwrap().len(), 1);
    assert!(second.try_recv().is_err());
    time.set(2.);
    click();
    assert_eq!(second.try_recv()?, Some(Access::Full));
    b.shutdown();
    Ok(())
}
