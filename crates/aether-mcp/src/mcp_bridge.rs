use clap::{Parser, Subcommand};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{json, Value};
use std::error::Error as _;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

const URL_ENV: &str = "AETHER_MCP_URL";
const TOKEN_ENV_ENV: &str = "AETHER_MCP_TOKEN_ENV";
const DEFAULT_TOKEN_ENV: &str = "AETHER_MCP_TOKEN";
const PROTOCOL_VERSION: &str = "2025-06-18";
const SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_HEADER: &str = "mcp-protocol-version";
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_LIST_PAGES: usize = 64;
const MAX_ERROR_CHARS: usize = 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const REDACTED: &str = "[REDACTED]";

const EXIT_OK: i32 = 0;
const EXIT_FAILURE: i32 = 1;
const EXIT_DENIED: i32 = 2;
const EXIT_NOT_FOUND: i32 = 3;
const EXIT_USAGE: i32 = 64;

#[derive(Parser, Debug)]
#[command(
    name = "aether mcp",
    about = "Call tools on an external HTTP MCP server on demand",
    disable_help_subcommand = true
)]
struct McpCli {
    #[arg(
        long,
        global = true,
        value_name = "URL",
        help = "MCP endpoint URL (default: $AETHER_MCP_URL)"
    )]
    url: Option<String>,
    #[arg(
        long,
        global = true,
        value_name = "VAR_NAME",
        help = "Name of the env var holding the bearer token (default: $AETHER_MCP_TOKEN_ENV, else AETHER_MCP_TOKEN)"
    )]
    token_env: Option<String>,
    #[command(subcommand)]
    cmd: McpCmd,
}

#[derive(Subcommand, Debug)]
enum McpCmd {
    #[command(about = "List tools, optionally filtered by case-insensitive query terms")]
    List {
        #[arg(value_name = "QUERY")]
        query: Vec<String>,
    },
    #[command(about = "Show a tool's description and input schema")]
    Help {
        #[arg(value_name = "TOOL")]
        tool: String,
    },
    #[command(about = "Call a tool and print its result")]
    Call {
        #[arg(value_name = "TOOL")]
        tool: String,
        #[arg(
            long,
            value_name = "INLINE|@FILE|-",
            help = "Tool arguments as inline JSON, @path/to/file.json, or - for stdin (default: {})"
        )]
        json: Option<String>,
    },
}

#[derive(Debug)]
enum Fail {
    Usage(String),
    Denied(String),
    NotFound(String),
    Failed(String),
}

impl Fail {
    fn code(&self) -> i32 {
        match self {
            Fail::Usage(_) => EXIT_USAGE,
            Fail::Denied(_) => EXIT_DENIED,
            Fail::NotFound(_) => EXIT_NOT_FOUND,
            Fail::Failed(_) => EXIT_FAILURE,
        }
    }

    fn message(&self) -> &str {
        match self {
            Fail::Usage(m) | Fail::Denied(m) | Fail::NotFound(m) | Fail::Failed(m) => m,
        }
    }
}

#[derive(Default)]
struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    fn new(token: Option<&str>) -> Self {
        let mut secrets = Vec::new();
        if let Some(token) = token.filter(|t| !t.is_empty()) {
            secrets.push(token.to_string());
            if let Ok(quoted) = serde_json::to_string(token) {
                let inner = quoted[1..quoted.len() - 1].to_string();
                if inner != token {
                    secrets.push(inner);
                }
            }
        }
        Self { secrets }
    }

    fn apply(&self, text: &str) -> String {
        let mut out = text.to_string();
        for secret in &self.secrets {
            out = out.replace(secret.as_str(), REDACTED);
        }
        out
    }
}

struct Sink<'a> {
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
    redactor: Redactor,
}

impl<'a> Sink<'a> {
    fn new(out: &'a mut dyn Write, err: &'a mut dyn Write) -> Self {
        Self {
            out,
            err,
            redactor: Redactor::default(),
        }
    }

    fn out_line(&mut self, text: &str) {
        let text = self.redactor.apply(text);
        let _ = writeln!(self.out, "{text}");
    }

    fn err_line(&mut self, text: &str) {
        let text = self.redactor.apply(text);
        let _ = writeln!(self.err, "{text}");
    }

    fn fail(&mut self, fail: &Fail) -> i32 {
        let message = self.redactor.apply(fail.message());
        let message = clip(&message, MAX_ERROR_CHARS);
        let _ = writeln!(self.err, "error: {message}");
        fail.code()
    }

    fn flush(&mut self) {
        let _ = self.out.flush();
        let _ = self.err.flush();
    }
}

