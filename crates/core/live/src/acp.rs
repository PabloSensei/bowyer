//! A turn over the Agent Client Protocol (newline-delimited JSON-RPC 2.0 on the harness's
//! standard streams): `initialize`, `session/new` or `session/resume`, the model as a
//! config option, one `session/prompt`. Updates become blocks of the turn; a
//! `session/request_permission` goes to the window, which answers through the channel of
//! the event, or is answered here when the mode of the turn allows the action.
//! Checked against `opencode acp` 2.3.

use std::io::Write;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_channel::mpsc::UnboundedSender;
use model::{Block, Entry, Role, ToolKind, ToolResult, Transcript, Usage};
use serde_json::{Value, json};

use crate::{LiveEvent, Permission, TurnSpec, now_ms, prompt_entry};

/// ACP version 1, the one agents speak.
const PROTOCOL_VERSION: u64 = 1;

/// A question of the agent before it acts: the tool call and the answers it offers.
#[derive(Clone, Debug)]
pub struct PermissionAsk {
    pub tool_call_id: String,
    /// What the agent calls the action: the command line for a shell call.
    pub title: String,
    /// `execute`, `edit`, `read`, `fetch`… as ACP names the kinds of tools.
    pub kind: String,
    /// The answers, in the agent's order: `(option id, kind, label)`, the kind being
    /// `allow_once`, `allow_always`, `reject_once` or `reject_always`.
    pub options: Vec<(String, String, String)>,
    /// The questions of a harness that asks the user (Claude's `AskUserQuestion` with
    /// several questions or several answers): the window shows each with its choices and
    /// answers with [`PermissionAsk::answers`]. Empty for a question about an action.
    pub questions: Vec<AskQuestion>,
    /// The chosen option id; `None`, or a dropped sender, cancels the question.
    pub reply: mpsc::Sender<Option<String>>,
}

/// One question of the harness to the user, with the labels of its choices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskQuestion {
    pub text: String,
    /// A short label of the question, if the harness gave one.
    pub header: String,
    pub choices: Vec<String>,
    /// Several choices may be picked.
    pub multi: bool,
}

/// The answer of the user to one question: the picked choices and a text of their own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Answer {
    pub picked: Vec<usize>,
    pub text: String,
}

impl Answer {
    /// Nothing picked and nothing written.
    pub fn is_empty(&self) -> bool {
        self.picked.is_empty() && self.text.trim().is_empty()
    }
}

impl PermissionAsk {
    /// The reply to a question of the harness: the answer to each of its questions, in
    /// order (one for a question shown with its choices as buttons).
    pub fn answers(answers: &[Answer]) -> String {
        let answers: Vec<Value> = answers.iter().map(|answer| json!({"picked": answer.picked, "text": answer.text.trim()})).collect();
        format!("answers:{}", Value::Array(answers))
    }
}

/// The answers of a reply made by [`PermissionAsk::answers`].
pub(crate) fn parse_answers(reply: &str) -> Option<Vec<Answer>> {
    let answers: Value = serde_json::from_str(reply.strip_prefix("answers:")?).ok()?;
    answers
        .as_array()?
        .iter()
        .map(|answer| {
            let picked = answer.get("picked")?.as_array()?.iter().map(|n| n.as_u64().map(|n| n as usize)).collect::<Option<Vec<usize>>>()?;
            let text = answer.get("text").and_then(Value::as_str).unwrap_or("").to_owned();
            Some(Answer { picked, text })
        })
        .collect()
}

/// Writes lines to the agent from the turn's thread and from the threads that wait for
/// the user's answers.
#[derive(Clone)]
pub(crate) struct Writer(Arc<Mutex<Box<dyn Write + Send>>>);

impl Writer {
    pub(crate) fn new(writer: impl Write + Send + 'static) -> Self {
        Self(Arc::new(Mutex::new(Box::new(writer))))
    }

    pub(crate) fn send(&self, message: &Value) -> bool {
        let Ok(mut out) = self.0.lock() else { return false };
        writeln!(out, "{message}").and_then(|_| out.flush()).is_ok()
    }
}

/// The option of `kind` the agent offered, if any.
fn option_of(options: &[(String, String, String)], kinds: &[&str]) -> Option<String> {
    kinds.iter().find_map(|kind| options.iter().find(|(_, k, _)| k == kind).map(|(id, _, _)| id.clone()))
}

/// The answer the mode of the turn gives by itself, without asking the user.
fn automatic_answer(permission: Permission, kind: &str, options: &[(String, String, String)]) -> Option<String> {
    let allowed = match permission {
        Permission::Settings => false,
        Permission::AcceptEdits => kind == "edit",
        Permission::Bypass => true,
    };
    if allowed { option_of(options, &["allow_once", "allow_always"]) } else { None }
}

fn tool_kind(kind: &str, name: &str) -> ToolKind {
    match kind {
        "execute" => ToolKind::Shell,
        "edit" | "delete" | "move" => ToolKind::Edit,
        "read" | "search" => ToolKind::Read,
        "fetch" => ToolKind::Web,
        _ => ToolKind::classify(name),
    }
}

fn text_of(content: &Value) -> Option<String> {
    match content.get("type")?.as_str()? {
        "text" => content.get("text").and_then(Value::as_str).map(str::to_owned),
        "content" => text_of(content.get("content")?),
        "diff" => Some(format!("edited {}", content.get("path").and_then(Value::as_str).unwrap_or(""))),
        _ => None,
    }
}

