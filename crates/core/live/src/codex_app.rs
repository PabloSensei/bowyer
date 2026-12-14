//! Live Codex turns over `codex app-server --stdio` (newline-delimited JSON-RPC 2.0):
//! `initialize`, `initialized`, `thread/start` or `thread/resume`, `turn/start`.
//! Server notifications stream text, reasoning, command output and token counts; approval
//! and `requestUserInput` server requests surface to the window as [`LiveEvent::Permission`].

use std::collections::HashMap;
use std::io::Write;
use std::sync::mpsc;
use std::thread;

use futures_channel::mpsc::UnboundedSender;
use model::{Block, Entry, Role, ToolKind, ToolResult, Transcript, Usage};
use serde_json::{Value, json};

use crate::acp::{AskQuestion, PermissionAsk, Writer, elicit, parse_answers};
use crate::{ApiRetry, LiveEvent, Permission, TurnSpec, now_ms, prompt_entry, prompt_text};

fn text_list(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| match item {
            Value::String(s) => Some(s.as_str()),
            Value::Object(_) => item.get("text").and_then(Value::as_str),
            _ => None,
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn turn_input(spec: &TurnSpec) -> Vec<Value> {
    let mut input = Vec::new();
    let text = prompt_text(spec);
    let has_images = spec.attachments.iter().any(|a| a.image.is_some());
    if !text.is_empty() || !has_images {
        input.push(json!({"type": "text", "text": text}));
    }
    for attachment in &spec.attachments {
        if attachment.image.is_some() {
            input.push(json!({"type": "localImage", "path": attachment.path}));
        }
    }
    input
}

fn policy_for(permission: Permission) -> (&'static str, &'static str, Value) {
    match permission {
        Permission::Settings | Permission::AcceptEdits => ("on-request", "workspace-write", json!({"type": "workspaceWrite"})),
        Permission::Bypass => ("never", "danger-full-access", json!({"type": "dangerFullAccess"})),
    }
}

fn block_of_item(item: &Value, completed: bool) -> Option<Block> {
    let field = |name: &str| item.get(name).and_then(Value::as_str).unwrap_or("").to_owned();
    let id = field("id");
    let status = field("status");
    let failed = matches!(status.as_str(), "failed" | "declined");
    let finished = completed || matches!(status.as_str(), "completed" | "failed" | "declined");
    let call = |name: String, input: Value, result: Option<ToolResult>| Block::ToolCall {
        id: id.clone(),
        kind: ToolKind::classify(&name),
        name,
        input,
        result,
    };
    Some(match item.get("type").and_then(Value::as_str)? {
        "agentMessage" | "plan" => Block::Text { text: field("text") },
        "reasoning" => {
            let summary = text_list(item.get("summary"));
            let text = if summary.is_empty() { text_list(item.get("content")) } else { summary };
            Block::Thinking { text }
        }
        "commandExecution" => {
            let exit = item.get("exitCode").and_then(Value::as_i64);
            let done = finished || exit.is_some();
            let result = done.then(|| ToolResult {
                text: field("aggregatedOutput"),
                is_error: failed || exit.is_some_and(|code| code != 0),
            });
            call("shell".into(), json!({"command": field("command")}), result)
        }
        "fileChange" => {
            let changes = item.get("changes").cloned().unwrap_or(Value::Null);
            let lines: Vec<String> = changes
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| {
                    let kind = c.pointer("/kind/type").or_else(|| c.get("kind")).and_then(Value::as_str).unwrap_or("update");
                    format!("{kind} {}", c.get("path").and_then(Value::as_str).unwrap_or(""))
                })
                .collect();
            call("apply_patch".into(), json!({"changes": changes}), finished.then(|| ToolResult { text: lines.join("\n"), is_error: failed }))
        }
        "mcpToolCall" => {
            let name = format!("mcp__{}__{}", field("server"), field("tool"));
            let result = finished.then(|| match item.get("error").filter(|e| !e.is_null()) {
                Some(error) => ToolResult {
                    text: error.get("message").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| error.to_string()),
                    is_error: true,
                },
                None => ToolResult { text: text_list(item.pointer("/result/content")), is_error: failed },
            });
            call(name, item.get("arguments").cloned().unwrap_or(Value::Null), result)
        }
        "dynamicToolCall" => {
            let tool = field("tool");
            let result = finished.then(|| {
                let text = text_list(item.get("contentItems"));
                let ok = item.get("success").and_then(Value::as_bool).unwrap_or(!failed);
                ToolResult { text, is_error: !ok }
            });
            call(tool, item.get("arguments").cloned().unwrap_or(Value::Null), result)
        }
        "collabAgentToolCall" => {
            let tool = field("tool");
            let result = finished.then(|| {
                let ids: Vec<&str> = item
                    .get("receiverThreadIds")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                ToolResult { text: ids.join(", "), is_error: failed }
            });
            let mut input = serde_json::Map::new();
            if let Some(prompt) = item.get("prompt").filter(|p| !p.is_null()) {
                input.insert("prompt".into(), prompt.clone());
            }
            if let Some(model) = item.get("model").filter(|m| !m.is_null()) {
                input.insert("model".into(), model.clone());
            }
            Block::ToolCall { id, kind: ToolKind::Agent, name: tool, input: Value::Object(input), result }
        }
        "webSearch" => Block::ToolCall {
            id,
            kind: ToolKind::Web,
            name: "web_search".into(),
            input: json!({"query": field("query")}),
            result: finished.then(|| ToolResult { text: String::new(), is_error: false }),
        },
        "imageView" => Block::ToolCall {
            id,
            kind: ToolKind::Read,
            name: "view_image".into(),
            input: json!({"file_path": field("path")}),
            result: finished.then(|| ToolResult { text: String::new(), is_error: false }),
        },
        _ => return None,
    })
}