struct Settings {
    url: reqwest::Url,
    token: Option<String>,
}

impl Settings {
    fn resolve(
        url: Option<String>,
        token_env: Option<String>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, Fail> {
        let raw_url = url
            .or_else(|| env(URL_ENV))
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .ok_or_else(|| {
                Fail::Usage(format!("missing MCP endpoint: pass --url or set {URL_ENV}"))
            })?;
        let url = reqwest::Url::parse(&raw_url)
            .map_err(|e| Fail::Usage(format!("invalid MCP endpoint URL: {e}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Fail::Usage(
                "MCP endpoint URL must use http or https".to_string(),
            ));
        }
        let explicit = token_env
            .or_else(|| env(TOKEN_ENV_ENV))
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());
        let is_explicit = explicit.is_some();
        let name = explicit.unwrap_or_else(|| DEFAULT_TOKEN_ENV.to_string());
        let token = env(&name)
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        if is_explicit && token.is_none() {
            return Err(Fail::Usage(format!(
                "token environment variable {name} is not set or empty"
            )));
        }
        Ok(Self { url, token })
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(max_chars).collect();
    clipped.push_str("...");
    clipped
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn transport(e: reqwest::Error) -> Fail {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(inner) = source {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    Fail::Failed(format!("transport error: {text}"))
}

fn rpc_failure(error: &Value) -> Fail {
    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    let text = format!("JSON-RPC error {code}: {message}");
    if code == 401 || code == 403 {
        Fail::Denied(text)
    } else {
        Fail::Failed(text)
    }
}

async fn read_limited(resp: &mut reqwest::Response) -> Result<Vec<u8>, Fail> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(transport)? {
        buf.extend_from_slice(&chunk);
        if buf.len() > MAX_BODY_BYTES {
            return Err(Fail::Failed("response body too large".to_string()));
        }
    }
    Ok(buf)
}

async fn check_status(mut resp: reqwest::Response) -> Result<reqwest::Response, Fail> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = read_limited(&mut resp).await.unwrap_or_default();
    let body = String::from_utf8_lossy(&body);
    let body = body.trim();
    let text = if body.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {body}")
    };
    if matches!(status.as_u16(), 401 | 403) {
        Err(Fail::Denied(text))
    } else {
        Err(Fail::Failed(text))
    }
}

fn reply_matches(value: &Value, id: u64) -> bool {
    if value.get("result").is_none() && value.get("error").is_none() {
        return false;
    }
    match value.get("id") {
        Some(Value::Number(n)) => n.as_u64() == Some(id),
        Some(Value::String(s)) => *s == id.to_string(),
        Some(Value::Null) => value.get("error").is_some(),
        _ => false,
    }
}

fn pick_reply(value: Value, id: u64) -> Option<Value> {
    match value {
        Value::Array(items) => items.into_iter().find_map(|v| pick_reply(v, id)),
        Value::Object(_) if reply_matches(&value, id) => Some(value),
        _ => None,
    }
}

fn event_reply(event: &[u8], id: u64) -> Option<Value> {
    let text = String::from_utf8_lossy(event);
    let data = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect::<Vec<_>>()
        .join("\n");
    if data.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(&data)
        .ok()
        .and_then(|v| pick_reply(v, id))
}

fn is_event_stream(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"))
}

async fn read_reply(mut resp: reqwest::Response, id: u64) -> Result<Value, Fail> {
    let sse = is_event_stream(&resp);
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(transport)? {
        if sse {
            buf.extend(chunk.iter().copied().filter(|b| *b != b'\r'));
        } else {
            buf.extend_from_slice(&chunk);
        }
        if buf.len() > MAX_BODY_BYTES {
            return Err(Fail::Failed("response body too large".to_string()));
        }
        if sse {
            while let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
                let event: Vec<u8> = buf.drain(..pos + 2).collect();
                if let Some(reply) = event_reply(&event, id) {
                    return Ok(reply);
                }
            }
        }
    }
    let reply = if sse {
        event_reply(&buf, id)
    } else {
        serde_json::from_slice::<Value>(&buf)
            .ok()
            .and_then(|v| pick_reply(v, id))
    };
    reply.ok_or_else(|| Fail::Failed("no valid JSON-RPC response received".to_string()))
}

struct Client {
    http: reqwest::Client,
    url: reqwest::Url,
    token: Option<String>,
    session: Option<String>,
    protocol: Option<String>,
    next_id: u64,
}

