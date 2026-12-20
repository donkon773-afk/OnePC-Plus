//! MCP-сервер OnePC для приложений нейросетей (Claude Code, Codex, Antigravity, Mistral Vibe и любых других
//! клиентов MCP): `onepc-plus.exe mcp` говорит по stdio (JSON-RPC 2.0, по строке на сообщение) и даёт
//! инструменты агента OnePC — файлы, команды, процессы, метрики — на этом ПК и на сопряжённых.
//!
//! Процесс `mcp` сам ничего не выполняет: каждый вызов уходит в уже запущенный OnePC Plus этого пользователя
//! через локальный API интеграции (`POST /api/v1/agent/tools/call`, 127.0.0.1, токен из DPAPI-файла
//! обнаружения). Там вызов проходит те же жёсткие запреты, журнал и плашку активности, что и у агента OnePC,
//! а на удалённом ПК — подтверждение владельца, если там не включена «доверенная пара» или единый режим.
//! Доступ выключен, пока человек не включит его в интерфейсе OnePC (вкладка «Нейросети»).

use crate::{
    agent::{
        http::{CancelToken, HttpRequest, send_bytes},
        policy::check_hard_forbidden,
        tools::{ToolContext, ToolSpec, describe_environment, execute_tool, tool_specs},
    },
    node::{Node, Peer},
    release::VERSION,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::{BufRead, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
};

/// Инструмент только для MCP: список устройств и их имена для параметра `device`.
pub const LIST_DEVICES: &str = "list_devices";
const PROTOCOL_VERSION: &str = "2025-06-18";
/// Самая долгая команда агента — 300 с; запас на передачу файлов между ПК.
const CALL_TIMEOUT_MS: i32 = 15 * 60 * 1000;

// ---- сторона OnePC: обработка вызова из API интеграции ----------------------------------------------------------

/// Выполняет вызов инструмента от приложения нейросети. -> (HTTP-статус, тело JSON).
pub fn api_call(node: &Arc<Node>, body: &[u8], client: &str) -> (u16, Value) {
    if !node.agent_mcp_enabled() {
        return (
            403,
            json!({"error": {"code": "MCP_DISABLED",
                "message": "Доступ приложений нейросетей (MCP) выключен в OnePC Plus: вкладка «Нейросети»."}}),
        );
    }
    let Ok(req) = serde_json::from_slice::<Value>(body) else {
        return (
            400,
            json!({"error": {"code": "BAD_REQUEST", "message": "Тело запроса — не JSON"}}),
        );
    };
    let tool = req.get("tool").and_then(Value::as_str).unwrap_or("");
    let args = req.get("args").cloned().unwrap_or_else(|| json!({}));
    if tool.is_empty() || !args.is_object() {
        return (
            400,
            json!({"error": {"code": "BAD_REQUEST", "message": "Нужны поля tool (строка) и args (объект)"}}),
        );
    }
    if tool == LIST_DEVICES {
        return (
            200,
            json!({"ok": true, "output": describe_environment(node)}),
        );
    }
    let device = args
        .get("device")
        .or_else(|| args.get("dest_device"))
        .and_then(Value::as_str)
        .unwrap_or("local")
        .to_string();
    if let Err(reason) = check_hard_forbidden(tool, &args) {
        let msg = format!("{reason:#}");
        let _ = node.audit(&crate::i18n::trs(format!(
            "MCP {client} ЗАПРЕТ [{device}] {tool}: {msg}"
        )));
        return (200, json!({"ok": false, "output": msg}));
    }
    let _ = node.audit(&format!("MCP {client} [{device}] {tool}"));

    let cancel = CancelToken::new();
    let _banner = node.agent.begin_local_run(
        &crate::i18n::trs(format!("Нейросеть (MCP) · {client}")),
        Arc::clone(&cancel),
    );
    let touched: Mutex<Vec<Peer>> = Mutex::new(Vec::new());
    let exec = {
        let ctx = ToolContext {
            node,
            // у приложения нейросети и так есть свой доступ в сеть: запрет здесь ничего не защищает
            allow_web: true,
            cancel: &cancel,
            remote_peers_touched: &touched,
        };
        execute_tool(&ctx, tool, &args)
    };
    // плашка «агент работает» на удалённых ПК снимается сразу после вызова
    for p in std::mem::take(&mut *touched.lock().unwrap()) {
        let _ = node.call(
            p,
            crate::actions::Request::AgentActivity {
                active: false,
                label: String::new(),
                ttl_sec: 0,
            },
            "",
        );
    }
    let mut out = json!({"ok": exec.ok, "output": exec.output});
    if let Some(fc) = exec.file_changed {
        out["file_changed"] = json!({"device": fc.device, "path": fc.path, "backup": fc.backup});
        out["output"] = json!(format!(
            "{}\n\nРезервная копия: {} (откат — инструмент rollback_file)",
            exec_output(&out),
            fc.backup
        ));
    }
    (200, out)
}

fn exec_output(v: &Value) -> String {
    v.get("output")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

// ---- сторона приложения: stdio MCP ------------------------------------------------------------------------------

/// Инструменты, которые видит приложение нейросети.
pub fn mcp_tools() -> Vec<Value> {
    let mut list: Vec<Value> = tool_specs().iter().map(tool_json).collect();
    list.insert(
        0,
        json!({
            "name": LIST_DEVICES,
            "description": "Устройства OnePC Plus: этот ПК и сопряжённые (имена, адреса, доступ). Вызови первым, \
чтобы узнать значения параметра device для остальных инструментов.",
            "inputSchema": {"type": "object", "properties": {}},
        }),
    );
    list
}

fn tool_json(t: &ToolSpec) -> Value {
    json!({"name": t.name, "description": t.description, "inputSchema": t.parameters})
}

/// Где лежит DPAPI-файл обнаружения API запущенного OnePC.
fn discovery_paths() -> Vec<PathBuf> {
    if let Ok(custom) = std::env::var("ONEPC_API_FILE")
        && !custom.trim().is_empty()
    {
        return vec![PathBuf::from(custom)];
    }
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return vec![];
    };
    let dir = PathBuf::from(local)
        .join("OnePC-Plus")
        .join("api")
        .join("v1");
    let mut out = vec![];
    if let Ok(profile) = std::env::var("ONEPC_PROFILE")
        && !profile.trim().is_empty()
    {
        out.push(dir.join(format!("{}.dpapi", profile.trim())));
    }
    out.push(dir.join("active.dpapi"));
    out
}

fn call_onepc(tool: &str, args: &Value) -> Result<(bool, String)> {
    let ep = discovery_paths()
        .iter()
        .find_map(|p| crate::integration::read_discovery_file(p).ok())
        .context(crate::i18n::tr(
            "OnePC Plus не запущен на этом ПК (нет файла обнаружения локального API)",
        ))?;
    call_endpoint(&ep, tool, args)
}

/// Вызов инструмента через локальный API конкретного запущенного OnePC.
pub(crate) fn call_endpoint(
    ep: &crate::integration::DiscoveryEndpoint,
    tool: &str,
    args: &Value,
) -> Result<(bool, String)> {
    let url = format!(
        "{}/api/v1/agent/tools/call",
        ep.base_url.trim_end_matches('/')
    );
    let body = serde_json::to_vec(&json!({"tool": tool, "args": args}))?;
    let headers = vec![
        ("Authorization".to_string(), format!("Bearer {}", ep.token)),
        ("Content-Type".to_string(), "application/json".to_string()),
        ("X-OnePC-Client".to_string(), "mcp".to_string()),
    ];
    let req = HttpRequest {
        method: "POST",
        url: &url,
        headers: &headers,
        body: &body,
        connect_timeout_ms: 5_000,
        receive_timeout_ms: CALL_TIMEOUT_MS,
    };
    let resp = send_bytes(&req, None, 8 * 1024 * 1024)
        .map_err(|e| anyhow::anyhow!("{}", format!("{e:#}").replace(&ep.token, "[REDACTED]")))?;
    let v: Value = serde_json::from_slice(&resp.body).unwrap_or_else(|_| json!({}));
    if !(200..300).contains(&resp.status) {
        let msg = v
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| format!("HTTP {}", resp.status));
        bail!("{msg}");
    }
    ensure!(v.get("ok").is_some(), "Некорректный ответ OnePC Plus");
    Ok((
        v.get("ok").and_then(Value::as_bool).unwrap_or(false),
        exec_output(&v),
    ))
}

