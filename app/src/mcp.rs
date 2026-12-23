//! Cordrust's MCP server (not in gravecord): lets an AI agent (Claude Code, Claude Desktop...) use the account through
//! the running app. Off by default; Settings > Cordrust > MCP turns it on and warns that automating a user account
//! breaks Discord's terms and can get it banned.
//!
//! The agent starts `cordrust --mcp` ([`bridge`]), which carries its stdio to this process over loopback TCP: the port
//! is in `<data dir>/mcp-port`, and the first line it sends is `{"token": ...}` with the token the settings page shows
//! (`CORDRUST_MCP_TOKEN` in the agent's configuration). After that the connection speaks MCP's JSON-RPC, one message
//! per line. Tool calls are answered on the UI thread from what the app already holds (`ui/mcp.rs`): nothing here
//! talks to Discord. Every call is rate limited per connection and written to the audit log the page shows.

use crate::net::Update;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc::UnboundedSender, oneshot, watch};

pub const ENABLED_KEY: &str = "mcp.enabled";
const TOKEN_KEY: &str = "mcp.token";
pub const DMS_KEY: &str = "mcp.allow_dms";
pub const TOKEN_ENV: &str = "CORDRUST_MCP_TOKEN";
const PORT_FILE: &str = "mcp-port";
const AUDIT_FILE: &str = "mcp-audit.log";
const PROTOCOL: &str = "2025-06-18";
/// A longer line is refused: no request of these tools comes near it.
const MAX_LINE: usize = 64 * 1024;
const AUDIT_KEPT: usize = 200;
/// The most messages one `read_messages` returns.
pub const MAX_READ: u64 = 50;
/// The longest message sent (Discord's limit without Nitro).
pub const MAX_CONTENT: usize = 2000;
const MAX_MENTIONS: usize = 3;
const SAME_CHANNEL_GAP: Duration = Duration::from_secs(5);
const REPEAT_WINDOW: Duration = Duration::from_secs(10 * 60);
const SENDS_PER_DAY: u32 = 100;
const NEW_DMS_PER_DAY: u32 = 10;

fn stored_bool(key: &str) -> bool {
    crate::storage::get(key)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

pub fn enabled() -> bool {
    stored_bool(ENABLED_KEY)
}

pub fn dms_allowed() -> bool {
    stored_bool(DMS_KEY)
}

pub fn set_dms_allowed(on: bool) {
    crate::storage::set(DMS_KEY, json!(on));
}

/// The token an agent must present, made on first use.
pub fn token() -> String {
    crate::storage::get(TOKEN_KEY)
        .and_then(|value| value.as_str().map(str::to_owned))
        .filter(|token| token.len() == 64)
        .unwrap_or_else(regenerate_token)
}

/// A new token: agents configured with the old one can no longer connect, and the connected ones are closed.
pub fn regenerate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::Fill::fill(&mut bytes, &mut rand::rng());
    let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    crate::storage::set(TOKEN_KEY, json!(token));
    if let Some(control) = CONTROL.get() {
        control.send_modify(|state| state.generation += 1);
    }
    token
}

/// What an agent's configuration starts: this executable (the AppImage itself, not its mount) with `--mcp`.
pub fn command() -> String {
    std::env::var_os("APPIMAGE")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_exe().ok())
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "cordrust".to_owned())
}

/// The `mcpServers` entry an agent needs, as JSON to paste.
pub fn client_config() -> String {
    let config = json!({
        "mcpServers": {
            "cordrust": {
                "command": command(),
                "args": ["--mcp"],
                "env": { TOKEN_ENV: token() },
            }
        }
    });
    serde_json::to_string_pretty(&config).unwrap_or_default()
}

// ---- tools ----

/// A tool call for the window, answered from the stores on the UI thread (`Root::mcp_call`).
pub struct Call {
    pub tool: String,
    pub args: Value,
    pub reply: oneshot::Sender<Result<Value, String>>,
}