impl Client {
    fn new(settings: Settings) -> Result<Self, Fail> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(transport)?;
        Ok(Self {
            http,
            url: settings.url,
            token: settings.token,
            session: None,
            protocol: None,
            next_id: 1,
        })
    }

    fn post(&self, body: &Value) -> reqwest::RequestBuilder {
        let mut req = self
            .http
            .post(self.url.clone())
            .header(ACCEPT, "application/json, text/event-stream")
            .json(body);
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        if let Some(session) = &self.session {
            req = req.header(SESSION_HEADER, session);
        }
        if let Some(protocol) = &self.protocol {
            req = req.header(PROTOCOL_HEADER, protocol);
        }
        req
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Fail> {
        let id = self.next_id;
        self.next_id += 1;
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let resp = self.post(&body).send().await.map_err(transport)?;
        let resp = check_status(resp).await?;
        if method == "initialize" {
            if let Some(session) = resp
                .headers()
                .get(SESSION_HEADER)
                .and_then(|v| v.to_str().ok())
            {
                self.session = Some(session.to_string());
            }
        }
        let reply = read_reply(resp, id).await?;
        if let Some(error) = reply.get("error") {
            return Err(rpc_failure(error));
        }
        reply
            .get("result")
            .cloned()
            .ok_or_else(|| Fail::Failed("JSON-RPC response has no result".to_string()))
    }

    async fn notify(&self, method: &str) {
        let body = json!({"jsonrpc": "2.0", "method": method});
        let _ = self.post(&body).send().await;
    }

    async fn connect(settings: Settings) -> Result<Self, Fail> {
        let mut client = Self::new(settings)?;
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "aether", "version": env!("CARGO_PKG_VERSION")}
        });
        let result = client.call("initialize", params).await?;
        let negotiated = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION);
        client.protocol = Some(negotiated.to_string());
        client.notify("notifications/initialized").await;
        Ok(client)
    }

    async fn tools(&mut self) -> Result<Vec<Value>, Fail> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let result = self.call("tools/list", params).await?;
            let page = result
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| Fail::Failed("tools/list result has no tools array".to_string()))?;
            tools.extend(page.iter().cloned());
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }
}

fn str_field<'a>(tool: &'a Value, key: &str) -> &'a str {
    tool.get(key).and_then(Value::as_str).unwrap_or("")
}

fn parse_arguments(spec: Option<&str>, stdin: &mut dyn Read) -> Result<Value, Fail> {
    let raw = match spec {
        None => return Ok(json!({})),
        Some("-") => {
            let mut text = String::new();
            stdin
                .read_to_string(&mut text)
                .map_err(|e| Fail::Usage(format!("cannot read stdin: {e}")))?;
            text
        }
        Some(spec) => match spec.strip_prefix('@') {
            Some(path) => std::fs::read_to_string(path)
                .map_err(|e| Fail::Usage(format!("cannot read {path}: {e}")))?,
            None => spec.to_string(),
        },
    };
    let value: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|e| Fail::Usage(format!("invalid JSON arguments: {e}")))?;
    if !value.is_object() {
        return Err(Fail::Usage("arguments must be a JSON object".to_string()));
    }
    Ok(value)
}

fn call_text(result: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            let kind = item.get("type").and_then(Value::as_str);
            let text = item.get("text").and_then(Value::as_str);
            match (kind, text) {
                (Some("text"), Some(text)) => parts.push(text.to_string()),
                _ => parts.push(item.to_string()),
            }
        }
    }
    if parts.is_empty() {
        if let Some(structured) = result.get("structuredContent") {
            parts.push(structured.to_string());
        }
    }
    parts.join("\n")
}

