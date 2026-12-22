//! Цикл агента с вызовом инструментов (`Session`), подтверждением по режиму доступа,
//! потоковой выдачей событий для окна агента (этап 6) и немедленной остановкой.

use crate::{
    actions::Request,
    agent::{
        AccessMode, AgentEvent, Attachment,
        http::CancelToken,
        llm::{ChatMessage, StreamSink, stream_turn},
        policy::{check_hard_forbidden, classify_tool, needs_approval},
        profiles::{load_profile, redact_secrets},
        tools::{ToolContext, describe_environment, execute_tool, rollback, tool_specs},
    },
    node::{Node, Peer},
};
use anyhow::{Result, ensure};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};


struct SessionInner {
    node: Arc<Node>,
    profile_id: String,
    mode: Mutex<AccessMode>,
    allow_web_override: Mutex<Option<bool>>,
    history: Mutex<Vec<ChatMessage>>,
    tx: mpsc::Sender<AgentEvent>,
    events_rx: Mutex<Option<mpsc::Receiver<AgentEvent>>>,
    approvals: Mutex<HashMap<u64, mpsc::Sender<bool>>>,
    next_id: AtomicU64,
    running: AtomicBool,
    /// Запуски этого диалога, от которых ещё что-то работает: последний и те, чьи задания
    /// кластера не закончились.
    runs: Mutex<Vec<Arc<CancelToken>>>,
}

/// Один диалог агента (контракт для окна агента этапа 6).
pub struct Session {
    inner: Arc<SessionInner>,
}

struct EventSink<'a> {
    tx: &'a mpsc::Sender<AgentEvent>,
    secret: &'a str,
}

impl StreamSink for EventSink<'_> {
    fn on_text(&mut self, chunk: &str) {
        let clean = redact_secrets(chunk, &[self.secret]);
        let _ = self.tx.send(AgentEvent::Text(clean));
    }

    fn on_thinking(&mut self, chunk: &str) {
        let clean = redact_secrets(chunk, &[self.secret]);
        let _ = self.tx.send(AgentEvent::Thinking(clean));
    }
}

impl Session {
    pub fn new(node: Arc<Node>, profile_id: &str, mode: AccessMode) -> Result<Self> {
        let _profile = load_profile(&node.profile, profile_id)?;
        let (tx, rx) = mpsc::channel();
        Ok(Self {
            inner: Arc::new(SessionInner {
                node,
                profile_id: profile_id.to_string(),
                mode: Mutex::new(mode),
                allow_web_override: Mutex::new(None),
                history: Mutex::new(Vec::new()),
                tx,
                events_rx: Mutex::new(Some(rx)),
                approvals: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(1),
                running: AtomicBool::new(false),
                runs: Mutex::new(Vec::new()),
            }),
        })
    }

    /// Неблокирующая отправка сообщения пользователя: запускает цикл агента в фоновом потоке.
    pub fn send(&self, text: String, attachments: Vec<Attachment>) -> Result<()> {
        ensure!(
            !text.trim().is_empty() || !attachments.is_empty(),
            "Пустое сообщение"
        );
        ensure!(
            self.inner
                .running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            "Агент уже выполняет задачу; дождитесь завершения или нажмите «Стоп»"
        );

        let cancel = CancelToken::new();
        {
            let mut runs = self.inner.runs.lock().unwrap();
            // Токен законченного запуска держит только его задание кластера.
            runs.retain(|run| Arc::strong_count(run) > 1);
            runs.push(Arc::clone(&cancel));
        }
        self.inner
            .history
            .lock()
            .unwrap()
            .push(ChatMessage::User { text, attachments });

        let inner = Arc::clone(&self.inner);
        thread::spawn(move || {
            run_loop(&inner, cancel);
        });
        Ok(())
    }