fn id_arg(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

/// The tools of this phase: reads of what the app already holds. Ids are strings, as Discord's are too large for a
/// JSON number.
fn tools() -> Value {
    json!([
        {
            "name": "whoami",
            "description": "The Discord account Cordrust is signed in with.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "list_servers",
            "description": "The servers the account is in.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "list_channels",
            "description": "The channels of a server that the account can see.",
            "inputSchema": {
                "type": "object",
                "properties": { "server_id": id_arg("The server's id, from list_servers.") },
                "required": ["server_id"],
            },
        },
        {
            "name": "list_dms",
            "description": "The account's direct messages and group DMs, when Settings > Cordrust > MCP allows them.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "read_messages",
            "description": "The newest messages Cordrust has loaded for a channel, oldest first. Only what the app \
                            already shows: a channel never opened in Cordrust may have none, and nothing older is fetched.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel_id": id_arg("The channel's id, from list_channels or list_dms."),
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_READ, "default": 20 },
                },
                "required": ["channel_id"],
            },
        },
        {
            "name": "find_member",
            "description": "Members of a server whose name, nickname or username contains the text. Only members \
                            Cordrust has loaded (opening the server's member list in Cordrust loads more).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "server_id": id_arg("The server's id, from list_servers."),
                    "query": { "type": "string", "minLength": 1 },
                },
                "required": ["server_id", "query"],
            },
        },
        {
            "name": "send_message",
            "description": "Sends a message to a server channel or DM as the signed-in account, after showing it typing \
                            for a while, as a person would. Rate limited; no @everyone, @here or role mentions, at most \
                            3 user mentions, 2000 characters.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel_id": id_arg("The channel's id, from list_channels or list_dms."),
                    "content": { "type": "string", "minLength": 1, "maxLength": MAX_CONTENT },
                },
                "required": ["channel_id", "content"],
            },
        },
        {
            "name": "send_dm",
            "description": "Sends a direct message to a user who shares a server with the account (or already has a DM \
                            with it), opening the DM if needed. Same rules as send_message; new DMs are limited further.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "user_id": id_arg("The user's id, from find_member or read_messages."),
                    "content": { "type": "string", "minLength": 1, "maxLength": MAX_CONTENT },
                },
                "required": ["user_id", "content"],
            },
        },
    ])
}

fn known_tool(name: &str) -> bool {
    matches!(
        name,
        "whoami"
            | "list_servers"
            | "list_channels"
            | "list_dms"
            | "read_messages"
            | "find_member"
            | "send_message"
            | "send_dm"
    )
}

fn sends(tool: &str) -> bool {
    matches!(tool, "send_message" | "send_dm")
}

// ---- rate limits ----

/// A token bucket: `capacity` calls at once, refilled at `per_minute`.
#[derive(Clone, Debug)]
pub(crate) struct Bucket {
    capacity: f64,
    tokens: f64,
    per_second: f64,
    last: Instant,
}

impl Bucket {
    pub(crate) fn new(capacity: u32, per_minute: u32, now: Instant) -> Self {
        Self::at_rate(capacity, f64::from(per_minute) / 60., now)
    }

    pub(crate) fn at_rate(capacity: u32, per_second: f64, now: Instant) -> Self {
        Self {
            capacity: f64::from(capacity),
            tokens: f64::from(capacity),
            per_second,
            last: now,
        }
    }

    /// Takes one call, or says how long until one is free.
    pub(crate) fn take(&mut self, now: Instant) -> Result<(), Duration> {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.per_second).min(self.capacity);
        self.last = now;
        if self.tokens >= 1. {
            self.tokens -= 1.;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((1. - self.tokens) / self.per_second))
        }
    }
}

/// One connection's limits: every call, and the reads of messages on their own.
struct Limits {
    calls: Bucket,
    reads: Bucket,
}

impl Limits {
    fn new(now: Instant) -> Self {
        Self {
            calls: Bucket::new(20, 60, now),
            reads: Bucket::new(10, 30, now),
        }
    }