/// The text of a tool result: its content blocks, else the raw output.
fn output_of(update: &Value) -> Option<String> {
    let texts: Vec<String> = update.get("content").and_then(Value::as_array).into_iter().flatten().filter_map(text_of).collect();
    if !texts.is_empty() {
        return Some(texts.join("\n"));
    }
    match update.get("rawOutput")? {
        Value::String(text) => Some(text.clone()),
        Value::Null => None,
        other => other.get("output").and_then(Value::as_str).map(str::to_owned).or_else(|| Some(other.to_string())),
    }
}

/// The turn as it grows from `session/update` notifications.
pub(crate) struct TurnBuilder {
    pub turn: Transcript,
}

impl TurnBuilder {
    pub fn new(prompt: &[Block]) -> Self {
        let mut turn = Transcript::default();
        turn.entries.push(prompt_entry(prompt, now_ms()));
        Self { turn }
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

    fn tool_call(&mut self, id: &str) -> Option<&mut Block> {
        self.answer().iter_mut().find(|block| matches!(block, Block::ToolCall { id: other, .. } if other == id))
    }

    /// Takes one update; true when the turn changed.
    pub fn take(&mut self, update: &Value) -> bool {
        let field = |name: &str| update.get(name).and_then(Value::as_str).unwrap_or("").to_owned();
        match update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("") {
            kind @ ("agent_message_chunk" | "agent_thought_chunk") => {
                let Some(text) = update.get("content").and_then(text_of) else { return false };
                let thinking = kind == "agent_thought_chunk";
                let blocks = self.answer();
                match blocks.last_mut() {
                    Some(Block::Text { text: last }) if !thinking => last.push_str(&text),
                    Some(Block::Thinking { text: last }) if thinking => last.push_str(&text),
                    _ => blocks.push(if thinking { Block::Thinking { text } } else { Block::Text { text } }),
                }
                true
            }
            "tool_call" => {
                let id = field("toolCallId");
                let name = Some(field("name")).filter(|n| !n.is_empty()).unwrap_or_else(|| field("title"));
                let block = Block::ToolCall {
                    id: id.clone(),
                    kind: tool_kind(&field("kind"), &name),
                    name,
                    input: update.get("rawInput").cloned().unwrap_or(Value::Null),
                    result: None,
                };
                match self.tool_call(&id) {
                    Some(existing) => *existing = block,
                    None => self.answer().push(block),
                }
                self.take_status(&id, update);
                true
            }
            "tool_call_update" => {
                let id = field("toolCallId");
                if self.tool_call(&id).is_none() {
                    let name = field("title");
                    self.answer().push(Block::ToolCall { id: id.clone(), kind: tool_kind(&field("kind"), &name), name, input: Value::Null, result: None });
                }
                if let Some(Block::ToolCall { input, .. }) = self.tool_call(&id)
                    && let Some(raw) = update.get("rawInput").filter(|raw| !raw.is_null())
                {
                    *input = raw.clone();
                }
                self.take_status(&id, update);
                true
            }
            "usage_update" => {
                let used = update.get("used").and_then(Value::as_u64).unwrap_or(0);
                self.turn.last_usage = Some(Usage { input: used, ..Default::default() });
                if let Some(cost) = update.pointer("/cost/amount").and_then(Value::as_f64).filter(|c| *c > 0.0) {
                    self.turn.cost_usd = Some(cost);
                }
                false
            }
            _ => false,
        }
    }

    fn take_status(&mut self, id: &str, update: &Value) {
        let status = update.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(status, "completed" | "failed") {
            return;
        }
        let text = output_of(update).unwrap_or_default();
        if let Some(Block::ToolCall { result, .. }) = self.tool_call(id) {
            *result = Some(ToolResult { text, is_error: status == "failed" });
        }
    }
}

/// The prompt as ACP content: the text, pictures inline, other files as links.
fn prompt_content(spec: &TurnSpec) -> Vec<Value> {
    let mut content = Vec::new();
    // A picture alone is a prompt too; an empty text block is not.
    if !spec.prompt.is_empty() || spec.attachments.is_empty() {
        content.push(json!({"type": "text", "text": spec.prompt}));
    }
    for attachment in &spec.attachments {
        match &attachment.image {
            Some((media_type, bytes)) => content.push(json!({"type": "image", "mimeType": media_type, "data": BASE64.encode(bytes.as_slice())})),
            None => {
                let path = attachment.path.replace('\\', "/");
                let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
                content.push(json!({"type": "resource_link", "uri": file_uri(&path), "name": name}));
            }
        }
    }
    content
}

/// Runs one turn over the agent's streams. Returns the error that ended it, if any.
pub(crate) fn run_turn(
    stdin: impl Write + Send + 'static,
    mut lines: impl Iterator<Item = String>,
    spec: &TurnSpec,
    prompt: &[Block],
    sender: &UnboundedSender<LiveEvent>,
) -> Option<String> {
    let writer = Writer(Arc::new(Mutex::new(Box::new(stdin))));
    let mut builder = TurnBuilder::new(prompt);
    let mut next_id = 0u64;
    // Messages before the answer to `id`: updates go to the turn, questions to the window.
    // Updates of other sessions (a subagent's own session) are not this turn's answer; their
    // questions are still the user's to answer.
    let mut call = |method: &str, params: Value, builder: &mut TurnBuilder, quiet: bool, session: Option<&str>| -> Result<Value, String> {
        next_id += 1;
        let id = next_id;
        if !writer.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})) {
            return Err("the harness closed its input".into());
        }
        for line in lines.by_ref() {
            let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
            let method = message.get("method").and_then(Value::as_str);
            match (method, message.get("id")) {
                (None, Some(answer)) if answer.as_u64() == Some(id) => {
                    return match message.get("error") {
                        Some(error) => Err(error.get("message").and_then(Value::as_str).unwrap_or("error").to_owned()),
                        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                    };
                }
                (Some("session/update"), None) => {
                    let other = session.is_some_and(|session| message.pointer("/params/sessionId").and_then(Value::as_str).is_some_and(|id| id != session));
                    if !quiet && !other && builder.take(message.pointer("/params/update").unwrap_or(&Value::Null)) {
                        let _ = sender.unbounded_send(LiveEvent::Update(builder.turn.clone()));
                    }
                }
                (Some("session/request_permission"), Some(request)) => ask(&writer, request.clone(), &message["params"], spec.permission, sender),
                (Some("elicitation/create"), Some(request)) => elicit(&writer, request.clone(), &message["params"], sender),
                (Some(_), Some(request)) => {
                    // No file system or terminal was offered: the agent works on its own.
                    writer.send(&json!({"jsonrpc": "2.0", "id": request, "error": {"code": -32601, "message": "not offered by Bowyer"}}));
                }
                _ => {}
            }
        }
        Err("the harness exited".into())
    };

    let init = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "clientCapabilities": {
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "elicitation": {"form": {}},
        },
        "clientInfo": {"name": "bowyer", "version": env!("CARGO_PKG_VERSION")},
    });
    if let Err(error) = call("initialize", init, &mut builder, false, None) {
        return Some(format!("ACP initialize: {error}"));
    }
    let session = match &spec.session {
        Some(id) => {
            let params = json!({"sessionId": id, "cwd": spec.cwd, "mcpServers": []});
            // `resume` goes on without replaying the history; `load` replays it, and the
            // replay is not this turn.
            if call("session/resume", params.clone(), &mut builder, true, None).is_err()
                && let Err(error) = call("session/load", params, &mut builder, true, None)
            {
                return Some(format!("ACP session/load: {error}"));
            }
            id.clone()
        }
        None => match call("session/new", json!({"cwd": spec.cwd, "mcpServers": []}), &mut builder, false, None) {
            Ok(result) => match result.get("sessionId").and_then(Value::as_str) {
                Some(id) => id.to_owned(),
                None => return Some("ACP session/new gave no session id".into()),
            },
            Err(error) => return Some(format!("ACP session/new: {error}")),
        },
    };
    let _ = sender.unbounded_send(LiveEvent::Session(session.clone()));
    if let Some(model) = &spec.model {
        // The model as a config option (OpenCode), or by the older `session/set_model`
        // (Antigravity's `agy` has both).
        let params = json!({"sessionId": session, "configId": "model", "value": model});
        if let Err(error) = call("session/set_config_option", params, &mut builder, false, Some(&session)) {
            let params = json!({"sessionId": session, "modelId": model});
            if call("session/set_model", params, &mut builder, false, Some(&session)).is_err() {
                return Some(format!("the model {model}: {error}"));
            }
        }
    }
    let _ = sender.unbounded_send(LiveEvent::Update(builder.turn.clone()));
    let params = json!({"sessionId": session, "prompt": prompt_content(spec)});
    match call("session/prompt", params, &mut builder, false, Some(&session)) {
        Ok(result) => {
            let _ = sender.unbounded_send(LiveEvent::Update(builder.turn.clone()));
            match result.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn") {
                "end_turn" | "cancelled" => None,
                other => Some(format!("the turn ended: {other}")),
            }
        }
        Err(error) => Some(error),
    }
}

