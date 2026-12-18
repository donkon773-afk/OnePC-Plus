//! Протокол нейросетей и инструменты агента OnePC Plus (этап 5 v2).
//! Экспортирует публичный контракт для окна агента (этап 6):
//! `Session`, `AccessMode`, `Attachment`, `AgentEvent`, а также `profiles`.

// Публичный контракт `Session` / `AgentEvent` / `tools` / `llm` потребляется окном агента (этап 6).
#![allow(dead_code, unused_imports)]

pub mod banner;
pub mod cli;
pub mod http;
pub mod llm;
pub mod mcp;
pub mod policy;
pub mod profiles;
pub mod run;
pub mod tools;
pub mod ui;
pub mod window;

#[cfg(test)]
mod tests;

pub use banner::AgentNodeState;
#[allow(dead_code)]
pub use policy::AccessMode;
#[allow(dead_code)]
pub use run::Session;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum AgentEvent {
    Text(String),
    Thinking(String),
    ToolCall {
        id: u64,
        device: String,
        tool: String,
        args: serde_json::Value,
    },
    ToolResult {
        id: u64,
        ok: bool,
        output: String,
    },
    FileChanged {
        device: String,
        path: String,
        diff: String,
        backup: String,
    },
    NeedApproval {
        request_id: u64,
        device: String,
        summary: String,
        dangerous: bool,
    },
    Done,
    Stopped,
    Error(String),
}
