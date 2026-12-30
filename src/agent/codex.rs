//! codex without an adapter: the `codex` program's own `app-server`, spoken
//! to in json lines, turned into acp for the panel. runs in process like
//! the claude bridge; the program does the model calls and the tools.
//!
//! - out to codex: `initialize`, `thread/start`, `model/list`, `turn/start`,
//!   `turn/interrupt`, and answers to its approval requests.
//! - in from codex: `item/started` / `item/completed` for messages, commands
//!   and edits, `item/agentMessage/delta` while text streams, `turn/completed`
//!   at the end of a turn, and `item/*/requestApproval` asking first.
//! - files codex edits are read before and after, and handed to ligase as a
//!   write with the old text, so they can be looked over.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::acp::{Fail, Incoming};
use super::claude::{cut, prompt_content};

const SESSION: &str = "codex";
/// longest line taken from the program; past it the line is dropped.
const MAX_LINE: usize = 8 * 1024 * 1024;
/// most of a command's output shown in the panel.
const MAX_SHOWN: usize = 4000;
/// biggest file read to remember before an edit.
const MAX_BEFORE: u64 = 4 * 1024 * 1024;
/// how long a call to codex may take before it counts as lost.
const CALL_WAIT: Duration = Duration::from_secs(60);

/// codex's modes, the ones its own cli offers: id, name, what it lets
/// through.
const MODES: [(&str, &str, &str); 3] = [
    (
        "read-only",
        "Read only",
        "Reads and answers, asks before any change",
    ),
    (
        "auto",
        "Auto",
        "Edits and runs commands in the folder, asks to go outside it",
    ),
    (
        "full-access",
        "Full access",
        "Edits and runs anything, anywhere, without asking",
    ),
];

/// a mode's approval policy, sandbox for a new thread, and sandbox policy
/// for a turn.
fn policy(mode: &str) -> (&'static str, &'static str, Value) {
    match mode {
        "read-only" => (
            "on-request",
            "read-only",
            json!({"type": "readOnly", "networkAccess": false}),
        ),
        "full-access" => (
            "never",
            "danger-full-access",
            json!({"type": "dangerFullAccess"}),
        ),
        _ => (
            "on-request",
            "workspace-write",
            json!({"type": "workspaceWrite", "writableRoots": [], "networkAccess": false,
                "excludeTmpdirEnvVar": false, "excludeSlashTmp": false}),
        ),
    }
}

struct Link {
    out: Sender<Incoming>,
    wake: Box<dyn Fn() + Send + Sync>,
    /// ligase's answers to what the bridge asked it.
    waiting: Mutex<HashMap<String, Sender<Result<Value, String>>>>,
    /// codex's answers to what the bridge asked it.
    calls: Mutex<HashMap<u64, Sender<Result<Value, String>>>>,
    next: AtomicU64,
    /// the program's stdin, while it runs.
    to_codex: Mutex<Option<ChildStdin>>,
    /// the prompt waiting for its turn to end.
    prompt: Mutex<Option<u64>>,
    thread: Mutex<Option<String>>,
    /// the turn going, to interrupt.
    turn: Mutex<Option<String>>,
    mode: Mutex<&'static str>,
    model: Mutex<Option<String>>,
    /// messages that came as deltas; their whole copy is not shown again.
    streamed: Mutex<HashSet<String>>,
    /// files as they were before an edit, by item.
    before: Mutex<HashMap<String, Vec<(PathBuf, String)>>>,
    /// what each tool item is, said short, for approval prompts.
    titles: Mutex<HashMap<String, String>>,
    /// the last error codex gave up on, to say why a turn failed.
    failure: Mutex<Option<String>>,
    /// the tail of the program's stderr, to say why it stopped.
    said: Mutex<String>,
}

impl Link {
    fn new(out: Sender<Incoming>, wake: Box<dyn Fn() + Send + Sync>) -> Self {
        Self {
            out,
            wake,
            waiting: Mutex::default(),
            calls: Mutex::default(),
            next: AtomicU64::new(1),
            to_codex: Mutex::default(),
            prompt: Mutex::default(),
            thread: Mutex::default(),
            turn: Mutex::default(),
            mode: Mutex::new("auto"),
            model: Mutex::default(),
            streamed: Mutex::default(),
            before: Mutex::default(),
            titles: Mutex::default(),
            failure: Mutex::default(),
            said: Mutex::default(),
        }
    }