/// Answers a permission question at once when the mode allows the action; otherwise asks
/// the window and answers from another thread when the user has chosen.
fn ask(writer: &Writer, request: Value, params: &Value, permission: Permission, sender: &UnboundedSender<LiveEvent>) {
    let call = params.get("toolCall").unwrap_or(&Value::Null);
    let text = |value: &Value, name: &str| value.get(name).and_then(Value::as_str).unwrap_or("").to_owned();
    let options: Vec<(String, String, String)> = params
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|option| (text(option, "optionId"), text(option, "kind"), text(option, "name")))
        .filter(|(id, _, _)| !id.is_empty())
        .collect();
    let kind = text(call, "kind");
    let reply = move |writer: &Writer, choice: Option<String>| {
        let outcome = match choice {
            Some(option) => json!({"outcome": "selected", "optionId": option}),
            None => json!({"outcome": "cancelled"}),
        };
        writer.send(&json!({"jsonrpc": "2.0", "id": request, "result": {"outcome": outcome}}));
    };
    // A question without options cannot be answered: cancelling it lets the agent go on
    // instead of a card that waits for a choice nobody can make.
    if options.is_empty() {
        reply(writer, None);
        return;
    }
    if let Some(choice) = automatic_answer(permission, &kind, &options) {
        reply(writer, Some(choice));
        return;
    }
    let mut title = text(call, "title");
    if let Some(command) = call.pointer("/rawInput/command").and_then(Value::as_str) {
        title = command.to_owned();
    }
    let (answer, answers) = mpsc::channel();
    let ask = PermissionAsk { tool_call_id: text(call, "toolCallId"), title, kind, options, questions: Vec::new(), reply: answer };
    if sender.unbounded_send(LiveEvent::Permission(ask)).is_err() {
        reply(writer, None);
        return;
    }
    let writer = writer.clone();
    thread::spawn(move || reply(&writer, answers.recv().ok().flatten()));
}