struct TurnState {
    turn: Transcript,
    /// Maps Codex item id -> index inside the assistant entry's blocks.
    items: HashMap<String, usize>,
    retrying: bool,
}

impl TurnState {
    fn new(prompt: &[Block]) -> Self {
        let mut turn = Transcript::default();
        turn.entries.push(prompt_entry(prompt, now_ms()));
        Self { turn, items: HashMap::new(), retrying: false }
    }

    fn answer(&mut self) -> &mut Vec<Block> {
        if self.turn.entries.last().is_none_or(|last| last.role != Role::Assistant) {
            self.turn.entries.push(Entry {
                id: "live-answer".into(),
                role: Role::Assistant,
                timestamp_ms: now_ms(),
                blocks: Vec::new(),
                model: None,
                usage: None,
                compact_summary: false,
            });
        }
        &mut self.turn.entries.last_mut().expect("an answer").blocks
    }

    fn upsert(&mut self, item_id: &str, block: Block) {
        if let Some(&ix) = self.items.get(item_id)
            && let Some(slot) = self.answer().get_mut(ix)
        {
            *slot = block;
            return;
        }
        let blocks = self.answer();
        let ix = blocks.len();
        blocks.push(block);
        if !item_id.is_empty() {
            self.items.insert(item_id.to_owned(), ix);
        }
    }

    fn append_text(&mut self, item_id: &str, delta: &str, thinking: bool) {
        if delta.is_empty() {
            return;
        }
        if let Some(&ix) = (!item_id.is_empty()).then(|| self.items.get(item_id)).flatten()
            && let Some(block) = self.answer().get_mut(ix)
        {
            match block {
                Block::Text { text } if !thinking => {
                    text.push_str(delta);
                    return;
                }
                Block::Thinking { text } if thinking => {
                    text.push_str(delta);
                    return;
                }
                _ => {}
            }
        }
        let blocks = self.answer();
        let ix = blocks.len();
        blocks.push(if thinking { Block::Thinking { text: delta.to_owned() } } else { Block::Text { text: delta.to_owned() } });
        if !item_id.is_empty() {
            self.items.insert(item_id.to_owned(), ix);
        }
    }

    fn append_command_output(&mut self, item_id: &str, delta: &str) {
        if delta.is_empty() || item_id.is_empty() {
            return;
        }
        if let Some(&ix) = self.items.get(item_id)
            && let Some(Block::ToolCall { result, .. }) = self.answer().get_mut(ix)
        {
            match result {
                Some(res) => res.text.push_str(delta),
                None => *result = Some(ToolResult { text: delta.to_owned(), is_error: false }),
            }
        }
    }