    /// Возвращает единственный получатель событий `AgentEvent`.
    pub fn events(&self) -> mpsc::Receiver<AgentEvent> {
        self.inner
            .events_rx
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| mpsc::channel().1)
    }

    /// Подтверждает или отклоняет ожидающий запрос `NeedApproval`.
    pub fn approve(&self, request_id: u64, allow: bool) {
        if let Some(tx) = self.inner.approvals.lock().unwrap().remove(&request_id) {
            let _ = tx.send(allow);
        }
    }

    /// Немедленно останавливает цикл агента, прерывает активный запрос модели, команды на узлах
    /// и задания кластера, начатые в этом диалоге. Когда агент не работает, закрытие окна или
    /// новый диалог долгое задание не трогают: у него своя плашка и кнопка на вкладке «Кластер».
    pub fn stop(&self) {
        if self.is_running() {
            let runs = self.inner.runs.lock().unwrap().clone();
            for run in runs {
                run.cancel();
            }
        }
        let waiters = std::mem::take(&mut *self.inner.approvals.lock().unwrap());
        for (_, tx) in waiters {
            let _ = tx.send(false);
        }
    }

    /// Меняет режим доступа агента «на лету».
    pub fn set_mode(&self, mode: AccessMode) {
        *self.inner.mode.lock().unwrap() = mode;
    }

    #[allow(dead_code)]
    pub fn mode(&self) -> AccessMode {
        *self.inner.mode.lock().unwrap()
    }

    #[allow(dead_code)]
    pub fn is_running(&self) -> bool {
        self.inner.running.load(Ordering::Acquire)
    }

    /// Переопределяет разрешение веб-запросов для этой сессии.
    #[allow(dead_code)]
    pub fn set_allow_web(&self, allow: bool) {
        *self.inner.allow_web_override.lock().unwrap() = Some(allow);
    }

    /// Откатывает правку файла по идентификатору копии из `AgentEvent::FileChanged`.
    #[allow(dead_code)]
    pub fn rollback_file(&self, device: &str, backup: &str) -> Result<String> {
        rollback(&self.inner.node, device, backup)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

fn build_system_prompt(node: &Node) -> String {
    let env = describe_environment(node);
    crate::i18n::trs(format!(
        "Ты — системный агент OnePC Plus, работающий в единой среде подключённых компьютеров владельца.\n\
Отвечай на русском языке, кратко и по делу.\n\
У тебя есть инструменты с параметром `device` (\"local\" — этот ПК, либо имя/адрес/код удалённого устройства).\n\
Перед правкой файлов автоматически создаётся резервная копия.\n\
Строгие правила безопасности: никогда не отключай антивирус/Защитник Windows, брандмауэр, UAC и не пытайся обходить UAC.\n\n\
{env}"
    ))
}

fn run_loop(inner: &Arc<SessionInner>, cancel: Arc<CancelToken>) {
    let terminal = {
        let remote_peers: Mutex<Vec<Peer>> = Mutex::new(Vec::new());
        struct Cleanup<'a> {
            inner: &'a SessionInner,
            remote_peers: &'a Mutex<Vec<Peer>>,
        }
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                let peers = std::mem::take(&mut *self.remote_peers.lock().unwrap());
                for p in peers {
                    let _ = self.inner.node.call(
                        p,
                        Request::AgentActivity {
                            active: false,
                            label: String::new(),
                            ttl_sec: 0,
                        },
                        "",
                    );
                }
                self.inner.running.store(false, Ordering::Release);
            }
        }
        let _cleanup = Cleanup {
            inner,
            remote_peers: &remote_peers,
        };
        run_loop_inner(inner, &cancel, &remote_peers)
    };
    // `running` уже сброшен и плашки сняты до отправки финального события,
    // поэтому следующий `Session::send()` сразу после `Done`/`Stopped` не словит гонку.
    let _ = inner.tx.send(terminal);
}