struct ElicitField {
    key: String,
    other_key: Option<String>,
    text_only: bool,
    values: Vec<Value>,
    question: AskQuestion,
}

fn elicit_key_order(key: &str) -> (u8, u64, &str) {
    let base = key.strip_suffix("_other").unwrap_or(key);
    if let Some(rest) = base.strip_prefix('q')
        && !rest.is_empty()
        && let Ok(n) = rest.parse::<u64>()
    {
        return (0, n, key);
    }
    (1, 0, key)
}

fn enum_choices(schema: &Value) -> (Vec<String>, Vec<Value>) {
    for key in ["oneOf", "anyOf"] {
        if let Some(entries) = schema.get(key).and_then(Value::as_array) {
            let mut choices = Vec::new();
            let mut values = Vec::new();
            for entry in entries {
                let Some(val) = entry.get("const").cloned() else { continue };
                let label = entry
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| val.as_str().map(str::to_owned).unwrap_or_else(|| val.to_string()));
                choices.push(label);
                values.push(val);
            }
            if !choices.is_empty() {
                return (choices, values);
            }
        }
    }
    if let Some(items) = schema.get("enum").and_then(Value::as_array) {
        let names = schema.get("enumNames").and_then(Value::as_array);
        let mut choices = Vec::with_capacity(items.len());
        let mut values = Vec::with_capacity(items.len());
        for (ix, val) in items.iter().enumerate() {
            let label = names
                .and_then(|list| list.get(ix))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| val.as_str().map(str::to_owned).unwrap_or_else(|| val.to_string()));
            choices.push(label);
            values.push(val.clone());
        }
        return (choices, values);
    }
    (Vec::new(), Vec::new())
}

fn elicit_fields(params: &Value) -> Vec<ElicitField> {
    let message = params.get("message").and_then(Value::as_str).unwrap_or("").trim();
    let Some(props) = params.pointer("/requestedSchema/properties").and_then(Value::as_object) else {
        let text = if message.is_empty() { "Question".to_owned() } else { message.to_owned() };
        return vec![ElicitField {
            key: "answer".to_owned(),
            other_key: None,
            text_only: true,
            values: Vec::new(),
            question: AskQuestion { text, header: String::new(), choices: Vec::new(), multi: false },
        }];
    };
    let mut keys: Vec<&String> = props.keys().collect();
    keys.sort_by(|a, b| elicit_key_order(a).cmp(&elicit_key_order(b)));
    let mut fields = Vec::new();
    for key in keys {
        // `qN_other` is paired with `qN` as its write-in field rather than shown as a second card.
        if let Some(base) = key.strip_suffix("_other")
            && props.contains_key(base)
        {
            continue;
        }
        let prop = &props[key];
        let prop_type = prop.get("type").and_then(Value::as_str).unwrap_or("string");
        let title = prop.get("title").and_then(Value::as_str).unwrap_or("").trim();
        let desc = prop.get("description").and_then(Value::as_str).unwrap_or("").trim();
        let (multi, (choices, values)) = if prop_type == "array" {
            let inner = prop.get("items").unwrap_or(&Value::Null);
            (true, enum_choices(inner))
        } else if prop_type == "boolean" {
            (false, (vec!["Yes".to_owned(), "No".to_owned()], vec![json!(true), json!(false)]))
        } else {
            (false, enum_choices(prop))
        };
        let text_only = choices.is_empty();
        let text = if !title.is_empty() {
            title.to_owned()
        } else if !desc.is_empty() {
            desc.to_owned()
        } else if !message.is_empty() && fields.is_empty() {
            message.to_owned()
        } else {
            key.clone()
        };
        let header = if !title.is_empty() && !desc.is_empty() && title != desc { desc.to_owned() } else { String::new() };
        let other = format!("{key}_other");
        let other_key = props.contains_key(&other).then_some(other);
        fields.push(ElicitField {
            key: key.clone(),
            other_key,
            text_only,
            values,
            question: AskQuestion { text, header, choices, multi },
        });
    }
    if fields.is_empty() {
        let text = if message.is_empty() { "Question".to_owned() } else { message.to_owned() };
        fields.push(ElicitField {
            key: "answer".to_owned(),
            other_key: None,
            text_only: true,
            values: Vec::new(),
            question: AskQuestion { text, header: String::new(), choices: Vec::new(), multi: false },
        });
    }
    fields
}