    /// Handles a server notification. Returns `Some(Err(msg))` when a turn terminates with error,
    /// `Some(Ok(()))` when it completes cleanly, or `None` while still in progress.
    fn take_notification(&mut self, method: &str, params: &Value, sender: &UnboundedSender<LiveEvent>) -> Option<Result<(), String>> {
        if self.retrying && method != "error" {
            self.retrying = false;
            let _ = sender.unbounded_send(LiveEvent::Retrying(None));
        }
        match method {
            "item/started" | "item/completed" => {
                let item = params.get("item").unwrap_or(&Value::Null);
                let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                if let Some(block) = block_of_item(item, method == "item/completed") {
                    self.upsert(id, block);
                    let _ = sender.unbounded_send(LiveEvent::Update(self.turn.clone()));
                }
            }
            "item/agentMessage/delta" => {
                let id = params.get("itemId").and_then(Value::as_str).unwrap_or("");
                let delta = params.get("delta").and_then(Value::as_str).unwrap_or("");
                self.append_text(id, delta, false);
                let _ = sender.unbounded_send(LiveEvent::Update(self.turn.clone()));
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                let id = params.get("itemId").and_then(Value::as_str).unwrap_or("");
                let delta = params.get("delta").and_then(Value::as_str).unwrap_or("");
                self.append_text(id, delta, true);
                let _ = sender.unbounded_send(LiveEvent::Update(self.turn.clone()));
            }
            "item/commandExecution/outputDelta" => {
                let id = params.get("itemId").and_then(Value::as_str).unwrap_or("");
                let delta = params.get("delta").and_then(Value::as_str).unwrap_or("");
                self.append_command_output(id, delta);
                let _ = sender.unbounded_send(LiveEvent::Update(self.turn.clone()));
            }
            "thread/tokenUsage/updated" => {
                if let Some(last) = params.pointer("/tokenUsage/last") {
                    let field = |name: &str| last.get(name).and_then(Value::as_u64).unwrap_or(0);
                    let cached = field("cachedInputTokens");
                    self.turn.last_usage = Some(Usage {
                        input: field("inputTokens").saturating_sub(cached),
                        output: field("outputTokens"),
                        cache_read: cached,
                        ..Default::default()
                    });
                }
            }
            "error" => {
                let msg = params
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("the turn failed")
                    .to_owned();
                if params.get("willRetry").and_then(Value::as_bool) == Some(true) {
                    self.retrying = true;
                    let _ = sender.unbounded_send(LiveEvent::Retrying(Some(ApiRetry {
                        attempt: 1,
                        max_retries: 5,
                        delay_ms: 0,
                        status: None,
                        error: model::shorten(&msg, 80),
                    })));
                } else {
                    return Some(Err(msg));
                }
            }
            "turn/completed" => {
                let status = params.pointer("/turn/status").and_then(Value::as_str).unwrap_or("completed");
                if status == "failed" {
                    let msg = params
                        .pointer("/turn/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("the turn failed")
                        .to_owned();
                    return Some(Err(msg));
                }
                return Some(Ok(()));
            }
            _ => {}
        }
        None
    }
}

fn handle_approval(writer: &Writer, request: Value, method: &str, params: &Value, permission: Permission, sender: &UnboundedSender<LiveEvent>) {
    let is_file = method == "item/fileChange/requestApproval";
    let is_exec = method == "item/commandExecution/requestApproval";
    let auto = matches!(permission, Permission::Bypass) || (permission == Permission::AcceptEdits && is_file);
    if auto {
        writer.send(&json!({"jsonrpc": "2.0", "id": request, "result": {"decision": "accept"}}));
        return;
    }
    let kind = if is_exec {
        "execute"
    } else if is_file {
        "edit"
    } else {
        "other"
    };
    let title = if is_exec {
        params
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| params.get("reason").and_then(Value::as_str))
            .unwrap_or("Run command")
            .to_owned()
    } else if is_file {
        params
            .get("reason")
            .and_then(Value::as_str)
            .or_else(|| params.get("grantRoot").and_then(Value::as_str))
            .unwrap_or("Edit files")
            .to_owned()
    } else {
        params
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("Grant additional permissions")
            .to_owned()
    };
    let tool_call_id = params
        .get("approvalId")
        .or_else(|| params.get("itemId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("codex-{request}"));

    let (options, granted_permissions) = if method == "item/permissions/requestApproval" {
        (
            vec![
                ("accept".to_owned(), "allow_once".to_owned(), String::new()),
                ("decline".to_owned(), "reject_once".to_owned(), String::new()),
            ],
            Some(params.get("permissions").cloned().unwrap_or_else(|| json!({}))),
        )
    } else {
        (
            vec![
                ("accept".to_owned(), "allow_once".to_owned(), String::new()),
                ("acceptForSession".to_owned(), "allow_always".to_owned(), String::new()),
                ("decline".to_owned(), "reject_once".to_owned(), String::new()),
            ],
            None,
        )
    };
    let (answer, answers) = mpsc::channel();
    let ask = PermissionAsk { tool_call_id, title, kind: kind.to_owned(), options, questions: Vec::new(), reply: answer };
    if sender.unbounded_send(LiveEvent::Permission(ask)).is_err() {
        let result = if granted_permissions.is_some() { json!({"permissions": {}}) } else { json!({"decision": "decline"}) };
        writer.send(&json!({"jsonrpc": "2.0", "id": request, "result": result}));
        return;
    }
    let writer = writer.clone();
    thread::spawn(move || {
        let decision = answers.recv().ok().flatten();
        let result = if let Some(perms) = granted_permissions {
            if matches!(decision.as_deref(), Some("accept" | "acceptForSession")) {
                json!({"permissions": perms, "scope": "turn"})
            } else {
                json!({"permissions": {}})
            }
        } else {
            let choice = match decision.as_deref() {
                Some(c @ ("accept" | "acceptForSession" | "decline" | "cancel")) => c,
                _ => "decline",
            };
            json!({"decision": choice})
        };
        writer.send(&json!({"jsonrpc": "2.0", "id": request, "result": result}));
    });
}

fn handle_user_input(writer: &Writer, request: Value, params: &Value, sender: &UnboundedSender<LiveEvent>) {
    let raw_questions = params.get("questions").and_then(Value::as_array).cloned().unwrap_or_default();
    if raw_questions.is_empty() {
        writer.send(&json!({"jsonrpc": "2.0", "id": request, "result": {"answers": {}}}));
        return;
    }
    let mut ids = Vec::with_capacity(raw_questions.len());
    let mut questions = Vec::with_capacity(raw_questions.len());
    for q in &raw_questions {
        let id = q.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
        let header = q.get("header").and_then(Value::as_str).unwrap_or("").to_owned();
        let text = q.get("question").and_then(Value::as_str).unwrap_or("").to_owned();
        let choices: Vec<String> = q
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|o| o.get("label").and_then(Value::as_str).map(str::to_owned))
            .collect();
        ids.push(id);
        questions.push(AskQuestion { text, header, choices, multi: false });
    }
    let refuse = ("cancel".to_owned(), "reject_once".to_owned(), String::new());
    let (title, options, shown_questions) = if let [single] = questions.as_slice()
        && !single.choices.is_empty()
    {
        let mut options: Vec<(String, String, String)> =
            single.choices.iter().enumerate().map(|(n, label)| (format!("choice:{n}"), "choice".to_owned(), label.clone())).collect();
        options.push(refuse);
        (single.text.clone(), options, Vec::new())
    } else {
        (questions[0].text.clone(), vec![refuse], questions.clone())
    };
    let tool_call_id = params
        .get("itemId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("codex-ask-{request}"));
    let (answer, answers) = mpsc::channel();
    let ask = PermissionAsk { tool_call_id, title, kind: "question".to_owned(), options, questions: shown_questions, reply: answer };
    if sender.unbounded_send(LiveEvent::Permission(ask)).is_err() {
        writer.send(&json!({"jsonrpc": "2.0", "id": request, "result": {"answers": {}}}));
        return;
    }
    let writer = writer.clone();
    thread::spawn(move || {
        let reply = answers.recv().ok().flatten();
        let parsed = match reply.as_deref() {
            Some(c) if c.starts_with("choice:") => c
                .strip_prefix("choice:")
                .and_then(|s| s.parse::<usize>().ok())
                .map(|n| vec![crate::acp::Answer { picked: vec![n], text: String::new() }]),
            Some(c) if c.starts_with("answers:") => parse_answers(c),
            _ => None,
        };
        let mut map = serde_json::Map::new();
        if let Some(given) = parsed {
            for ((id, q), ans) in ids.iter().zip(&questions).zip(given) {
                let mut picked_labels: Vec<String> = ans.picked.iter().filter_map(|&n| q.choices.get(n).cloned()).collect();
                let typed = ans.text.trim();
                if !typed.is_empty() {
                    picked_labels.push(typed.to_owned());
                }
                map.insert(id.clone(), json!({"answers": picked_labels}));
            }
        }
        writer.send(&json!({"jsonrpc": "2.0", "id": request, "result": {"answers": map}}));
    });
}

fn handle_server_request(writer: &Writer, request: Value, method: &str, params: &Value, permission: Permission, sender: &UnboundedSender<LiveEvent>) {
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" | "item/permissions/requestApproval" => {
            handle_approval(writer, request, method, params, permission, sender);
        }
        "item/tool/requestUserInput" => handle_user_input(writer, request, params, sender),
        "mcpServer/elicitation/request" => elicit(writer, request, params, sender),
        _ => {
            writer.send(&json!({"jsonrpc": "2.0", "id": request, "error": {"code": -32601, "message": "not offered by Bowyer"}}));
        }
    }
}