    fn take(&mut self, tool: &str, now: Instant) -> Result<(), Duration> {
        self.calls.take(now)?;
        if tool == "read_messages" {
            self.reads.take(now)?;
        }
        Ok(())
    }
}

// ---- sending ----

/// Why a message is refused before anything is asked of the window.
pub(crate) fn check_content(content: &str) -> Result<(), String> {
    if content.trim().is_empty() {
        return Err("the message is empty".to_owned());
    }
    if content.chars().count() > MAX_CONTENT {
        return Err(format!("the message is longer than {MAX_CONTENT} characters"));
    }
    let lower = content.to_lowercase();
    if lower.contains("@everyone") || lower.contains("@here") {
        return Err("@everyone and @here are not sent by agents".to_owned());
    }
    if content.contains("<@&") {
        return Err("role mentions are not sent by agents".to_owned());
    }
    let mentions = content
        .match_indices("<@")
        .filter(|(at, _)| {
            content[at + 2..]
                .chars()
                .next()
                .is_some_and(|next| next == '!' || next.is_ascii_digit())
        })
        .count();
    if mentions > MAX_MENTIONS {
        return Err(format!("at most {MAX_MENTIONS} user mentions per message"));
    }
    Ok(())
}

/// What every connection shares, so reconnecting starts nothing over: the pace of sends, new DMs, the day's counts and
/// the last message per destination.
pub(crate) struct Sending {
    sends: Bucket,
    new_dms: Bucket,
    day: chrono::NaiveDate,
    sent_today: u32,
    new_dms_today: u32,
    last: std::collections::HashMap<String, (Instant, String)>,
}

impl Sending {
    pub(crate) fn new(now: Instant, today: chrono::NaiveDate) -> Self {
        Self {
            sends: Bucket::new(2, 4, now),
            new_dms: Bucket::at_rate(3, 3. / 3600., now),
            day: today,
            sent_today: 0,
            new_dms_today: 0,
            last: std::collections::HashMap::new(),
        }
    }

    /// Takes one send to `target` (`channel:<id>` or `user:<id>`), or says why not and, when waiting helps, for how long.
    pub(crate) fn admit(
        &mut self,
        target: &str,
        content: &str,
        new_dm: bool,
        now: Instant,
        today: chrono::NaiveDate,
    ) -> Result<(), (String, Option<f64>)> {
        if today != self.day {
            self.day = today;
            self.sent_today = 0;
            self.new_dms_today = 0;
        }
        if let Some((at, previous)) = self.last.get(target) {
            let since = now.saturating_duration_since(*at);
            if previous == content && since < REPEAT_WINDOW {
                return Err(("the same message was just sent there".to_owned(), None));
            }
            if since < SAME_CHANNEL_GAP {
                return Err((
                    "rate_limited".to_owned(),
                    Some((SAME_CHANNEL_GAP - since).as_secs_f64().ceil()),
                ));
            }
        }
        if self.sent_today >= SENDS_PER_DAY {
            return Err((format!("the daily limit of {SENDS_PER_DAY} messages is reached"), None));
        }
        if new_dm && self.new_dms_today >= NEW_DMS_PER_DAY {
            return Err((format!("the daily limit of {NEW_DMS_PER_DAY} new DMs is reached"), None));
        }
        // Both buckets are looked at before either is taken from.
        let mut sends = self.sends.clone();
        let mut new_dms = self.new_dms.clone();
        sends
            .take(now)
            .map_err(|wait| ("rate_limited".to_owned(), Some(wait.as_secs_f64().ceil())))?;
        if new_dm {
            new_dms
                .take(now)
                .map_err(|wait| ("rate_limited".to_owned(), Some(wait.as_secs_f64().ceil())))?;
        }
        self.sends = sends;
        self.new_dms = new_dms;
        self.sent_today += 1;
        self.new_dms_today += u32::from(new_dm);
        self.last.insert(target.to_owned(), (now, content.to_owned()));
        Ok(())
    }
}

static SENDING: Mutex<Option<Sending>> = Mutex::new(None);