    fn send(&self, message: Incoming) {
        let _ = self.out.send(message);
        (self.wake)();
    }

    fn update(&self, update: Value) {
        self.send(Incoming::Note(
            "session/update".to_owned(),
            json!({"sessionId": SESSION, "update": update}),
        ));
    }

    /// asks ligase and waits for the answer.
    fn ask(&self, method: &str, params: Value, wait: Duration) -> Result<Value, String> {
        let id = format!("x{}", self.next.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = channel();
        if let Ok(mut w) = self.waiting.lock() {
            w.insert(id.clone(), tx);
        }
        self.send(Incoming::Request(
            Value::String(id.clone()),
            method.to_owned(),
            params,
        ));
        let answer = rx
            .recv_timeout(wait)
            .map_err(|_| "no answer from the editor".to_owned());
        if let Ok(mut w) = self.waiting.lock() {
            w.remove(&id);
        }
        answer?
    }

    /// one json line to the program.
    fn write(&self, line: &Value) -> bool {
        let Ok(mut slot) = self.to_codex.lock() else {
            return false;
        };
        let Some(stdin) = slot.as_mut() else {
            return false;
        };
        let mut text = line.to_string();
        text.push('\n');
        stdin
            .write_all(text.as_bytes())
            .and_then(|()| stdin.flush())
            .is_ok()
    }

    /// asks codex and waits for its answer.
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = channel();
        if let Ok(mut c) = self.calls.lock() {
            c.insert(id, tx);
        }
        let answer = if self.write(&json!({"id": id, "method": method, "params": params})) {
            rx.recv_timeout(CALL_WAIT)
                .map_err(|_| format!("codex gave no answer to {method}"))
                .and_then(|r| r)
        } else {
            Err(stopped(self))
        };
        if let Ok(mut c) = self.calls.lock() {
            c.remove(&id);
        }
        answer
    }

    /// the prompt's turn is over.
    fn finish(&self, result: Result<Value, Fail>) {
        if let Ok(mut t) = self.turn.lock() {
            t.take();
        }
        if let Some(id) = self.prompt.lock().ok().and_then(|mut p| p.take()) {
            self.send(Incoming::Reply(id, result));
        }
    }

    fn mode(&self) -> &'static str {
        self.mode.lock().map_or("auto", |m| *m)
    }
}

fn modes_json(current: &str) -> Value {
    json!({
        "currentModeId": current,
        "availableModes": MODES.iter().map(|(id, name, about)| json!({"id": id, "name": name, "description": about})).collect::<Vec<_>>(),
    })
}

/// codex's model list as acp models, hidden ones left out.
fn models_json(list: &Value, current: &str) -> Value {
    let models: Vec<Value> = list["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| !m["hidden"].as_bool().unwrap_or(false))
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            Some(json!({
                "modelId": id,
                "name": m["displayName"].as_str().unwrap_or(id),
                "description": m["description"].as_str().unwrap_or(""),
            }))
        })
        .take(32)
        .collect();
    json!({"currentModelId": current, "availableModels": models})
}

fn fail(message: impl Into<String>) -> Fail {
    Fail {
        code: -32603,
        message: message.into(),
    }
}