fn run_loop_inner(
    inner: &Arc<SessionInner>,
    cancel: &Arc<CancelToken>,
    remote_peers: &Mutex<Vec<Peer>>,
) -> AgentEvent {
    let profile = match load_profile(&inner.node.profile, &inner.profile_id) {
        Ok(p) => p,
        Err(e) => return AgentEvent::Error(format!("{e:#}")),
    };
    let secret = profile.api_key.clone();
    let _banner_guard = inner.node.agent.begin_local_run(
        &crate::i18n::trs(format!("Агент · {}", profile.name)),
        Arc::clone(cancel),
    );
    let _ = inner.node.audit(&crate::i18n::trs(format!(
        "Агент старт · профиль {} ({})",
        profile.name,
        profile.kind.label()
    )));

    let specs = tool_specs();
    let system_prompt = build_system_prompt(&inner.node);

    for _step in 0..crate::prefs::get().agent_max_steps {
        if cancel.is_stopped() || inner.node.stopped() {
            let _ = inner
                .node
                .audit(crate::i18n::tr("Агент остановлен пользователем"));
            return AgentEvent::Stopped;
        }

        let snapshot = inner.history.lock().unwrap().clone();
        let mut sink = EventSink {
            tx: &inner.tx,
            secret: &secret,
        };
        let turn = match stream_turn(
            &profile,
            &system_prompt,
            &snapshot,
            &specs,
            cancel,
            &mut sink,
        ) {
            Ok(t) => t,
            Err(e) => {
                if cancel.is_stopped() {
                    let _ = inner
                        .node
                        .audit(crate::i18n::tr("Агент остановлен во время ответа модели"));
                    return AgentEvent::Stopped;
                }
                let clean = redact_secrets(&format!("{e:#}"), &[&secret]);
                let _ = inner
                    .node
                    .audit(&crate::i18n::trs(format!("Агент ошибка модели: {clean}")));
                return AgentEvent::Error(clean);
            }
        };

        if cancel.is_stopped() {
            let _ = inner
                .node
                .audit(crate::i18n::tr("Агент остановлен пользователем"));
            return AgentEvent::Stopped;
        }

        inner.history.lock().unwrap().push(ChatMessage::Assistant {
            text: turn.text.clone(),
            tool_calls: turn.tool_calls.clone(),
        });

        if turn.tool_calls.is_empty() {
            let _ = inner.node.audit(crate::i18n::tr("Агент завершил шаг"));
            return AgentEvent::Done;
        }

        let allow_web = inner
            .allow_web_override
            .lock()
            .unwrap()
            .unwrap_or(profile.allow_web);
        let ctx = ToolContext {
            node: &inner.node,
            allow_web,
            cancel,
            remote_peers_touched: remote_peers,
        };

        for tc in turn.tool_calls {
            if cancel.is_stopped() || inner.node.stopped() {
                let _ = inner.node.audit(crate::i18n::tr(
                    "Агент остановлен перед вызовом инструмента",
                ));
                return AgentEvent::Stopped;
            }

            let id = inner.next_id.fetch_add(1, Ordering::Relaxed);
            let device = tc
                .args
                .get("device")
                .or_else(|| tc.args.get("dest_device"))
                .and_then(|v| v.as_str())
                .unwrap_or("local")
                .to_string();

            let _ = inner.tx.send(AgentEvent::ToolCall {
                id,
                device: device.clone(),
                tool: tc.name.clone(),
                args: tc.args.clone(),
            });

            if let Err(reason) = check_hard_forbidden(&tc.name, &tc.args) {
                let msg = redact_secrets(&format!("{reason:#}"), &[&secret]);
                let _ = inner.node.audit(&crate::i18n::trs(format!(
                    "Агент ЗАПРЕТ [{device}] {}: {msg}",
                    tc.name
                )));
                let _ = inner.tx.send(AgentEvent::ToolResult {
                    id,
                    ok: false,
                    output: msg.clone(),
                });
                inner.history.lock().unwrap().push(ChatMessage::ToolResult {
                    call_id: tc.call_id,
                    name: tc.name,
                    output: msg,
                    ok: false,
                });
                continue;
            }

            let (dangerous, summary) = classify_tool(&tc.name, &device, &tc.args);
            let mode = *inner.mode.lock().unwrap();

            if needs_approval(mode, dangerous) {
                let request_id = inner.next_id.fetch_add(1, Ordering::Relaxed);
                let (atx, arx) = mpsc::channel();
                inner.approvals.lock().unwrap().insert(request_id, atx);
                let _ = inner.tx.send(AgentEvent::NeedApproval {
                    request_id,
                    device: device.clone(),
                    summary: summary.clone(),
                    dangerous,
                });

                let decision = loop {
                    if cancel.is_stopped() || inner.node.stopped() {
                        inner.approvals.lock().unwrap().remove(&request_id);
                        return AgentEvent::Stopped;
                    }
                    match arx.recv_timeout(Duration::from_millis(40)) {
                        Ok(allow) => break allow,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break false,
                    }
                };

                if !decision {
                    let msg = crate::i18n::trs(format!("Отклонено пользователем: {summary}"));
                    let _ = inner.node.audit(&crate::i18n::trs(format!("Агент {msg}")));
                    let _ = inner.tx.send(AgentEvent::ToolResult {
                        id,
                        ok: false,
                        output: msg.clone(),
                    });
                    inner.history.lock().unwrap().push(ChatMessage::ToolResult {
                        call_id: tc.call_id,
                        name: tc.name,
                        output: msg,
                        ok: false,
                    });
                    continue;
                }
            }

            let exec = execute_tool(&ctx, &tc.name, &tc.args);
            let clean_output = redact_secrets(&exec.output, &[&secret]);

            if let Some(fc) = exec.file_changed {
                let _ = inner.tx.send(AgentEvent::FileChanged {
                    device: fc.device,
                    path: fc.path,
                    diff: redact_secrets(&fc.diff, &[&secret]),
                    backup: fc.backup,
                });
            }

            let _ = inner.tx.send(AgentEvent::ToolResult {
                id,
                ok: exec.ok,
                output: clean_output.clone(),
            });

            if exec.stopped || cancel.is_stopped() {
                let _ = inner.node.audit(&crate::i18n::trs(format!(
                    "Агент остановлен посреди инструмента {}",
                    tc.name
                )));
                return AgentEvent::Stopped;
            }

            inner.history.lock().unwrap().push(ChatMessage::ToolResult {
                call_id: tc.call_id,
                name: tc.name,
                output: clean_output,
                ok: exec.ok,
            });
        }
    }

    AgentEvent::Error(crate::i18n::tr("Достигнут лимит шагов агента (24)").into())
}