fn admit_send(target: &str, content: &str, new_dm: bool) -> Result<(), (String, Option<f64>)> {
    let now = Instant::now();
    let today = chrono::Local::now().date_naive();
    let mut sending = SENDING.lock().map_err(|_| ("busy".to_owned(), None))?;
    sending
        .get_or_insert_with(|| Sending::new(now, today))
        .admit(target, content, new_dm, now, today)
}

/// How long the account shows typing before a message of `chars` characters goes: about 5 a second, 2 to 12 seconds,
/// varied by `jitter` (0.8 to 1.2).
pub(crate) fn typing_delay(chars: usize, jitter: f64) -> Duration {
    Duration::from_secs_f64((chars as f64 / 5.).clamp(2., 12.) * jitter)
}

// ---- audit ----

#[derive(Clone, Debug)]
pub struct AuditEntry {
    pub at: chrono::DateTime<chrono::Local>,
    pub tool: String,
    pub outcome: String,
}

static AUDIT: Mutex<VecDeque<AuditEntry>> = Mutex::new(VecDeque::new());

/// The newest entries first.
pub fn audit() -> Vec<AuditEntry> {
    AUDIT
        .lock()
        .map(|log| log.iter().rev().cloned().collect())
        .unwrap_or_default()
}

fn record(tool: &str, outcome: &str) {
    let entry = AuditEntry {
        at: chrono::Local::now(),
        tool: tool.to_owned(),
        outcome: outcome.to_owned(),
    };
    if let Some(dir) = crate::storage::data_dir() {
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(AUDIT_FILE))
        {
            let _ = writeln!(file, "{} {} {}", entry.at.to_rfc3339(), entry.tool, entry.outcome);
        }
    }
    if let Ok(mut log) = AUDIT.lock() {
        if log.len() == AUDIT_KEPT {
            log.pop_front();
        }
        log.push_back(entry);
    }
}

// ---- server ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Control {
    on: bool,
    /// Bumped by a new token: connections made with the old one close.
    generation: u64,
}

static CONTROL: OnceLock<watch::Sender<Control>> = OnceLock::new();
static CONNECTED: AtomicUsize = AtomicUsize::new(0);

/// Agents connected now.
pub fn connected() -> usize {
    CONNECTED.load(Ordering::Relaxed)
}

/// Turns the server on or off (closing every connection), and keeps the choice.
pub fn set_enabled(on: bool) {
    crate::storage::set(ENABLED_KEY, json!(on));
    if let Some(control) = CONTROL.get() {
        control.send_modify(|state| state.on = on);
    }
}

/// The window of the current session. Switching accounts makes a new session with a new channel, so calls follow the
/// newest one rather than the one the server started with.
static WINDOW: Mutex<Option<UnboundedSender<Update>>> = Mutex::new(None);

/// The current session's window, else `fallback` (the tests, which start no session).
fn window_or(fallback: &UnboundedSender<Update>) -> UnboundedSender<Update> {
    WINDOW
        .lock()
        .ok()
        .and_then(|window| window.clone())
        .filter(|window| !window.is_closed())
        .unwrap_or_else(|| fallback.clone())
}

/// Starts the server thread, once, and points it at this session's window. It listens only while the setting is on.
/// Nothing in a capture run.
pub fn start(updates: UnboundedSender<Update>) {
    if crate::storage::is_capture_run() {
        return;
    }
    if let Ok(mut window) = WINDOW.lock() {
        *window = Some(updates.clone());
    }
    if CONTROL.get().is_some() {
        return;
    }
    let (sender, receiver) = watch::channel(Control {
        on: enabled(),
        generation: 0,
    });
    if CONTROL.set(sender).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("mcp".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(listen(updates, receiver));
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "the MCP thread did not start");
    }
}

fn port_file() -> Option<std::path::PathBuf> {
    crate::storage::data_dir().map(|dir| dir.join(PORT_FILE))
}