/// runs the bridge on the lines ligase sends, until the pipe closes.
/// `program` is the `codex` found on PATH with `app-server` after it.
pub fn serve(
    program: (PathBuf, Vec<String>),
    cwd: PathBuf,
    lines: Receiver<String>,
    out: Sender<Incoming>,
    wake: Box<dyn Fn() + Send + Sync>,
) {
    let link = Arc::new(Link::new(out, wake));
    let mut child: Option<Child> = None;
    for line in lines {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = message["method"].as_str();
        let id = message.get("id").cloned();
        match (method, id) {
            (Some(method), Some(id)) => {
                let Some(id) = id.as_u64() else { continue };
                let reply = |result: Result<Value, Fail>| link.send(Incoming::Reply(id, result));
                match method {
                    "initialize" => reply(Ok(json!({
                        "protocolVersion": 1,
                        "agentCapabilities": {"loadSession": false},
                        "authMethods": [],
                    }))),
                    "session/new" => {
                        if child.is_none() {
                            match start(&program, &cwd, &link) {
                                Ok(c) => child = Some(c),
                                Err(why) => {
                                    reply(Err(fail(why)));
                                    continue;
                                }
                            }
                        }
                        reply(open_thread(&link, &cwd).map_err(fail));
                    }
                    "session/set_mode" => {
                        let asked = message["params"]["modeId"].as_str().unwrap_or("");
                        match MODES.iter().find(|(m, ..)| *m == asked) {
                            Some((m, ..)) => {
                                if let Ok(mut mode) = link.mode.lock() {
                                    *mode = m;
                                }
                                reply(Ok(json!({})));
                                link.update(json!({"sessionUpdate": "current_mode_update", "currentModeId": m}));
                            }
                            None => reply(Err(Fail {
                                code: -32602,
                                message: format!("no mode {asked}"),
                            })),
                        }
                    }
                    "session/set_model" => {
                        // the next turn asks for it
                        let asked = message["params"]["modelId"].as_str().unwrap_or("");
                        if let Ok(mut model) = link.model.lock() {
                            *model = (!asked.is_empty()).then(|| asked.to_owned());
                        }
                        reply(Ok(json!({})));
                    }
                    "session/prompt" => {
                        if let Ok(mut p) = link.prompt.lock() {
                            *p = Some(id);
                        }
                        if let Ok(mut f) = link.failure.lock() {
                            f.take();
                        }
                        if let Err(why) = start_turn(&link, &message["params"]["prompt"], &cwd) {
                            link.finish(Err(fail(why)));
                        }
                    }
                    _ => reply(Err(Fail {
                        code: -32601,
                        message: format!("{method} is not supported"),
                    })),
                }
            }
            (Some("session/cancel"), None) => {
                let thread = link.thread.lock().ok().and_then(|t| t.clone());
                let turn = link.turn.lock().ok().and_then(|t| t.clone());
                if let (Some(thread), Some(turn)) = (thread, turn) {
                    let link = Arc::clone(&link);
                    std::thread::spawn(move || {
                        let _ = link.call(
                            "turn/interrupt",
                            json!({"threadId": thread, "turnId": turn}),
                        );
                    });
                }
            }
            (None, Some(Value::String(id))) => {
                let result = match message.get("error") {
                    Some(e) => Err(e["message"].as_str().unwrap_or("failed").to_owned()),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                if let Some(tx) = link.waiting.lock().ok().and_then(|mut w| w.remove(&id)) {
                    let _ = tx.send(result);
                }
            }
            _ => {}
        }
    }
    // the panel let go: stdin closes, the program gets a moment, then goes
    if let Ok(mut s) = link.to_codex.lock() {
        s.take();
    }
    if let Some(mut c) = child {
        for _ in 0..40 {
            if !matches!(c.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// handshake, a thread in `cwd`, and the models: the answer to
/// `session/new`.
fn open_thread(link: &Link, cwd: &Path) -> Result<Value, String> {
    link.call(
        "initialize",
        json!({"clientInfo": {"name": "ligase", "title": "Ligase", "version": env!("CARGO_PKG_VERSION")}, "capabilities": null}),
    )?;
    link.write(&json!({"method": "initialized"}));
    let mode = link.mode();
    let (approval, sandbox, _) = policy(mode);
    let started = link.call(
        "thread/start",
        json!({"cwd": cwd, "approvalPolicy": approval, "sandbox": sandbox}),
    )?;
    let thread = started["thread"]["id"]
        .as_str()
        .ok_or("codex started no thread")?
        .to_owned();
    if let Ok(mut t) = link.thread.lock() {
        *t = Some(thread);
    }
    let model = started["model"].as_str().unwrap_or("").to_owned();
    // no model list is no reason to stop
    let list = link.call("model/list", json!({})).unwrap_or(Value::Null);
    Ok(json!({
        "sessionId": SESSION,
        "modes": modes_json(mode),
        "models": models_json(&list, &model),
    }))
}

/// the acp prompt as one codex turn, with the mode and model asked for.
fn start_turn(link: &Link, prompt: &Value, cwd: &Path) -> Result<(), String> {
    let thread = link
        .thread
        .lock()
        .ok()
        .and_then(|t| t.clone())
        .ok_or("no codex thread")?;
    let input: Vec<Value> = prompt_content(prompt, cwd)
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .map(|text| json!({"type": "text", "text": text, "text_elements": []}))
        .collect();
    let (approval, _, sandbox) = policy(link.mode());
    let mut params = json!({
        "threadId": thread,
        "input": input,
        "approvalPolicy": approval,
        "sandboxPolicy": sandbox,
    });
    if let Some(model) = link.model.lock().ok().and_then(|m| m.clone()) {
        params["model"] = json!(model);
    }
    let started = link.call("turn/start", params)?;
    if let (Some(turn), Ok(mut t)) = (started["turn"]["id"].as_str(), link.turn.lock()) {
        *t = Some(turn.to_owned());
    }
    Ok(())
}

/// what stopped the program, from its stderr, or that it did.
fn stopped(link: &Link) -> String {
    let said = link.said.lock().map(|s| s.clone()).unwrap_or_default();
    said.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map_or_else(
            || "codex stopped".to_owned(),
            |l| l.chars().take(300).collect(),
        )
}

/// starts `codex app-server` with its readers.
fn start(program: &(PathBuf, Vec<String>), cwd: &Path, link: &Arc<Link>) -> Result<Child, String> {
    let mut cmd = Command::new(&program.0);
    cmd.args(&program.1)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = super::agent_path() {
        cmd.env("PATH", path);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| format!("codex: {e}"))?;
    let (Some(stdin), Some(stdout), Some(mut stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill();
        return Err("codex: no pipes".to_owned());
    };
    if let Ok(mut s) = link.to_codex.lock() {
        *s = Some(stdin);
    }
    let tail = Arc::clone(link);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 1024];
        while let Ok(n) = stderr.read(&mut chunk) {
            if n == 0 {
                break;
            }
            if let Ok(mut t) = tail.said.lock() {
                t.push_str(&String::from_utf8_lossy(&chunk[..n]));
                if t.len() > 4096 {
                    let mut cut = t.len() - 4096;
                    while !t.is_char_boundary(cut) {
                        cut += 1;
                    }
                    t.drain(..cut);
                }
            }
        }
    });
    let reader = Arc::clone(link);
    std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match (&mut lines)
                .take(MAX_LINE as u64)
                .read_until(b'\n', &mut buf)
            {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if let Ok(v) = serde_json::from_slice::<Value>(&buf) {
                route(&reader, v);
            }
        }
        // the program went: calls and a turn still waiting end with why
        let why = stopped(&reader);
        if let Ok(mut calls) = reader.calls.lock() {
            for (_, tx) in calls.drain() {
                let _ = tx.send(Err(why.clone()));
            }
        }
        reader.finish(Err(fail(why)));
        if let Ok(mut s) = reader.to_codex.lock() {
            s.take();
        }
    });
    Ok(child)
}

/// one line from codex: an answer, a request, or a notification.
fn route(link: &Arc<Link>, v: Value) {
    match (v["method"].as_str(), v.get("id").and_then(Value::as_u64)) {
        (None, Some(id)) => {
            let result = match v.get("error") {
                Some(e) => Err(e["message"].as_str().unwrap_or("codex failed").to_owned()),
                None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
            };
            if let Some(tx) = link.calls.lock().ok().and_then(|mut c| c.remove(&id)) {
                let _ = tx.send(result);
            }
        }
        (Some(method), Some(id)) => {
            let method = method.to_owned();
            let link = Arc::clone(link);
            // asking the person can take a while; the reader goes on
            std::thread::spawn(move || {
                let answer = match request(&link, &method, &v["params"]) {
                    Some(result) => json!({"id": id, "result": result}),
                    None => {
                        json!({"id": id, "error": {"code": -32601, "message": "not supported by ligase"}})
                    }
                };
                link.write(&answer);
            });
        }
        (Some(method), None) => note(link, method, &v["params"]),
        (None, None) => {}
    }
}

/// a tool item said short, and its acp kind; none for items that are not
/// tools.
fn tool(item: &Value) -> Option<(String, &'static str)> {
    let s = |k: &str| item[k].as_str().unwrap_or("");
    Some(match item["type"].as_str()? {
        "commandExecution" => (format!("Run {}", cut(s("command"), 120)), "execute"),
        "fileChange" => {
            let names: Vec<String> = changes(item)
                .iter()
                .map(|p| {
                    p.file_name().map_or_else(
                        || p.display().to_string(),
                        |n| n.to_string_lossy().into_owned(),
                    )
                })
                .collect();
            (format!("Edit {}", cut(&names.join(", "), 120)), "edit")
        }
        "mcpToolCall" => (format!("{}: {}", s("server"), s("tool")), "other"),
        "webSearch" => (format!("Search the web for {}", s("query")), "search"),
        _ => return None,
    })
}

/// the files a file change item touches.
fn changes(item: &Value) -> Vec<PathBuf> {
    item["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["path"].as_str())
        .map(PathBuf::from)
        .take(64)
        .collect()
}

/// a file's text now, or empty when it is not there or too big.
fn read_small(path: &Path) -> String {
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.len() <= MAX_BEFORE)
        .and_then(|_| std::fs::read_to_string(path).ok())
        .unwrap_or_default()
}

/// one notification from codex.
fn note(link: &Arc<Link>, method: &str, p: &Value) {
    match method {
        "item/agentMessage/delta" => {
            if let (Some(item), Ok(mut s)) = (p["itemId"].as_str(), link.streamed.lock()) {
                s.insert(item.to_owned());
            }
            link.update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": p["delta"]}}));
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            link.update(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": p["delta"]}}));
        }
        "item/started" => {
            let item = &p["item"];
            let Some((title, kind)) = tool(item) else {
                return;
            };
            let id = item["id"].as_str().unwrap_or("").to_owned();
            let mut update = json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "title": title,
                "kind": kind,
                "status": "in_progress",
            });
            if kind == "edit" {
                let paths = changes(item);
                update["locations"] = paths.iter().map(|p| json!({"path": p})).collect();
                // read before codex writes, to show the edit with its old text
                let old: Vec<(PathBuf, String)> = paths
                    .into_iter()
                    .map(|path| {
                        let text = read_small(&path);
                        (path, text)
                    })
                    .collect();
                if let Ok(mut b) = link.before.lock() {
                    b.insert(id.clone(), old);
                }
            }
            if let Ok(mut t) = link.titles.lock() {
                t.insert(id, title);
            }
            link.update(update);
        }
        "item/completed" => completed(link, &p["item"]),
        "error" if !p["willRetry"].as_bool().unwrap_or(false) => {
            let why = p["error"]["message"].as_str().unwrap_or("codex failed");
            if let Ok(mut f) = link.failure.lock() {
                *f = Some(why.chars().take(500).collect());
            }
        }
        "turn/completed" => {
            let turn = &p["turn"];
            let result = match turn["status"].as_str() {
                Some("interrupted") => Ok(json!({"stopReason": "cancelled"})),
                Some("failed") => {
                    let said = link.failure.lock().ok().and_then(|mut f| f.take());
                    let why = turn["error"]["message"]
                        .as_str()
                        .map(str::to_owned)
                        .or(said)
                        .unwrap_or_else(|| "codex failed".to_owned());
                    Err(fail(why.chars().take(500).collect::<String>()))
                }
                _ => Ok(json!({"stopReason": "end_turn"})),
            };
            link.finish(result);
        }
        _ => {}
    }
}