/// Runs one Codex turn over `codex app-server --stdio`. Returns the error that ended it, if any.
pub(crate) fn run_turn(
    stdin: impl Write + Send + 'static,
    mut lines: impl Iterator<Item = String>,
    spec: &TurnSpec,
    prompt: &[Block],
    sender: &UnboundedSender<LiveEvent>,
) -> Option<String> {
    let writer = Writer::new(stdin);
    let mut state = TurnState::new(prompt);
    let mut next_id = 0u64;

    let mut rpc = |method: &str, params: Value, state: &mut TurnState| -> Result<Value, String> {
        next_id += 1;
        let id = next_id;
        if !writer.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})) {
            return Err("codex closed its input".into());
        }
        for line in lines.by_ref() {
            let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
            let msg_method = message.get("method").and_then(Value::as_str);
            match (msg_method, message.get("id")) {
                (None, Some(answer)) if answer.as_u64() == Some(id) => {
                    return match message.get("error") {
                        Some(error) => Err(error.get("message").and_then(Value::as_str).unwrap_or("error").to_owned()),
                        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                    };
                }
                (Some(m), None) => {
                    let _ = state.take_notification(m, &message["params"], sender);
                }
                (Some(m), Some(req_id)) => handle_server_request(&writer, req_id.clone(), m, &message["params"], spec.permission, sender),
                _ => {}
            }
        }
        Err("codex exited".into())
    };

    let init = json!({
        "clientInfo": {"name": "bowyer", "title": "Bowyer", "version": env!("CARGO_PKG_VERSION")},
        "capabilities": {"experimentalApi": true},
    });
    if let Err(error) = rpc("initialize", init, &mut state) {
        return Some(format!("Codex initialize: {error}"));
    }
    writer.send(&json!({"jsonrpc": "2.0", "method": "initialized"}));

    let (approval_policy, sandbox_mode, sandbox_policy) = policy_for(spec.permission);
    let thread_id = if let Some(existing) = &spec.session {
        let mut params = serde_json::Map::new();
        params.insert("threadId".into(), json!(existing));
        params.insert("cwd".into(), json!(spec.cwd));
        params.insert("approvalPolicy".into(), json!(approval_policy));
        params.insert("sandbox".into(), json!(sandbox_mode));
        if let Some(model) = &spec.model {
            params.insert("model".into(), json!(model));
        }
        if let Err(error) = rpc("thread/resume", Value::Object(params), &mut state) {
            return Some(format!("Codex thread/resume: {error}"));
        }
        existing.clone()
    } else {
        let mut params = serde_json::Map::new();
        params.insert("cwd".into(), json!(spec.cwd));
        params.insert("approvalPolicy".into(), json!(approval_policy));
        params.insert("sandbox".into(), json!(sandbox_mode));
        if let Some(model) = &spec.model {
            params.insert("model".into(), json!(model));
        }
        match rpc("thread/start", Value::Object(params), &mut state) {
            Ok(result) => match result.pointer("/thread/id").and_then(Value::as_str) {
                Some(id) => id.to_owned(),
                None => return Some("Codex thread/start gave no thread id".into()),
            },
            Err(error) => return Some(format!("Codex thread/start: {error}")),
        }
    };
    let _ = sender.unbounded_send(LiveEvent::Session(thread_id.clone()));
    let _ = sender.unbounded_send(LiveEvent::Update(state.turn.clone()));

    let mut turn_params = serde_json::Map::new();
    turn_params.insert("threadId".into(), json!(thread_id));
    turn_params.insert("input".into(), Value::Array(turn_input(spec)));
    turn_params.insert("cwd".into(), json!(spec.cwd));
    turn_params.insert("approvalPolicy".into(), json!(approval_policy));
    turn_params.insert("sandboxPolicy".into(), sandbox_policy);
    if let Some(model) = &spec.model {
        turn_params.insert("model".into(), json!(model));
    }
    if let Some(effort) = &spec.effort {
        turn_params.insert("effort".into(), json!(effort));
    }
    if let Err(error) = rpc("turn/start", Value::Object(turn_params), &mut state) {
        return Some(error);
    }

    for line in lines {
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let method = message.get("method").and_then(Value::as_str);
        match (method, message.get("id")) {
            (Some(m), None) => {
                if let Some(outcome) = state.take_notification(m, &message["params"], sender) {
                    let _ = sender.unbounded_send(LiveEvent::Update(state.turn.clone()));
                    return outcome.err();
                }
            }
            (Some(m), Some(req_id)) => handle_server_request(&writer, req_id.clone(), m, &message["params"], spec.permission, sender),
            _ => {}
        }
    }
    Some("codex exited before turn completed".into())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use futures_channel::mpsc::unbounded;
    use model::HarnessKind;

    use super::*;

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn wait_reply(written: &Arc<Mutex<Vec<u8>>>, id: u64) -> Value {
        for _ in 0..100 {
            let text = String::from_utf8(written.lock().unwrap().clone()).unwrap();
            if let Some(found) = text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|m| m["id"] == id && m.get("result").is_some()) {
                return found;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("timed out waiting for reply {id}");
    }

    fn spec(session: Option<&str>, permission: Permission) -> TurnSpec {
        TurnSpec {
            harness: HarnessKind::Codex,
            cwd: "/w/app".into(),
            session: session.map(str::to_owned),
            prompt: "Add a.rs".into(),
            model: Some("gpt-6.3-astra".into()),
            effort: Some("xhigh".into()),
            permission,
            ssh: None,
            attachments: Vec::new(),
            ide: None,
            drop_turn: None,
            fork_at: None,
            mcp_config: None,
            chrome: false,
            ping: false,
        }
    }

    #[test]
    fn codex_app_turn_streams_blocks_asks_approvals_and_user_input() {
        let lines = [
            json!({"id": 1, "result": {"userAgent": "codex"}}),
            json!({"id": 2, "result": {"thread": {"id": "thr_1"}}}),
            json!({"id": 3, "result": {"turn": {"id": "turn_1", "status": "inProgress"}}}),
            json!({"method": "item/started", "params": {"item": {"id": "r1", "type": "reasoning", "summary": []}}}),
            json!({"method": "item/reasoning/summaryTextDelta", "params": {"itemId": "r1", "delta": "Inspecting."}}),
            json!({"method": "item/started", "params": {"item": {"id": "c1", "type": "commandExecution", "command": "ls", "status": "inProgress"}}}),
            json!({"id": 10, "method": "item/commandExecution/requestApproval", "params": {"itemId": "c1", "command": "ls", "startedAtMs": 1, "threadId": "thr_1", "turnId": "turn_1"}}),
            json!({"id": 11, "method": "item/fileChange/requestApproval", "params": {"itemId": "f1", "reason": "Write a.rs", "startedAtMs": 2, "threadId": "thr_1", "turnId": "turn_1"}}),
            json!({"method": "item/commandExecution/outputDelta", "params": {"itemId": "c1", "delta": "src\n"}}),
            json!({"method": "item/completed", "params": {"item": {"id": "c1", "type": "commandExecution", "command": "ls", "aggregatedOutput": "src\n", "exitCode": 0, "status": "completed"}}}),
            json!({"id": 12, "method": "item/tool/requestUserInput", "params": {"itemId": "q1", "threadId": "thr_1", "turnId": "turn_1", "isBlocking": true, "questions": [{"id": "style", "header": "Style", "question": "Pick one", "options": [{"label": "A", "description": "First"}, {"label": "B", "description": "Second"}]}]}}),
            json!({"method": "item/started", "params": {"item": {"id": "m1", "type": "agentMessage", "text": ""}}}),
            json!({"method": "item/agentMessage/delta", "params": {"itemId": "m1", "delta": "Done."}}),
            json!({"method": "thread/tokenUsage/updated", "params": {"threadId": "thr_1", "turnId": "turn_1", "tokenUsage": {"last": {"inputTokens": 2400, "cachedInputTokens": 1200, "outputTokens": 80, "reasoningOutputTokens": 40, "totalTokens": 2480}, "total": {"inputTokens": 2400, "cachedInputTokens": 1200, "outputTokens": 80, "reasoningOutputTokens": 40, "totalTokens": 2480}}}}),
            json!({"method": "turn/completed", "params": {"turn": {"id": "turn_1", "status": "completed"}}}),
        ]
        .map(|v| v.to_string());

        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = Sink(written.clone());
        let (sender, mut events) = unbounded();
        let reader = thread::spawn(move || run_turn(sink, lines.into_iter(), &spec(None, Permission::AcceptEdits), &[], &sender));

        let mut asked = Vec::new();
        let mut session = None;
        let mut last = None;
        while let Ok(Some(ev)) = loop {
            match events.try_recv() {
                Ok(item) => break Ok::<_, ()>(Some(item)),
                Err(_) => {
                    if reader.is_finished() {
                        break Ok(None);
                    }
                    thread::yield_now();
                }
            }
        } {
            match ev {
                LiveEvent::Session(id) => session = Some(id),
                LiveEvent::Permission(ask) => {
                    let id = ask.tool_call_id.clone();
                    asked.push((id.clone(), ask.kind.clone()));
                    if ask.kind == "question" {
                        ask.reply.send(Some("choice:1".into())).unwrap();
                    } else {
                        ask.reply.send(Some("accept".into())).unwrap();
                    }
                }
                LiveEvent::Update(turn) => last = Some(turn),
                _ => {}
            }
        }
        assert_eq!(reader.join().unwrap(), None);
        assert_eq!(session.as_deref(), Some("thr_1"));
        assert_eq!(asked, [("c1".into(), "execute".into()), ("q1".into(), "question".into())], "AcceptEdits auto-approved fileChange");

        assert_eq!(wait_reply(&written, 10)["result"], json!({"decision": "accept"}));
        assert_eq!(wait_reply(&written, 11)["result"], json!({"decision": "accept"}));
        assert_eq!(wait_reply(&written, 12)["result"], json!({"answers": {"style": {"answers": ["B"]}}}));

        let turn = last.unwrap();
        assert_eq!(turn.last_usage.map(|u| (u.input, u.cache_read, u.output)), Some((1200, 1200, 80)));
        let blocks = &turn.entries[1].blocks;
        assert!(matches!(&blocks[0], Block::Thinking { text } if text == "Inspecting."));
        assert!(matches!(&blocks[1], Block::ToolCall { kind: ToolKind::Shell, result: Some(r), .. } if r.text == "src\n" && !r.is_error));
        assert!(matches!(&blocks[2], Block::Text { text } if text == "Done."));
    }
}