async fn execute(
    cli: McpCli,
    env: &dyn Fn(&str) -> Option<String>,
    stdin: &mut dyn Read,
    sink: &mut Sink<'_>,
) -> Result<i32, Fail> {
    let settings = Settings::resolve(cli.url, cli.token_env, env)?;
    sink.redactor = Redactor::new(settings.token.as_deref());
    match cli.cmd {
        McpCmd::List { query } => {
            let terms: Vec<String> = query
                .iter()
                .flat_map(|q| q.split_whitespace())
                .map(str::to_lowercase)
                .collect();
            let mut client = Client::connect(settings).await?;
            for tool in client.tools().await? {
                let name = str_field(&tool, "name");
                let description = str_field(&tool, "description");
                if name.is_empty() {
                    continue;
                }
                let haystack = format!("{name}\n{description}").to_lowercase();
                if terms.iter().all(|t| haystack.contains(t.as_str())) {
                    sink.out_line(&format!("{name}\t{}", one_line(description)));
                }
            }
            Ok(EXIT_OK)
        }
        McpCmd::Help { tool } => {
            let mut client = Client::connect(settings).await?;
            let tools = client.tools().await?;
            let found = tools
                .iter()
                .find(|t| str_field(t, "name") == tool)
                .ok_or_else(|| Fail::NotFound(format!("tool not found: {tool}")))?;
            let schema = found
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({}));
            sink.out_line(&format!("name: {tool}"));
            sink.out_line(&format!("description: {}", str_field(found, "description")));
            sink.out_line(&format!("inputSchema: {schema}"));
            Ok(EXIT_OK)
        }
        McpCmd::Call { tool, json } => {
            let arguments = parse_arguments(json.as_deref(), stdin)?;
            let mut client = Client::connect(settings).await?;
            let tools = client.tools().await?;
            if !tools.iter().any(|t| str_field(t, "name") == tool) {
                return Err(Fail::NotFound(format!("tool not found: {tool}")));
            }
            let result = client
                .call("tools/call", json!({"name": tool, "arguments": arguments}))
                .await?;
            let text = call_text(&result);
            let is_error = result
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if is_error {
                let text = if text.is_empty() {
                    "tool returned isError".to_string()
                } else {
                    text
                };
                sink.err_line(&text);
                Ok(EXIT_FAILURE)
            } else {
                if !text.is_empty() {
                    sink.out_line(&text);
                }
                Ok(EXIT_OK)
            }
        }
    }
}

async fn run_with(
    args: Vec<OsString>,
    env: &dyn Fn(&str) -> Option<String>,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let cli = match McpCli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) => {
            let text = e.render().to_string();
            if e.use_stderr() {
                let _ = write!(err, "{text}");
                return EXIT_USAGE;
            }
            let _ = write!(out, "{text}");
            return EXIT_OK;
        }
    };
    let mut sink = Sink::new(out, err);
    let code = match execute(cli, env, stdin, &mut sink).await {
        Ok(code) => code,
        Err(fail) => sink.fail(&fail),
    };
    sink.flush();
    code
}

pub async fn run_cli(args: Vec<OsString>) -> i32 {
    let env = |name: &str| std::env::var(name).ok();
    let mut stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    run_with(args, &env, &mut stdin, &mut stdout, &mut stderr).await
}

pub fn run_blocking(args: Vec<OsString>) -> i32 {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(run_cli(args)),
        Err(e) => {
            eprintln!("error: failed to build tokio runtime: {e}");
            EXIT_FAILURE
        }
    }
}