/// an item finished: a message's text when it didn't stream, a tool's
/// result, an edit handed to ligase.
fn completed(link: &Arc<Link>, item: &Value) {
    let id = item["id"].as_str().unwrap_or("").to_owned();
    match item["type"].as_str() {
        Some("agentMessage") => {
            let streamed = link.streamed.lock().is_ok_and(|mut s| s.remove(&id));
            let text = item["text"].as_str().unwrap_or("");
            if !streamed && !text.is_empty() {
                link.update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}));
            }
        }
        Some("commandExecution") => {
            let status = item["status"].as_str().unwrap_or("");
            let failed = matches!(status, "failed" | "declined")
                || item["exitCode"].as_i64().is_some_and(|c| c != 0);
            let output = item["aggregatedOutput"].as_str().unwrap_or("");
            link.update(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "status": if failed { "failed" } else { "completed" },
                "content": [{"type": "content", "content": {"type": "text", "text": cut(output, MAX_SHOWN)}}],
            }));
        }
        Some("fileChange") => {
            let done = item["status"].as_str() == Some("completed");
            link.update(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "status": if done { "completed" } else { "failed" },
            }));
            let before = link.before.lock().ok().and_then(|mut b| b.remove(&id));
            if let (Some(before), true) = (before, done) {
                let link = Arc::clone(link);
                std::thread::spawn(move || {
                    for (path, old) in before {
                        let Ok(now) = std::fs::read_to_string(&path) else {
                            continue;
                        };
                        if now != old {
                            let _ = link.ask(
                                "fs/write_text_file",
                                json!({"sessionId": SESSION, "path": path, "content": now, "_meta": {"before": old}}),
                                Duration::from_secs(60),
                            );
                        }
                    }
                });
            }
        }
        Some("mcpToolCall" | "webSearch") => {
            let failed = !item["error"].is_null() || item["status"].as_str() == Some("failed");
            link.update(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "status": if failed { "failed" } else { "completed" },
            }));
        }
        _ => {}
    }
}