async fn listen(updates: UnboundedSender<Update>, mut control: watch::Receiver<Control>) {
    loop {
        while !control.borrow_and_update().on {
            if control.changed().await.is_err() {
                return;
            }
        }
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(%error, "the MCP server could not listen");
                if control.changed().await.is_err() {
                    return;
                }
                continue;
            }
        };
        let port = listener.local_addr().map(|addr| addr.port()).unwrap_or(0);
        if let Some(path) = port_file() {
            let _ = std::fs::write(&path, port.to_string());
        }
        tracing::info!(port, "MCP server listening");
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        tokio::spawn(connection(stream, updates.clone(), control.clone()));
                    }
                }
                changed = control.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    if !control.borrow().on {
                        break;
                    }
                }
            }
        }
        drop(listener);
        if let Some(path) = port_file() {
            let _ = std::fs::remove_file(path);
        }
        tracing::info!("MCP server stopped");
    }
}

/// Counts a connection while it lives and tells the window when that changes.
struct Presence(UnboundedSender<Update>);

impl Presence {
    fn new(updates: UnboundedSender<Update>) -> Self {
        CONNECTED.fetch_add(1, Ordering::Relaxed);
        let _ = window_or(&updates).send(Update::McpConnection(true));
        Self(updates)
    }
}

impl Drop for Presence {
    fn drop(&mut self) {
        CONNECTED.fetch_sub(1, Ordering::Relaxed);
        let _ = window_or(&self.0).send(Update::McpConnection(false));
    }
}

async fn connection(
    stream: tokio::net::TcpStream,
    updates: UnboundedSender<Update>,
    mut control: watch::Receiver<Control>,
) {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let generation = control.borrow().generation;
    // The first line is the token; anything else ends the connection without a word.
    let Ok(Ok(Some(first))) = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await else {
        return;
    };
    let presented = serde_json::from_str::<Value>(&first)
        .ok()
        .and_then(|value| value["token"].as_str().map(str::to_owned));
    if !presented.is_some_and(|presented| constant_eq(&presented, &token())) {
        record("connect", "refused: wrong token");
        return;
    }
    record("connect", "agent connected");
    let _presence = Presence::new(updates.clone());
    let mut limits = Limits::new(Instant::now());
    loop {
        let line = tokio::select! {
            line = lines.next_line() => line,
            changed = control.changed() => {
                let state = *control.borrow();
                if changed.is_err() || !state.on || state.generation != generation {
                    break;
                }
                continue;
            }
        };
        let Ok(Some(line)) = line else {
            break;
        };
        if line.len() > MAX_LINE {
            break;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            let error = rpc_error(Value::Null, -32700, "parse error");
            if send(&mut write, &error).await.is_err() {
                break;
            }
            continue;
        };
        if let Some(answer) = answer(&message, &mut limits, &updates).await
            && send(&mut write, &answer).await.is_err()
        {
            break;
        }
    }
    record("disconnect", "agent left");
}

/// Compares without stopping at the first difference.
fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn send(write: &mut tokio::net::tcp::OwnedWriteHalf, message: &Value) -> std::io::Result<()> {
    let mut line = message.to_string();
    line.push('\n');
    write.write_all(line.as_bytes()).await
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn tool_text(value: &Value, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": value.to_string() }],
        "isError": is_error,
    })
}

/// The answer to one JSON-RPC message; none for a notification.
async fn answer(
    message: &Value,
    limits: &mut Limits,
    updates: &UnboundedSender<Update>,
) -> Option<Value> {
    let id = message.get("id").cloned()?;
    let method = message["method"].as_str().unwrap_or_default();
    Some(match method {
        "initialize" => rpc_result(
            id,
            json!({
                "protocolVersion": message["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOL),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "cordrust", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "Cordrust is a Discord client. These tools read what it has loaded for the signed-in \
                                 account and send messages as it, at a person's pace. They are rate limited: wait for \
                                 the retry_after a limited call gives, and do not send unless the user asked for it.",
            }),
        ),
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({ "tools": tools() })),
        "tools/call" => {
            let tool = message["params"]["name"].as_str().unwrap_or_default().to_owned();
            let args = message["params"]["arguments"].clone();
            rpc_result(id, call_tool(tool, args, limits, updates).await)
        }
        _ => rpc_error(id, -32601, "method not found"),
    })
}