/// Surfaces an ACP `elicitation/create` request (such as Antigravity's `ask_question`) to
/// the window as a question card and replies with the user's picks/write-in or decline.
pub(crate) fn elicit(writer: &Writer, request: Value, params: &Value, sender: &UnboundedSender<LiveEvent>) {
    let mode = params.get("mode").and_then(Value::as_str).unwrap_or("form");
    if mode != "form" {
        writer.send(&json!({"jsonrpc": "2.0", "id": request, "result": {"action": "decline"}}));
        return;
    }
    let fields = elicit_fields(params);
    let questions: Vec<AskQuestion> = fields.iter().map(|field| field.question.clone()).collect();
    let refuse = ("cancel".to_owned(), "reject_once".to_owned(), String::new());
    let (title, options, shown_questions) = if let [single] = questions.as_slice()
        && !single.multi
        && !single.choices.is_empty()
    {
        let mut options: Vec<(String, String, String)> =
            single.choices.iter().enumerate().map(|(n, label)| (format!("choice:{n}"), "choice".to_owned(), label.clone())).collect();
        options.push(refuse);
        (single.text.clone(), options, Vec::new())
    } else {
        (questions[0].text.clone(), vec![refuse], questions)
    };
    let tool_call_id = params
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("elicit-{request}"));
    let (answer, answers) = mpsc::channel();
    let ask = PermissionAsk { tool_call_id, title, kind: "question".to_owned(), options, questions: shown_questions, reply: answer };
    if sender.unbounded_send(LiveEvent::Permission(ask)).is_err() {
        writer.send(&json!({"jsonrpc": "2.0", "id": request, "result": {"action": "cancel"}}));
        return;
    }
    let writer = writer.clone();
    thread::spawn(move || {
        let reply = answers.recv().ok().flatten();
        let result = match reply.as_deref() {
            Some(choice) if choice.starts_with("choice:") => choice
                .strip_prefix("choice:")
                .and_then(|s| s.parse::<usize>().ok())
                .map(|n| vec![Answer { picked: vec![n], text: String::new() }]),
            Some(choice) if choice.starts_with("answers:") => parse_answers(choice),
            _ => None,
        };
        let payload = match result {
            Some(given) if given.len() == fields.len() && given.iter().any(|a| !a.is_empty()) => {
                let mut content = serde_json::Map::new();
                for (field, answer) in fields.iter().zip(given) {
                    let typed = answer.text.trim();
                    if field.text_only {
                        if !typed.is_empty() {
                            content.insert(field.key.clone(), json!(typed));
                        }
                        continue;
                    }
                    if !typed.is_empty() {
                        if let Some(other) = &field.other_key {
                            content.insert(other.clone(), json!(typed));
                        } else if !field.question.multi && answer.picked.is_empty() {
                            content.insert(field.key.clone(), json!(typed));
                        }
                    }
                    if field.question.multi {
                        let selected: Vec<Value> = answer.picked.iter().filter_map(|&ix| field.values.get(ix).cloned()).collect();
                        if !selected.is_empty() {
                            content.insert(field.key.clone(), Value::Array(selected));
                        }
                    } else if let Some(&ix) = answer.picked.first()
                        && let Some(val) = field.values.get(ix)
                    {
                        content.insert(field.key.clone(), val.clone());
                    }
                }
                json!({"action": "accept", "content": content})
            }
            _ => json!({"action": "decline"}),
        };
        writer.send(&json!({"jsonrpc": "2.0", "id": request, "result": payload}));
    });
}