/// the answer to a codex request, or none for ones ligase can't take.
fn request(link: &Link, method: &str, p: &Value) -> Option<Value> {
    let (title, kind) = match method {
        "item/commandExecution/requestApproval" => {
            let title = p["command"]
                .as_str()
                .map_or_else(|| title_of(link, p), |c| format!("Run {}", cut(c, 120)));
            (title, "execute")
        }
        "item/fileChange/requestApproval" => (title_of(link, p), "edit"),
        _ => return None,
    };
    let answer = link
        .ask(
            "session/request_permission",
            json!({
                "sessionId": SESSION,
                "toolCall": {"toolCallId": p["itemId"], "title": title, "kind": kind},
                "options": [
                    {"optionId": "once", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "always", "name": "Always allow", "kind": "allow_always"},
                    {"optionId": "no", "name": "Don't", "kind": "reject_once"},
                ],
            }),
            Duration::from_secs(60 * 60),
        )
        .ok()
        .and_then(|a| a["outcome"]["optionId"].as_str().map(str::to_owned))
        .unwrap_or_default();
    Some(json!({"decision": decision(&answer)}))
}

/// what an approval request is about: the item's title, else a plain word.
fn title_of(link: &Link, p: &Value) -> String {
    let item = p["itemId"].as_str().unwrap_or("");
    link.titles
        .lock()
        .ok()
        .and_then(|t| t.get(item).cloned())
        .or_else(|| p["reason"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "Change files".to_owned())
}

/// the person's answer as codex's decision.
fn decision(answer: &str) -> &'static str {
    match answer {
        "once" => "accept",
        "always" => "acceptForSession",
        _ => "decline",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_link() -> (Arc<Link>, Receiver<Incoming>) {
        let (out, rx) = channel();
        let link = Arc::new(Link::new(out, Box::new(|| {})));
        if let Ok(mut p) = link.prompt.lock() {
            *p = Some(7);
        }
        (link, rx)
    }

    fn updates(rx: &Receiver<Incoming>) -> Vec<Value> {
        rx.try_iter()
            .filter_map(|m| match m {
                Incoming::Note(_, p) => Some(p["update"].clone()),
                _ => None,
            })
            .collect()
    }

    fn reply(rx: &Receiver<Incoming>) -> Option<Result<Value, String>> {
        rx.try_iter().find_map(|m| match m {
            Incoming::Reply(7, r) => Some(r.map_err(|f| f.message)),
            _ => None,
        })
    }

    #[test]
    fn streamed_text_shows_once_and_commands_become_calls() {
        let (link, rx) = test_link();
        note(
            &link,
            "item/agentMessage/delta",
            &json!({"itemId": "m1", "delta": "hi"}),
        );
        note(
            &link,
            "item/completed",
            &json!({"item": {"type": "agentMessage", "id": "m1", "text": "hi"}}),
        );
        // a message that never streamed still shows
        note(
            &link,
            "item/completed",
            &json!({"item": {"type": "agentMessage", "id": "m2", "text": "whole"}}),
        );
        note(
            &link,
            "item/started",
            &json!({"item": {"type": "commandExecution", "id": "c1", "command": "cargo test"}}),
        );
        note(
            &link,
            "item/completed",
            &json!({"item": {"type": "commandExecution", "id": "c1", "status": "completed", "exitCode": 101, "aggregatedOutput": "1 failed"}}),
        );
        let u = updates(&rx);
        let texts: Vec<&str> = u
            .iter()
            .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
            .filter_map(|u| u["content"]["text"].as_str())
            .collect();
        assert_eq!(texts, ["hi", "whole"]);
        assert!(u.iter().any(|u| u["sessionUpdate"] == "tool_call"
            && u["title"] == "Run cargo test"
            && u["kind"] == "execute"));
        assert!(
            u.iter()
                .any(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "failed"),
            "a nonzero exit is a failure"
        );
    }

    #[test]
    fn a_turn_ends_done_cancelled_or_with_why() {
        let (link, rx) = test_link();
        note(
            &link,
            "turn/completed",
            &json!({"turn": {"status": "completed"}}),
        );
        assert_eq!(reply(&rx), Some(Ok(json!({"stopReason": "end_turn"}))));

        let (link, rx) = test_link();
        note(
            &link,
            "turn/completed",
            &json!({"turn": {"status": "interrupted"}}),
        );
        assert_eq!(reply(&rx), Some(Ok(json!({"stopReason": "cancelled"}))));

        let (link, rx) = test_link();
        note(
            &link,
            "error",
            &json!({"error": {"message": "not signed in: run codex login"}, "willRetry": false}),
        );
        note(
            &link,
            "turn/completed",
            &json!({"turn": {"status": "failed", "error": null}}),
        );
        let failed = reply(&rx).expect("a reply").expect_err("failed");
        assert!(failed.contains("codex login"), "{failed}");
    }

    #[test]
    fn retried_errors_do_not_fail_the_turn() {
        let (link, rx) = test_link();
        note(
            &link,
            "error",
            &json!({"error": {"message": "busy"}, "willRetry": true}),
        );
        note(
            &link,
            "turn/completed",
            &json!({"turn": {"status": "completed"}}),
        );
        assert_eq!(reply(&rx), Some(Ok(json!({"stopReason": "end_turn"}))));
    }

    #[test]
    fn modes_map_to_sandboxes_and_answers_to_decisions() {
        assert_eq!(policy("read-only").1, "read-only");
        assert_eq!(policy("auto").1, "workspace-write");
        assert_eq!(policy("full-access").0, "never");
        assert_eq!(
            policy("anything else").1,
            "workspace-write",
            "auto is the default"
        );
        assert_eq!(decision("once"), "accept");
        assert_eq!(decision("always"), "acceptForSession");
        assert_eq!(decision(""), "decline", "no answer is no");
    }

    #[test]
    fn hidden_models_stay_out_of_the_list() {
        let list = json!({"data": [
            {"id": "a", "displayName": "A", "description": "first", "hidden": false},
            {"id": "b", "displayName": "B", "hidden": true},
        ]});
        let models = models_json(&list, "a");
        assert_eq!(models["availableModels"].as_array().map(Vec::len), Some(1));
        assert_eq!(models["currentModelId"], "a");
        assert_eq!(models_json(&Value::Null, "")["availableModels"], json!([]));
    }

    #[test]
    fn an_edit_reaches_ligase_with_its_old_text() {
        let dir = std::env::temp_dir().join(format!("ligase-codex-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.rs");
        std::fs::write(&file, "old\n").unwrap();
        let (link, rx) = test_link();
        let item = json!({"type": "fileChange", "id": "f1", "status": "inProgress",
            "changes": [{"path": file, "kind": {"type": "update", "move_path": null}, "diff": ""}]});
        note(&link, "item/started", &json!({"item": item}));
        std::fs::write(&file, "new\n").unwrap();
        let mut done = item.clone();
        done["status"] = json!("completed");
        note(&link, "item/completed", &json!({"item": done}));
        let asked = (0..50).find_map(|_| {
            std::thread::sleep(Duration::from_millis(20));
            rx.try_iter().find_map(|m| match m {
                Incoming::Request(_, method, p) if method == "fs/write_text_file" => Some(p),
                _ => None,
            })
        });
        let _ = std::fs::remove_dir_all(&dir);
        let p = asked.expect("a write for ligase");
        assert_eq!(p["content"], "new\n");
        assert_eq!(p["_meta"]["before"], "old\n");
    }
}