async fn call_tool(
    tool: String,
    args: Value,
    limits: &mut Limits,
    updates: &UnboundedSender<Update>,
) -> Value {
    if !known_tool(&tool) {
        record(&tool, "refused: unknown tool");
        return tool_text(&json!({ "error": "unknown tool" }), true);
    }
    if let Err(wait) = limits.take(&tool, Instant::now()) {
        let seconds = wait.as_secs_f64().ceil();
        record(&tool, &format!("rate limited ({seconds}s)"));
        return tool_text(
            &json!({ "error": "rate_limited", "retry_after": seconds }),
            true,
        );
    }
    let outcome = if sends(&tool) {
        send_as_person(&tool, args, updates).await
    } else {
        ask(updates, &tool, args).await.map_err(|error| (error, None))
    };
    match outcome {
        Ok(value) => {
            record(&tool, "ok");
            tool_text(&value, false)
        }
        Err((error, retry_after)) => {
            record(&tool, &format!("error: {error}"));
            let mut body = json!({ "error": error });
            if let Some(seconds) = retry_after {
                body["retry_after"] = json!(seconds);
            }
            tool_text(&body, true)
        }
    }
}

/// One step for the window (`Root::mcp_call`), waited for at most 10 seconds.
async fn ask(updates: &UnboundedSender<Update>, tool: &str, args: Value) -> Result<Value, String> {
    let (reply, answer) = oneshot::channel();
    window_or(updates)
        .send(Update::Mcp(Call {
            tool: tool.to_owned(),
            args,
            reply,
        }))
        .map_err(|_| "Cordrust is closing".to_owned())?;
    tokio::time::timeout(Duration::from_secs(10), answer)
        .await
        .map_err(|_| "Cordrust did not answer in time".to_owned())?
        .map_err(|_| "Cordrust is closing".to_owned())?
}

/// A send as a person makes it: the window checks the destination (`__check`), the pace and the day's counts take it
/// ([`admit_send`]), the account shows typing for about as long as typing the text takes (`__typing`, again every 8
/// seconds), and the window sends it the way its composer does (`__send`).
async fn send_as_person(tool: &str, args: Value, updates: &UnboundedSender<Update>) -> Result<Value, (String, Option<f64>)> {
    let content = args["content"].as_str().unwrap_or_default().to_owned();
    check_content(&content).map_err(|error| (error, None))?;
    let mut step = args.clone();
    step["tool"] = json!(tool);
    let checked = ask(updates, "__check", step.clone()).await.map_err(|error| (error, None))?;
    let target = checked["target"].as_str().unwrap_or_default().to_owned();
    admit_send(&target, &content, checked["new_dm"].as_bool().unwrap_or(false))?;
    let jitter = 0.8 + rand::random::<f64>() * 0.4;
    let mut left = typing_delay(content.chars().count(), jitter);
    let typing = checked["typing_channel"].clone();
    while !left.is_zero() {
        if !typing.is_null() {
            let _ = ask(updates, "__typing", json!({ "channel_id": typing })).await;
        }
        let pause = left.min(Duration::from_secs(8));
        tokio::time::sleep(pause).await;
        left -= pause;
    }
    ask(updates, "__send", step).await.map_err(|error| (error, None))
}

// ---- bridge ----