/// The `file:` URI of a path, `/` or `\` separated: a space, `#`, `%` or a letter
/// outside ASCII in it is percent-encoded, as a URI needs, so the harness reads the path
/// back as it was.
fn file_uri(path: &str) -> String {
    let path = path.replace('\\', "/");
    let mut uri = String::from("file:///");
    for byte in path.trim_start_matches('/').bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~' | b':') {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

#[cfg(test)]
#[allow(deprecated)]
mod tests {
    use super::*;
    use crate::{Attachment, Permission, TurnSpec};
    use futures_channel::mpsc::unbounded;
    use model::HarnessKind;

    fn spec(session: Option<&str>, permission: Permission) -> TurnSpec {
        TurnSpec {
            harness: HarnessKind::OpenCode,
            session: session.map(str::to_owned),
            cwd: "/w/app".into(),
            prompt: "Run echo".into(),
            model: Some("opencode-go/deepseek-v4.1-flash".into()),
            effort: None,
            permission,
            ssh: None,
            attachments: vec![Attachment { path: "/w/app/notes.txt".into(), image: None }],
            ide: None,
            drop_turn: None,
            fork_at: None,
            mcp_config: None,
            chrome: false,
            ping: false,
        }
    }

    /// What `opencode acp` 2.3 sent in a real turn, shortened: a shell call that asks,
    /// its output, the answer and the usage.
    fn agent_lines(answer_to_prompt: u64) -> Vec<String> {
        [
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}"#.to_owned(),
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"ses_1"}}"#.to_owned(),
            r#"{"jsonrpc":"2.0","id":3,"result":{"configOptions":[]}}"#.to_owned(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_1","update":{"sessionUpdate":"tool_call","toolCallId":"c1","name":"shell","title":"shell","kind":"execute","status":"pending","rawInput":{}}}}"#.to_owned(),
            r#"{"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{"sessionId":"ses_1","toolCall":{"toolCallId":"c1","title":"echo hi","kind":"execute","rawInput":{"command":"echo hi"}},"options":[{"optionId":"once","kind":"allow_once","name":"Allow once"},{"optionId":"always","kind":"allow_always","name":"Always allow"},{"optionId":"reject","kind":"reject_once","name":"Reject"}]}}"#.to_owned(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_1","update":{"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"in_progress","kind":"execute","title":"echo hi","rawInput":{"command":"echo hi"}}}}"#.to_owned(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_1","update":{"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"completed","content":[{"type":"content","content":{"type":"text","text":"hi\n"}}],"rawOutput":{"metadata":{"exit":0}}}}}"#.to_owned(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_1","update":{"sessionUpdate":"agent_message_chunk","messageId":"m1","content":{"type":"text","text":"do"}}}}"#.to_owned(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_1","update":{"sessionUpdate":"agent_message_chunk","messageId":"m1","content":{"type":"text","text":"ne"}}}}"#.to_owned(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_1","update":{"sessionUpdate":"usage_update","used":9748,"size":1000000,"cost":{"amount":0,"currency":"USD"}}}}"#.to_owned(),
            format!(r#"{{"jsonrpc":"2.0","id":{answer_to_prompt},"result":{{"stopReason":"end_turn"}}}}"#),
        ]
        .to_vec()
    }

    /// The agent's input, kept for the test to read.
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

    /// The messages written so far: whole lines only, as another thread may be halfway
    /// through one.
    fn sent(sink: &Sink) -> Vec<Value> {
        let text = String::from_utf8_lossy(&sink.0.lock().unwrap()).into_owned();
        let whole = &text[..text.rfind('\n').map_or(0, |end| end + 1)];
        whole.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    #[test]
    fn a_turn_asks_the_window_and_answers_with_its_choice() {
        let sink = Sink::default();
        let (sender, mut events) = unbounded();
        let spec = spec(None, Permission::Settings);
        // The window chooses as soon as it is asked.
        let answering = std::thread::spawn(move || {
            loop {
                match events.try_next() {
                    Ok(Some(LiveEvent::Permission(ask))) => {
                        assert_eq!(ask.title, "echo hi");
                        assert_eq!(ask.kind, "execute");
                        assert_eq!(ask.options.len(), 3);
                        ask.reply.send(Some("once".into())).unwrap();
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => return,
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        });
        let error = run_turn(sink.clone(), agent_lines(4).into_iter(), &spec, &[Block::Text { text: "Run echo".into() }], &sender);
        assert_eq!(error, None);
        drop(sender);
        answering.join().unwrap();
        // The answer goes from another thread: give it a moment.
        for _ in 0..100 {
            if sent(&sink).iter().any(|m| m["id"] == 0) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let messages = sent(&sink);
        let methods: Vec<&str> = messages.iter().filter_map(|m| m["method"].as_str()).collect();
        assert_eq!(methods, ["initialize", "session/new", "session/set_config_option", "session/prompt"]);
        let prompt = &messages.iter().find(|m| m["method"] == "session/prompt").unwrap()["params"]["prompt"];
        assert_eq!(prompt[1]["type"], "resource_link");
        assert_eq!(prompt[1]["uri"], "file:///w/app/notes.txt");
        assert_eq!(file_uri("/w/my notes/über#1.txt"), "file:///w/my%20notes/%C3%BCber%231.txt");
        assert_eq!(file_uri(r"C:\w\a b.txt"), "file:///C:/w/a%20b.txt");
        let answer = messages.iter().find(|m| m["id"] == 0 && m.get("result").is_some()).expect("the question is answered");
        assert_eq!(answer["result"]["outcome"]["optionId"], "once");
    }

    /// Antigravity's `run_command` arrives with its command line and summary in the input:
    /// the running task is named by the summary, with the whole command kept for its row.
    #[test]
    fn antigravity_run_command_keeps_its_command_line() {
        let mut builder = TurnBuilder::new(&[Block::Text { text: "Run the tests".into() }]);
        assert!(builder.take(&json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "c1",
            "name": "run_command",
            "title": "run_command",
            "kind": "execute",
            "status": "pending",
            "rawInput": {
                "CommandLine": "cargo test --all",
                "Cwd": "/w/app",
                "toolAction": "Running",
                "toolSummary": "the tests"
            }
        })));
        let tasks = builder.turn.tasks(true);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, model::TaskStatus::Running);
        assert_eq!(tasks[0].title, "the tests");
        assert_eq!(tasks[0].command.as_deref(), Some("cargo test --all"));
    }

    /// A question with no options cannot be answered from the window: it is cancelled at
    /// once, so the agent goes on instead of waiting for a choice that cannot come.
    #[test]
    fn a_question_without_options_is_cancelled_at_once() {
        let sink = Sink::default();
        let (sender, mut events) = unbounded();
        let mut lines = agent_lines(4);
        lines[4] = r#"{"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{"sessionId":"ses_1","toolCall":{"toolCallId":"c1","title":"tap","kind":"execute","rawInput":{}},"options":[]}}"#.to_owned();
        let error = run_turn(sink.clone(), lines.into_iter(), &spec(None, Permission::Settings), &[], &sender);
        assert_eq!(error, None);
        let messages = sent(&sink);
        let answer = messages.iter().find(|m| m["id"] == 0 && m.get("result").is_some()).expect("answered at once");
        assert_eq!(answer["result"]["outcome"], json!({"outcome": "cancelled"}));
        let mut asked = false;
        while let Ok(Some(event)) = events.try_next() {
            if let LiveEvent::Permission(_) = event {
                asked = true;
            }
        }
        assert!(!asked, "no card is shown");
    }

    #[test]
    fn the_turn_becomes_blocks_and_bypass_answers_by_itself() {
        let sink = Sink::default();
        let (sender, mut events) = unbounded();
        let error = run_turn(sink.clone(), agent_lines(4).into_iter(), &spec(Some("ses_1"), Permission::Bypass), &[], &sender);
        assert_eq!(error, None);
        let messages = sent(&sink);
        assert_eq!(messages[1]["method"], "session/resume");
        let answer = messages.iter().find(|m| m["id"] == 0).expect("answered at once");
        assert_eq!(answer["result"]["outcome"]["optionId"], "once");
        let mut last = None;
        let mut asked = false;
        while let Ok(Some(event)) = events.try_next() {
            match event {
                LiveEvent::Update(turn) => last = Some(turn),
                LiveEvent::Permission(_) => asked = true,
                _ => {}
            }
        }
        assert!(!asked, "bypass never asks");
        let turn = last.unwrap();
        let blocks = &turn.entries.last().unwrap().blocks;
        assert!(matches!(&blocks[0], Block::ToolCall { kind: ToolKind::Shell, input, result: Some(r), .. } if input["command"] == "echo hi" && r.text == "hi\n"));
        assert!(matches!(&blocks[1], Block::Text { text } if text == "done"), "chunks join: {blocks:?}");
        assert_eq!(turn.last_usage.map(|u| u.context()), Some(9748));
    }

    /// A tiny ACP agent in Python: it asks before a command and says what it was told.
    const STUB_AGENT: &str = r#"
import json, sys
def send(m):
    sys.stdout.write(json.dumps(m) + "\n"); sys.stdout.flush()
for line in sys.stdin:
    m = json.loads(line)
    method, i = m.get("method"), m.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": i, "result": {"protocolVersion": 1}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": i, "result": {"sessionId": "stub-1"}})
    elif method == "session/set_config_option":
        send({"jsonrpc": "2.0", "id": i, "result": {}})
    elif method == "session/prompt":
        prompt = i
        send({"jsonrpc": "2.0", "id": 900, "method": "session/request_permission", "params": {"sessionId": "stub-1",
              "toolCall": {"toolCallId": "c1", "title": "uname", "kind": "execute", "rawInput": {"command": "uname -s"}},
              "options": [{"optionId": "yes", "kind": "allow_once", "name": "Allow"}, {"optionId": "no", "kind": "reject_once", "name": "No"}]}})
    elif i == 900:
        choice = m["result"]["outcome"].get("optionId")
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "stub-1", "update": {
              "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "chosen " + str(choice)}}}})
        send({"jsonrpc": "2.0", "id": prompt, "result": {"stopReason": "end_turn"}})
"#;

    /// The protocol both ways over SSH, with a question answered from the window's side:
    /// `BOWYER_SSH_HOST=user@host BOWYER_SSH_KEY=… cargo test -p live -- --ignored`. Puts a
    /// stub agent into the host's temporary folder; no harness or model runs.
    #[test]
    #[ignore = "needs an SSH host with python3"]
    fn a_turn_talks_acp_over_ssh() {
        use envs::Environment;
        use std::io::BufRead;
        let host = std::env::var("BOWYER_SSH_HOST").expect("BOWYER_SSH_HOST");
        let key = std::env::var_os("BOWYER_SSH_KEY").map(std::path::PathBuf::from);
        let ssh = envs::SshEnvironment::new(&host).with_identity(key);
        let stub = ssh.run("mktemp", &["-t", "bowyer-acp-stub.XXXXXX"], None).unwrap().trim().to_owned();
        ssh.run_with_input("sh", &["-c", "cat > \"$1\"", "sh", &stub], None, STUB_AGENT.as_bytes()).unwrap();
        let mut command = ssh.headless("python3", &["-u", &stub], Some("/tmp"));
        command.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok);
        let (sender, mut events) = unbounded();
        let answering = std::thread::spawn(move || {
            loop {
                match events.try_next() {
                    Ok(Some(LiveEvent::Permission(ask))) => {
                        assert_eq!(ask.title, "uname -s");
                        ask.reply.send(Some("yes".into())).unwrap();
                    }
                    Ok(Some(LiveEvent::Update(turn))) if turn.search_text(1000).contains("chosen yes") => return true,
                    Ok(Some(_)) => {}
                    Ok(None) => return false,
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        });
        let mut spec = spec(None, Permission::Settings);
        spec.attachments.clear();
        let error = run_turn(stdin, lines, &spec, &[], &sender);
        drop(sender);
        let _ = child.kill();
        let _ = ssh.run("rm", &["-f", "--", &stub], None);
        assert_eq!(error, None);
        assert!(answering.join().unwrap(), "the answer chosen in the window reached the agent over SSH");
    }

    #[test]
    fn a_subagent_session_stays_out_and_a_picture_alone_has_no_text() {
        let mut lines = agent_lines(4);
        lines.insert(7, r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_child","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"CHILD"}}}}"#.to_owned());
        let (sender, mut events) = unbounded();
        let error = run_turn(Sink::default(), lines.into_iter(), &spec(None, Permission::Bypass), &[], &sender);
        assert_eq!(error, None);
        let mut last = None;
        while let Ok(Some(event)) = events.try_next() {
            if let LiveEvent::Update(turn) = event {
                last = Some(turn);
            }
        }
        assert!(!last.unwrap().search_text(1000).contains("CHILD"));

        let mut picture = spec(None, Permission::Settings);
        picture.prompt.clear();
        picture.attachments = vec![Attachment { path: "/w/a.png".into(), image: Some(("image/png".into(), Arc::new(vec![1]))) }];
        let content = prompt_content(&picture);
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "image");
    }

    #[test]
    fn edits_pass_by_themselves_only_when_edits_are_accepted() {
        let options = vec![("once".to_owned(), "allow_once".to_owned(), String::new()), ("no".to_owned(), "reject_once".to_owned(), String::new())];
        assert_eq!(automatic_answer(Permission::AcceptEdits, "edit", &options).as_deref(), Some("once"));
        assert_eq!(automatic_answer(Permission::AcceptEdits, "execute", &options), None);
        assert_eq!(automatic_answer(Permission::Settings, "edit", &options), None);
        assert_eq!(automatic_answer(Permission::Bypass, "execute", &options).as_deref(), Some("once"));
    }

    fn wait_for_sent_result(written: &Arc<Mutex<Vec<u8>>>, id: u64) -> Value {
        for _ in 0..100 {
            let sent = String::from_utf8(written.lock().unwrap().clone()).unwrap();
            if let Some(found) = sent
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .find(|m| m["id"] == id && m.get("result").is_some())
            {
                return found;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("timed out waiting for reply to request {id}");
    }

    #[test]
    fn antigravity_elicitation_shows_question_and_replies_even_under_bypass() {
        let mut lines = agent_lines(4);
        lines.insert(
            4,
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "sessionId": "ses_1",
                    "toolCallId": "q_call_1",
                    "message": "Choose target version",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "q0": {
                                "type": "string",
                                "title": "Which version should we release?",
                                "oneOf": [
                                    {"const": "opt_0", "title": "0.2.0"},
                                    {"const": "opt_1", "title": "0.2.1"}
                                ]
                            },
                            "q0_other": {
                                "type": "string",
                                "title": "Other"
                            }
                        }
                    }
                }
            })
            .to_string(),
        );
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = Sink(written.clone());
        let (sender, mut events) = unbounded();
        let reader = thread::spawn(move || run_turn(sink, lines.into_iter(), &spec(None, Permission::Bypass), &[], &sender));
        let ask = loop {
            match events.try_next() {
                Ok(Some(LiveEvent::Permission(ask))) => break ask,
                Ok(Some(_)) => {}
                Ok(None) => panic!("the elicitation never arrived"),
                Err(_) => thread::yield_now(),
            }
        };
        assert_eq!((ask.tool_call_id.as_str(), ask.kind.as_str()), ("q_call_1", "question"));
        assert!(ask.questions.is_empty(), "single non-multi question renders choices as direct buttons");
        assert_eq!(ask.options[0].2, "0.2.0");
        ask.reply.send(Some("choice:0".into())).unwrap();
        assert_eq!(reader.join().unwrap(), None);

        let answer = wait_for_sent_result(&written, 7);
        assert_eq!(answer["result"], json!({"action": "accept", "content": {"q0": "opt_0"}}));
        let sent = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        let init = sent.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|m| m["method"] == "initialize").unwrap();
        assert_eq!(init["params"]["clientCapabilities"]["elicitation"]["form"], json!({}));
    }

    #[test]
    fn multi_question_elicitation_sorts_naturally_and_keeps_write_in() {
        let mut lines = agent_lines(4);
        lines.insert(
            4,
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "toolCallId": "q_call_multi",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "q0": {"type": "array", "title": "Targets?", "items": {"anyOf": [{"const": "win", "title": "Windows"}, {"const": "lin", "title": "Linux"}]}},
                            "q1": {"type": "string", "title": "Mode?", "oneOf": [{"const": "fast", "title": "Fast"}]},
                            "q1_other": {"type": "string", "title": "Custom mode"},
                            "q10": {"type": "string", "title": "Notes?"}
                        }
                    }
                }
            })
            .to_string(),
        );
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = Sink(written.clone());
        let (sender, mut events) = unbounded();
        let reader = thread::spawn(move || run_turn(sink, lines.into_iter(), &spec(None, Permission::Settings), &[], &sender));
        let ask = loop {
            match events.try_next() {
                Ok(Some(LiveEvent::Permission(ask))) => break ask,
                Ok(Some(_)) => {}
                Ok(None) => panic!("the elicitation never arrived"),
                Err(_) => thread::yield_now(),
            }
        };
        assert_eq!(ask.questions.len(), 3);
        assert_eq!(ask.questions[0].text, "Targets?");
        assert!(ask.questions[0].multi);
        assert_eq!(ask.questions[1].text, "Mode?");
        assert_eq!(ask.questions[2].text, "Notes?");
        ask.reply
            .send(Some(PermissionAsk::answers(&[
                Answer { picked: vec![0, 1], text: String::new() },
                Answer { picked: vec![], text: "custom".into() },
                Answer { picked: vec![], text: "ship it".into() },
            ])))
            .unwrap();
        assert_eq!(reader.join().unwrap(), None);

        let answer = wait_for_sent_result(&written, 9);
        assert_eq!(
            answer["result"],
            json!({"action": "accept", "content": {"q0": ["win", "lin"], "q1_other": "custom", "q10": "ship it"}})
        );
    }
}