pub fn is_shim_name(argv0: &OsStr) -> bool {
    Path::new(argv0)
        .file_stem()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("mcp"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const TOKEN: &str = "tok-SECRET-9f3a/Zq+7";

    #[derive(Clone, Default)]
    struct Behavior {
        sse: bool,
        paged: bool,
        status: Option<u16>,
        rpc_error: Option<i64>,
    }

    #[derive(Clone, Debug)]
    struct Recorded {
        method: String,
        auth: Option<String>,
        session: Option<String>,
        protocol: Option<String>,
        body: Value,
    }

    struct Mock {
        url: String,
        log: Arc<Mutex<Vec<Recorded>>>,
    }

    impl Mock {
        fn methods(&self) -> Vec<String> {
            self.log
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.method.clone())
                .collect()
        }

        fn records(&self) -> Vec<Recorded> {
            self.log.lock().unwrap().clone()
        }
    }

    fn catalog() -> Vec<Value> {
        vec![
            json!({"name": "echo", "description": "Echo the supplied arguments back", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}),
            json!({"name": "fail", "description": "Always reports a tool error", "inputSchema": {"type": "object"}}),
            json!({"name": "leak", "description": "Echoes the bearer token it was called with", "inputSchema": {"type": "object"}}),
            json!({"name": "leak_err", "description": "Reports the bearer token as a tool error", "inputSchema": {"type": "object"}}),
            json!({"name": "weather", "description": "Fetch the\nweather   forecast", "inputSchema": {"type": "object"}}),
        ]
    }

    async fn read_request(stream: &mut TcpStream) -> Option<(HashMap<String, String>, Vec<u8>)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut headers = HashMap::new();
        for line in head.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = buf[header_end + 4..].to_vec();
        while body.len() < len {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        Some((headers, body))
    }

    fn rpc_result(id: &Value, result: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "result": result})
    }

    fn answer(request: &Value, bearer: &str, behavior: &Behavior) -> Option<Value> {
        let id = request.get("id")?;
        let params = &request["params"];
        match request["method"].as_str().unwrap_or("") {
            "initialize" => Some(rpc_result(
                id,
                json!({"protocolVersion": "2025-03-26", "capabilities": {"tools": {}}, "serverInfo": {"name": "mock", "version": "0"}}),
            )),
            "tools/list" if behavior.rpc_error.is_some() => Some(
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": behavior.rpc_error, "message": "list refused"}}),
            ),
            "tools/list" => {
                let all = catalog();
                if !behavior.paged {
                    return Some(rpc_result(id, json!({"tools": all})));
                }
                if params["cursor"].as_str() == Some("p2") {
                    Some(rpc_result(id, json!({"tools": all[2..].to_vec()})))
                } else {
                    Some(rpc_result(
                        id,
                        json!({"tools": all[..2].to_vec(), "nextCursor": "p2"}),
                    ))
                }
            }
            "tools/call" => {
                let text = match params["name"].as_str().unwrap_or("") {
                    "echo" => (format!("echo:{}", params["arguments"]), false),
                    "fail" => ("boom".to_string(), true),
                    "leak" => (format!("saw {bearer}"), false),
                    "leak_err" => (format!("denied for {bearer}"), true),
                    other => (format!("unexpected {other}"), true),
                };
                Some(rpc_result(
                    id,
                    json!({"content": [{"type": "text", "text": text.0}], "isError": text.1}),
                ))
            }
            _ => Some(
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}}),
            ),
        }
    }

    async fn serve(mut stream: TcpStream, behavior: Behavior, log: Arc<Mutex<Vec<Recorded>>>) {
        let Some((headers, body)) = read_request(&mut stream).await else {
            return;
        };
        let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let auth = headers.get("authorization").cloned();
        log.lock().unwrap().push(Recorded {
            method: request["method"].as_str().unwrap_or("").to_string(),
            auth: auth.clone(),
            session: headers.get(SESSION_HEADER).cloned(),
            protocol: headers.get(PROTOCOL_HEADER).cloned(),
            body: request.clone(),
        });
        let bearer = auth
            .as_deref()
            .and_then(|a| a.strip_prefix("Bearer "))
            .unwrap_or("")
            .to_string();
        let (status, content_type, extra, payload) = if let Some(status) = behavior.status {
            (
                status,
                "text/plain",
                String::new(),
                format!("request rejected for bearer {bearer}"),
            )
        } else if let Some(reply) = answer(&request, &bearer, &behavior) {
            let extra = if request["method"] == "initialize" {
                "mcp-session-id: sess-1\r\n".to_string()
            } else {
                String::new()
            };
            if behavior.sse {
                let note = json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info"}});
                (
                    200,
                    "text/event-stream",
                    extra,
                    format!(": keepalive\r\n\r\nevent: message\r\ndata: {note}\r\n\r\nevent: message\r\ndata: {reply}\r\n\r\n"),
                )
            } else {
                (200, "application/json", extra, reply.to_string())
            }
        } else {
            (202, "text/plain", String::new(), String::new())
        };
        let head = format!(
            "HTTP/1.1 {status} Mock\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n{extra}\r\n",
            payload.len()
        );
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(payload.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    async fn spawn_mock(behavior: Behavior) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let task_log = log.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(serve(stream, behavior.clone(), task_log.clone()));
            }
        });
        Mock {
            url: format!("http://127.0.0.1:{}/mcp", addr.port()),
            log,
        }
    }

    async fn run(args: &[&str], envs: &[(&str, &str)], stdin: &str) -> (i32, String, String) {
        let argv: Vec<OsString> = std::iter::once("mcp")
            .chain(args.iter().copied())
            .map(OsString::from)
            .collect();
        let map: HashMap<String, String> = envs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let env = move |name: &str| map.get(name).cloned();
        let mut input = stdin.as_bytes();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with(argv, &env, &mut input, &mut out, &mut err).await;
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn lines(text: &str) -> Vec<&str> {
        text.lines().collect()
    }

    #[tokio::test]
    async fn list_prints_one_tab_separated_line_per_tool() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, out, err) = run(&["--url", &mock.url, "list"], &[], "").await;
        assert_eq!(code, 0, "{err}");
        assert_eq!(lines(&out).len(), 5);
        assert!(out.contains("echo\tEcho the supplied arguments back\n"));
        assert!(out.contains("weather\tFetch the weather forecast\n"));
        assert!(err.is_empty());
    }

    #[tokio::test]
    async fn list_filters_case_insensitively_across_name_and_description() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, out, _) = run(&["--url", &mock.url, "list", "FORECAST"], &[], "").await;
        assert_eq!(code, 0);
        assert_eq!(lines(&out), vec!["weather\tFetch the weather forecast"]);
        let (code, out, _) = run(&["--url", &mock.url, "list", "Weather", "fore"], &[], "").await;
        assert_eq!(code, 0);
        assert_eq!(lines(&out), vec!["weather\tFetch the weather forecast"]);
        let (code, out, _) = run(&["--url", &mock.url, "list", "echo"], &[], "").await;
        assert_eq!(code, 0);
        assert_eq!(lines(&out).len(), 2);
        assert!(out.starts_with("echo\t") && out.contains("leak\t"));
        let (code, out, _) = run(&["--url", &mock.url, "list", "nomatch-term"], &[], "").await;
        assert_eq!(code, 0);
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn list_follows_pagination_cursors() {
        let mock = spawn_mock(Behavior {
            paged: true,
            ..Behavior::default()
        })
        .await;
        let (code, out, err) = run(&["--url", &mock.url, "list"], &[], "").await;
        assert_eq!(code, 0, "{err}");
        assert_eq!(lines(&out).len(), 5);
        let list_calls = mock.methods().iter().filter(|m| *m == "tools/list").count();
        assert_eq!(list_calls, 2);
    }

    #[tokio::test]
    async fn list_reads_sse_framed_responses() {
        let mock = spawn_mock(Behavior {
            sse: true,
            ..Behavior::default()
        })
        .await;
        let (code, out, err) = run(&["--url", &mock.url, "list", "weather"], &[], "").await;
        assert_eq!(code, 0, "{err}");
        assert_eq!(lines(&out), vec!["weather\tFetch the weather forecast"]);
        let (code, out, err) = run(
            &[
                "--url",
                &mock.url,
                "call",
                "echo",
                "--json",
                r#"{"text":"hi"}"#,
            ],
            &[],
            "",
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "echo:{\"text\":\"hi\"}\n");
    }

    #[tokio::test]
    async fn help_prints_name_description_and_compact_schema() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, out, err) = run(&["--url", &mock.url, "help", "echo"], &[], "").await;
        assert_eq!(code, 0, "{err}");
        let schema =
            r#"{"properties":{"text":{"type":"string"}},"required":["text"],"type":"object"}"#;
        assert_eq!(
            lines(&out),
            vec![
                "name: echo",
                "description: Echo the supplied arguments back",
                &format!("inputSchema: {schema}")
            ]
        );
    }

    #[tokio::test]
    async fn help_for_missing_tool_exits_3() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, out, err) = run(&["--url", &mock.url, "help", "nope"], &[], "").await;
        assert_eq!(code, 3);
        assert!(out.is_empty());
        assert!(err.contains("tool not found: nope"));
    }

    #[tokio::test]
    async fn call_with_inline_json_sends_arguments_and_prints_text() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, out, err) = run(
            &[
                "--url",
                &mock.url,
                "call",
                "echo",
                "--json",
                r#"{"text":"hi"}"#,
            ],
            &[],
            "",
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "echo:{\"text\":\"hi\"}\n");
        let call = mock
            .records()
            .into_iter()
            .find(|r| r.method == "tools/call")
            .unwrap();
        assert_eq!(call.body["params"]["name"], "echo");
        assert_eq!(call.body["params"]["arguments"]["text"], "hi");
    }

    #[tokio::test]
    async fn call_defaults_arguments_to_empty_object() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, out, err) = run(&["--url", &mock.url, "call", "echo"], &[], "").await;
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "echo:{}\n");
    }

    #[tokio::test]
    async fn call_reads_arguments_from_at_file() {
        let mock = spawn_mock(Behavior::default()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("args file.json");
        std::fs::write(&path, "\u{feff}{\"text\": \"from-file\"}\r\n").unwrap();
        let spec = format!("@{}", path.display());
        let (code, out, err) = run(
            &["--url", &mock.url, "call", "echo", "--json", &spec],
            &[],
            "",
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "echo:{\"text\":\"from-file\"}\n");
    }

    #[tokio::test]
    async fn call_reads_arguments_from_stdin() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, out, err) = run(
            &["--url", &mock.url, "call", "echo", "--json", "-"],
            &[],
            "{\"text\":\"from-stdin\"}\n",
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "echo:{\"text\":\"from-stdin\"}\n");
    }

    #[tokio::test]
    async fn call_unknown_tool_exits_3_without_calling() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, _, err) = run(&["--url", &mock.url, "call", "nope"], &[], "").await;
        assert_eq!(code, 3);
        assert!(err.contains("tool not found: nope"));
        assert!(!mock.methods().contains(&"tools/call".to_string()));
    }

    #[tokio::test]
    async fn tool_error_exits_1_and_prints_to_stderr() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, out, err) = run(&["--url", &mock.url, "call", "fail"], &[], "").await;
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert_eq!(err, "boom\n");
    }

    #[tokio::test]
    async fn http_403_and_401_exit_2() {
        for status in [403u16, 401] {
            let mock = spawn_mock(Behavior {
                status: Some(status),
                ..Behavior::default()
            })
            .await;
            let (code, out, err) = run(&["--url", &mock.url, "list"], &[], "").await;
            assert_eq!(code, 2, "{status}");
            assert!(out.is_empty());
            assert!(err.contains(&format!("HTTP {status}")), "{err}");
        }
    }

    #[tokio::test]
    async fn other_http_errors_and_transport_errors_exit_1() {
        let mock = spawn_mock(Behavior {
            status: Some(500),
            ..Behavior::default()
        })
        .await;
        let (code, _, err) = run(&["--url", &mock.url, "list"], &[], "").await;
        assert_eq!(code, 1);
        assert!(err.contains("HTTP 500"));
        let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}/mcp", dead.local_addr().unwrap().port());
        drop(dead);
        let (code, _, err) = run(&["--url", &url, "list"], &[], "").await;
        assert_eq!(code, 1);
        assert!(err.contains("transport error"));
    }

    #[tokio::test]
    async fn json_rpc_error_exits_1_and_permission_codes_exit_2() {
        for (rpc_code, expected) in [(-32603i64, 1), (403, 2), (401, 2)] {
            let mock = spawn_mock(Behavior {
                rpc_error: Some(rpc_code),
                ..Behavior::default()
            })
            .await;
            let (code, out, err) = run(&["--url", &mock.url, "list"], &[], "").await;
            assert_eq!(code, expected, "{rpc_code}");
            assert!(out.is_empty());
            assert!(
                err.contains(&format!("JSON-RPC error {rpc_code}: list refused")),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn invalid_json_arguments_exit_64_before_any_request() {
        let mock = spawn_mock(Behavior::default()).await;
        for bad in ["{not json", "[1,2]", "\"text\"", ""] {
            let (code, out, err) = run(
                &["--url", &mock.url, "call", "echo", "--json", bad],
                &[],
                "",
            )
            .await;
            assert_eq!(code, 64, "{bad}");
            assert!(out.is_empty());
            assert!(err.starts_with("error: "), "{err}");
        }
        let (code, _, _) = run(
            &["--url", &mock.url, "call", "echo", "--json", "-"],
            &[],
            "oops",
        )
        .await;
        assert_eq!(code, 64);
        let (code, _, err) = run(
            &[
                "--url",
                &mock.url,
                "call",
                "echo",
                "--json",
                "@/definitely/missing/args.json",
            ],
            &[],
            "",
        )
        .await;
        assert_eq!(code, 64);
        assert!(err.contains("cannot read"));
        assert!(mock.methods().is_empty());
    }

    #[tokio::test]
    async fn usage_errors_exit_64() {
        let (code, _, err) = run(&["list"], &[], "").await;
        assert_eq!(code, 64);
        assert!(err.contains("AETHER_MCP_URL"));
        let (code, _, _) = run(&["--url", "ftp://127.0.0.1/mcp", "list"], &[], "").await;
        assert_eq!(code, 64);
        let (code, _, _) = run(&["--url", "not a url", "list"], &[], "").await;
        assert_eq!(code, 64);
        let (code, _, _) = run(&["--url", "http://127.0.0.1:1/", "bogus"], &[], "").await;
        assert_eq!(code, 64);
        let (code, _, _) = run(&["--url", "http://127.0.0.1:1/", "help"], &[], "").await;
        assert_eq!(code, 64);
        let (code, out, _) = run(&["--help"], &[], "").await;
        assert_eq!(code, 0);
        assert!(out.contains("list") && out.contains("help") && out.contains("call"));
    }

    #[tokio::test]
    async fn url_comes_from_env_when_flag_is_absent() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, out, err) = run(&["list", "weather"], &[(URL_ENV, &mock.url)], "").await;
        assert_eq!(code, 0, "{err}");
        assert_eq!(lines(&out).len(), 1);
    }

    #[tokio::test]
    async fn token_is_read_from_named_env_var_and_sent_as_bearer() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, _, err) = run(
            &["--url", &mock.url, "list"],
            &[("AETHER_MCP_TOKEN", TOKEN)],
            "",
        )
        .await;
        assert_eq!(code, 0, "{err}");
        let (code, _, err) = run(
            &["--url", &mock.url, "--token-env", "CUSTOM_TOK", "list"],
            &[("CUSTOM_TOK", TOKEN)],
            "",
        )
        .await;
        assert_eq!(code, 0, "{err}");
        let (code, _, err) = run(
            &["--url", &mock.url, "list"],
            &[(TOKEN_ENV_ENV, "OTHER_TOK"), ("OTHER_TOK", TOKEN)],
            "",
        )
        .await;
        assert_eq!(code, 0, "{err}");
        let expected = format!("Bearer {TOKEN}");
        assert!(mock
            .records()
            .iter()
            .all(|r| r.auth.as_deref() == Some(expected.as_str())));
        let (code, _, err) = run(
            &["--url", &mock.url, "--token-env", "UNSET_TOK", "list"],
            &[],
            "",
        )
        .await;
        assert_eq!(code, 64);
        assert!(err.contains("UNSET_TOK"));
    }

    #[tokio::test]
    async fn no_authorization_header_without_token() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, _, err) = run(&["--url", &mock.url, "list"], &[], "").await;
        assert_eq!(code, 0, "{err}");
        assert!(mock.records().iter().all(|r| r.auth.is_none()));
    }

    #[tokio::test]
    async fn session_and_protocol_headers_follow_initialize() {
        let mock = spawn_mock(Behavior::default()).await;
        let (code, _, err) = run(&["--url", &mock.url, "list"], &[], "").await;
        assert_eq!(code, 0, "{err}");
        let records = mock.records();
        let methods: Vec<&str> = records.iter().map(|r| r.method.as_str()).collect();
        assert_eq!(
            methods,
            vec!["initialize", "notifications/initialized", "tools/list"]
        );
        assert!(records[0].session.is_none());
        assert_eq!(records[0].body["params"]["clientInfo"]["name"], "aether");
        for later in &records[1..] {
            assert_eq!(later.session.as_deref(), Some("sess-1"));
            assert_eq!(later.protocol.as_deref(), Some("2025-03-26"));
        }
    }

    #[tokio::test]
    async fn tool_output_never_leaks_the_token() {
        let mock = spawn_mock(Behavior::default()).await;
        let envs = [("AETHER_MCP_TOKEN", TOKEN)];
        let (code, out, err) = run(&["--url", &mock.url, "call", "leak"], &envs, "").await;
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "saw [REDACTED]\n");
        assert!(!out.contains(TOKEN) && !err.contains(TOKEN));
        let (code, out, err) = run(&["--url", &mock.url, "call", "leak_err"], &envs, "").await;
        assert_eq!(code, 1);
        assert_eq!(err, "denied for [REDACTED]\n");
        assert!(!out.contains(TOKEN) && !err.contains(TOKEN));
    }

    #[tokio::test]
    async fn http_error_body_never_leaks_the_token() {
        let mock = spawn_mock(Behavior {
            status: Some(403),
            ..Behavior::default()
        })
        .await;
        let (code, out, err) = run(
            &["--url", &mock.url, "list"],
            &[("AETHER_MCP_TOKEN", TOKEN)],
            "",
        )
        .await;
        assert_eq!(code, 2);
        assert!(err.contains("HTTP 403"));
        assert!(err.contains("[REDACTED]"));
        assert!(!out.contains(TOKEN) && !err.contains(TOKEN));
        let first_half = &TOKEN[..TOKEN.len() / 2];
        assert!(!err.contains(first_half));
    }

    #[test]
    fn redactor_covers_raw_and_json_escaped_forms() {
        let redactor = Redactor::new(Some("a\"b\\c"));
        let escaped = serde_json::to_string("a\"b\\c").unwrap();
        let text = format!("raw a\"b\\c and json {escaped}");
        let cleaned = redactor.apply(&text);
        assert!(!cleaned.contains("a\"b\\c"));
        assert!(!cleaned.contains("a\\\"b\\\\c"));
        assert_eq!(cleaned.matches(REDACTED).count(), 2);
        assert_eq!(Redactor::new(Some("")).apply("keep"), "keep");
        assert_eq!(Redactor::new(None).apply("keep"), "keep");
    }

    #[test]
    fn shim_name_detection_is_case_insensitive_and_extension_agnostic() {
        for name in [
            "mcp",
            "mcp.exe",
            "MCP.EXE",
            "Mcp",
            "/usr/local/bin/mcp",
            "bin/mcp.exe",
        ] {
            assert!(is_shim_name(OsStr::new(name)), "{name}");
        }
        for name in [
            "aether",
            "aether.exe",
            "mcp-tools",
            "apply_patch",
            "mcpx.exe",
            "",
        ] {
            assert!(!is_shim_name(OsStr::new(name)), "{name}");
        }
    }
}