/// `cordrust --mcp`: what an agent starts. Carries its stdin and stdout to the running app's server, after the token
/// from `CORDRUST_MCP_TOKEN`. Prints nothing else to stdout, which is the agent's protocol.
pub fn bridge() -> anyhow::Result<()> {
    use anyhow::Context;
    use std::io::{BufRead, Write};
    let token = std::env::var(TOKEN_ENV)
        .ok()
        .filter(|token| !token.is_empty())
        .with_context(|| format!("{TOKEN_ENV} is not set: copy the configuration from Settings > Cordrust > MCP"))?;
    let port: u16 = port_file()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| text.trim().parse().ok())
        .context("Cordrust is not running, or MCP is off in Settings > Cordrust > MCP")?;
    let stream = std::net::TcpStream::connect(("127.0.0.1", port))
        .context("Cordrust is not running, or MCP is off in Settings > Cordrust > MCP")?;
    let mut to_app = stream.try_clone()?;
    writeln!(to_app, "{}", json!({ "token": token }))?;
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if writeln!(to_app, "{line}").is_err() {
                break;
            }
        }
        let _ = to_app.shutdown(std::net::Shutdown::Write);
    });
    let mut stdout = std::io::stdout();
    for line in std::io::BufReader::new(stream).lines() {
        let line = line?;
        writeln!(stdout, "{line}")?;
        stdout.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bucket_allows_its_burst_then_refills_at_its_rate() {
        let start = Instant::now();
        let mut bucket = Bucket::new(3, 60, start);
        for _ in 0..3 {
            assert!(bucket.take(start).is_ok());
        }
        let wait = bucket.take(start).unwrap_err();
        assert!(wait <= Duration::from_secs(1) && wait > Duration::from_millis(900));
        assert!(bucket.take(start + Duration::from_millis(1001)).is_ok());
        assert!(bucket.take(start + Duration::from_millis(1002)).is_err());
        // It never holds more than its capacity, however long it waits.
        let later = start + Duration::from_secs(600);
        for _ in 0..3 {
            assert!(bucket.take(later).is_ok());
        }
        assert!(bucket.take(later).is_err());
    }

    #[test]
    fn reads_of_messages_have_their_own_tighter_limit() {
        let start = Instant::now();
        let mut limits = Limits::new(start);
        for _ in 0..10 {
            assert!(limits.take("read_messages", start).is_ok());
        }
        assert!(limits.take("read_messages", start).is_err());
        assert!(limits.take("list_servers", start).is_ok());
    }

    #[test]
    fn only_listed_tools_are_known_and_the_token_compares_exactly() {
        let names: Vec<String> = tools()
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect();
        assert!(names.iter().all(|name| known_tool(name)));
        assert!(!known_tool("delete_message") && !known_tool("ban_member") && !known_tool("__send"));
        assert!(constant_eq("abc", "abc"));
        assert!(!constant_eq("abc", "abd"));
        assert!(!constant_eq("abc", "abcd"));
    }

    #[test]
    fn notifications_get_no_answer_and_unknown_methods_an_error() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (updates, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut limits = Limits::new(Instant::now());
        runtime.block_on(async {
            let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
            assert!(answer(&note, &mut limits, &updates).await.is_none());
            let odd = json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/list" });
            let reply = answer(&odd, &mut limits, &updates).await.unwrap();
            assert_eq!(reply["error"]["code"], -32601);
            let init = json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } });
            let reply = answer(&init, &mut limits, &updates).await.unwrap();
            assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
            let list = json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" });
            let reply = answer(&list, &mut limits, &updates).await.unwrap();
            assert_eq!(reply["result"]["tools"].as_array().unwrap().len(), 8);
        });
    }

    #[test]
    fn an_agent_with_the_token_is_answered_by_the_window_and_one_without_is_dropped() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (updates, mut window) = tokio::sync::mpsc::unbounded_channel();
            let (_control, control) = watch::channel(Control { on: true, generation: 0 });
            // The window: answers every call with the tool's name.
            tokio::spawn(async move {
                while let Some(update) = window.recv().await {
                    if let Update::Mcp(call) = update {
                        let _ = call.reply.send(Ok(json!({ "tool": call.tool })));
                    }
                }
            });
            let serve = |updates: UnboundedSender<Update>, control: watch::Receiver<Control>| {
                let listener = &listener;
                async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    tokio::spawn(connection(stream, updates, control));
                }
            };
            let token = token();

            // Wrong token: closed without an answer.
            let client = tokio::net::TcpStream::connect(address).await.unwrap();
            serve(updates.clone(), control.clone()).await;
            let (read, mut write) = client.into_split();
            write.write_all(b"{\"token\":\"nope\"}\n").await.unwrap();
            write.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n").await.unwrap();
            let mut lines = BufReader::new(read).lines();
            assert!(lines.next_line().await.unwrap_or(None).is_none());

            // The token: a tool call reaches the window and its answer comes back.
            let client = tokio::net::TcpStream::connect(address).await.unwrap();
            serve(updates.clone(), control.clone()).await;
            let (read, mut write) = client.into_split();
            let mut lines = BufReader::new(read).lines();
            write.write_all(format!("{}\n", json!({ "token": token })).as_bytes()).await.unwrap();
            let call = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": "whoami", "arguments": {} } });
            write.write_all(format!("{call}\n").as_bytes()).await.unwrap();
            let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(reply["id"], 7);
            assert_eq!(reply["result"]["isError"], false);
            let text = reply["result"]["content"][0]["text"].as_str().unwrap();
            assert_eq!(serde_json::from_str::<Value>(text).unwrap()["tool"], "whoami");
        });
    }

    #[test]
    fn messages_that_reach_everyone_or_many_people_are_refused() {
        assert!(check_content("oi, tudo bem?").is_ok());
        assert!(check_content("   ").is_err());
        assert!(check_content(&"a".repeat(MAX_CONTENT + 1)).is_err());
        assert!(check_content("bom dia @everyone").is_err());
        assert!(check_content("@HERE olha").is_err());
        assert!(check_content("<@&123> chamando o cargo").is_err());
        assert!(check_content("<@1> <@!2> <@3>").is_ok());
        assert!(check_content("<@1> <@!2> <@3> <@4>").is_err());
        assert!(check_content("<@ não é menção").is_ok());
    }

    #[test]
    fn sends_keep_a_person_s_pace_and_daily_limits() {
        let start = Instant::now();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        let mut sending = Sending::new(start, today);
        assert!(sending.admit("channel:1", "oi", false, start, today).is_ok());
        // The same channel: 5 seconds apart, and never the same text twice in 10 minutes.
        let (error, wait) = sending.admit("channel:1", "outra", false, start, today).unwrap_err();
        assert_eq!((error.as_str(), wait), ("rate_limited", Some(5.)));
        let later = start + Duration::from_secs(30);
        assert!(sending.admit("channel:1", "oi", false, later, today).unwrap_err().1.is_none());
        // A burst of 2, then 4 a minute.
        assert!(sending.admit("channel:2", "a", false, start, today).is_ok());
        assert!(sending.admit("channel:3", "b", false, start, today).is_err());
        // New DMs: 3 at once, then about one every 20 minutes.
        let mut dms = Sending::new(start, today);
        let mut at = start;
        for user in 0..3 {
            at += Duration::from_secs(20);
            assert!(dms.admit(&format!("user:{user}"), "oi", true, at, today).is_ok());
        }
        at += Duration::from_secs(20);
        let (_, wait) = dms.admit("user:9", "oi", true, at, today).unwrap_err();
        assert!(wait.unwrap() > 60.);
        // A new day starts the counts over.
        let mut day = Sending::new(start, today);
        day.sent_today = SENDS_PER_DAY;
        assert!(day.admit("channel:5", "x", false, start, today).is_err());
        let tomorrow = today.succ_opt().unwrap();
        assert!(day.admit("channel:5", "x", false, start + Duration::from_secs(60), tomorrow).is_ok());
    }

    #[test]
    fn typing_lasts_about_as_long_as_typing_the_text() {
        assert_eq!(typing_delay(1, 1.), Duration::from_secs(2));
        assert_eq!(typing_delay(30, 1.), Duration::from_secs(6));
        assert_eq!(typing_delay(5000, 1.), Duration::from_secs(12));
        assert!(typing_delay(30, 0.8) < typing_delay(30, 1.2));
    }
}