/// Ответ на одно сообщение JSON-RPC; None — уведомление без ответа.
pub(crate) fn handle_message(
    msg: &Value,
    call: &mut dyn FnMut(&str, &Value) -> Result<(bool, String)>,
) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let id = id?; // уведомления (initialized, cancelled) ответа не требуют
    let result = match method {
        "initialize" => {
            let version = msg
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "onepc-plus", "version": VERSION},
                "instructions": "Инструменты OnePC Plus работают на этом ПК и на сопряжённых. Сначала вызови \
            list_devices, затем передавай имя устройства в параметре device (\"local\" — этот ПК). Правки файлов \
            сохраняют резервную копию; откат — rollback_file.",
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": mcp_tools()}),
        "tools/call" => {
            let name = msg
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = msg
                .pointer("/params/arguments")
                .cloned()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            let (ok, text) = match call(name, &args) {
                Ok(r) => r,
                Err(e) => (false, crate::i18n::trs(format!("Ошибка: {e:#}"))),
            };
            json!({"content": [{"type": "text", "text": text}], "isError": !ok})
        }
        _ => {
            return Some(json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("Метод {method:?} не поддерживается")}}));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// `onepc-plus.exe mcp`: stdio-сервер MCP, работает до закрытия stdin.
pub fn serve_stdio() -> Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut call = |tool: &str, args: &Value| call_onepc(tool, args);
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle_message(&msg, &mut call),
            Err(_) => Some(json!({"jsonrpc": "2.0", "id": null,
                "error": {"code": -32700, "message": "Некорректный JSON"}})),
        };
        if let Some(r) = reply {
            writeln!(stdout, "{r}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// Команды подключения MCP-сервера OnePC к приложениям нейросетей (для подсказки в интерфейсе).
pub fn setup_commands() -> Vec<(&'static str, String)> {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "onepc-plus.exe".into());
    vec![
        (
            "Claude Code",
            format!("claude mcp add --scope user onepc -- \"{exe}\" mcp"),
        ),
        ("Codex", format!("codex mcp add onepc -- \"{exe}\" mcp")),
        ("Antigravity", format!("agy mcp add onepc \"{exe}\" mcp")),
        (
            "Mistral Vibe",
            format!(
                "vibe mcp add onepc --transport stdio --command \"{exe}\" --arg mcp --tool-timeout-sec 900"
            ),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_protocol_handshake_list_and_call() {
        let mut calls = vec![];
        let mut fake = |tool: &str, args: &Value| -> Result<(bool, String)> {
            calls.push((tool.to_string(), args.clone()));
            if tool == "run_command" {
                Ok((true, "готово".into()))
            } else {
                bail!("OnePC Plus не запущен")
            }
        };
        let init = handle_message(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t"}}}),
            &mut fake,
        )
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "onepc-plus");
        assert!(init["result"]["capabilities"]["tools"].is_object());

        assert!(
            handle_message(
                &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                &mut fake
            )
            .is_none()
        );

        let list = handle_message(
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            &mut fake,
        )
        .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], LIST_DEVICES);
        assert!(
            tools.iter().any(|t| t["name"] == "run_command"
                && t["inputSchema"]["properties"]["device"].is_object())
        );

        let ok = handle_message(
            &json!({"jsonrpc": "2.0", "id": "a", "method": "tools/call",
                "params": {"name": "run_command", "arguments": {"device": "pc2", "command": "dir"}}}),
            &mut fake,
        )
        .unwrap();
        assert_eq!(ok["id"], "a");
        assert_eq!(ok["result"]["isError"], false);
        assert_eq!(ok["result"]["content"][0]["text"], "готово");

        let err = handle_message(
            &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "read_file", "arguments": {}}}),
            &mut fake,
        )
        .unwrap();
        assert_eq!(err["result"]["isError"], true);
        assert!(
            err["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("не запущен")
        );

        let unknown = handle_message(
            &json!({"jsonrpc": "2.0", "id": 4, "method": "resources/list"}),
            &mut fake,
        )
        .unwrap();
        assert_eq!(unknown["error"]["code"], -32601);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1["device"], "pc2");
    }
}
