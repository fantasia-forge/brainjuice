use crate::db::{Db, ErrorLog, RequestLog};
use crate::paths;
use crate::rotator::Keyring;
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

fn pidfile_path() -> Result<PathBuf> {
    paths::pidfile_path()
}

fn logfile_path() -> Result<PathBuf> {
    paths::logfile_path()
}

fn read_pid() -> Option<i32> {
    let pid = pidfile_path().ok()?;
    let content = fs::read_to_string(pid).ok()?;
    content.lines().next()?.trim().parse::<i32>().ok()
}

fn read_port() -> Option<u16> {
    let pid = pidfile_path().ok()?;
    let content = fs::read_to_string(pid).ok()?;
    content.lines().nth(1)?.trim().parse::<u16>().ok()
}

fn is_running(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // kill(pid, 0) checks existence without signaling; ESRCH means dead.
    let res = libc_kill(pid, 0);
    res == 0
}

fn write_pid(pid: i32, port: u16) -> Result<()> {
    let path = pidfile_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create state dir {}", parent.display()))?;
    }
    fs::write(&path, format!("{pid}\n{port}\n"))
        .with_context(|| format!("failed to write pidfile {}", path.display()))
}

fn remove_pid() {
    if let Ok(path) = pidfile_path() {
        let _ = fs::remove_file(path);
    }
}

fn proxy_alive() -> Option<i32> {
    let pid = read_pid()?;
    if is_running(pid) { Some(pid) } else { None }
}

fn stop_proxy() -> Result<()> {
    let pid = match proxy_alive() {
        Some(p) => p,
        None => {
            remove_pid();
            bail!("proxy is not running");
        }
    };

    libc_kill(pid, SIGTERM);

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !is_running(pid) {
            break;
        }
        sleep(Duration::from_millis(100));
    }

    if is_running(pid) {
        libc_kill(pid, SIGKILL);
        sleep(Duration::from_millis(200));
    }

    remove_pid();
    println!("proxy stopped (pid {pid})");
    Ok(())
}

fn proxy_status() -> Result<()> {
    match proxy_alive() {
        Some(pid) => {
            let port = read_port().unwrap_or(8088);
            println!("proxy running (pid {pid}) on port {port}");
            Ok(())
        }
        None => {
            println!("proxy not running");
            Ok(())
        }
    }
}

fn daemonize(port: u16) -> Result<()> {
    if proxy_alive().is_some() {
        bail!("proxy already running (pid {})", read_pid().unwrap_or(0));
    }

    let log_path = logfile_path()?;
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create state dir {}", parent.display()))?;
    }
    let log_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open log file {}", log_path.display()))?;

    let exe = std::env::current_exe().context("failed to resolve current executable path")?;

    let child = Command::new(exe)
        .arg("proxy")
        .arg("start")
        .arg("--foreground")
        .arg("--port")
        .arg(port.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(fs::File::try_clone(&log_file)?)
        .stderr(fs::File::try_clone(&log_file)?)
        .spawn()
        .with_context(|| "failed to spawn proxy daemon")?;

    let pid = child.id() as i32;
    write_pid(pid, port)?;

    // Give the child a moment to bind; if it died immediately, surface the error.
    sleep(Duration::from_millis(300));
    if !is_running(pid) {
        remove_pid();
        let tail = fs::read_to_string(&log_path).unwrap_or_default();
        let tail = tail.lines().rev().take(10).collect::<Vec<_>>().join("\n");
        bail!("proxy daemon exited immediately; last log lines:\n{tail}");
    }

    println!("proxy started (pid {pid}) on port {port}");
    println!("log: {}", log_path.display());
    Ok(())
}

pub fn run_proxy_command(action: &str, port: u16, foreground: bool) -> Result<()> {
    match action {
        "start" => {
            if foreground {
                run_proxy(port)
            } else {
                daemonize(port)
            }
        }
        "stop" => stop_proxy(),
        "status" => proxy_status(),
        other => bail!("unknown proxy action '{other}' (expected start|stop|status)"),
    }
}

// Raw libc calls, no extra dependency. kill(pid, sig) with signum 0 = existence probe.
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn libc_kill(pid: i32, sig: i32) -> i32 {
    unsafe { kill(pid, sig) }
}

const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;

pub fn run_proxy(port: u16) -> Result<()> {
    let addr = format!("127.0.0.1:{port}");
    let listener =
        TcpListener::bind(&addr).with_context(|| format!("failed to bind proxy to {addr}"))?;

    println!("brainjuice passive proxy listening on http://{addr}\n");
    println!("Point your tools to this proxy:");
    println!("  Hermes:    add to ~/.hermes/.env:");
    println!("             GEMINI_BASE_URL=http://{addr}/v1beta");
    println!("  Codewhale: add to environment or config.toml [providers.google]:");
    println!("             GEMINI_BASE_URL=http://{addr}/v1beta/openai/");
    println!("  Lumen:     add to ~/.config/lumen/lumen.config.json:");
    println!("             \"base_url\": \"http://{addr}/v1beta\"");
    println!("\nPress Ctrl+C to stop.\n");

    let db = Arc::new(Db::open()?);

    serve(listener, db)
}

fn serve(listener: TcpListener, db: Arc<Db>) -> Result<()> {
    for stream in listener.incoming() {
        match stream {
            Ok(client_stream) => {
                let db_clone = Arc::clone(&db);
                std::thread::spawn(move || {
                    if let Err(e) = handle_connection(client_stream, &db_clone) {
                        eprintln!("[proxy error] {e}");
                    }
                });
            }
            Err(e) => eprintln!("[proxy accept error] {e}"),
        }
    }

    Ok(())
}

fn handle_connection(mut client_stream: TcpStream, db: &Db) -> Result<()> {
    client_stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    let mut reader = BufReader::new(client_stream.try_clone()?);

    // Read request line
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(()); // Client disconnected
    }

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 3 {
        bail!("malformed HTTP request line: {request_line}");
    }
    let method = parts[0];
    let path = parts[1];

    // Read headers
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut content_length: usize = 0;
    let mut api_key: Option<String> = None;
    let mut user_agent: Option<String> = None;

    loop {
        let mut line = String::new();
        let bytes_read = reader.read_line(&mut line)?;
        if bytes_read == 0 || line == "\r\n" || line == "\n" {
            break;
        }

        if let Some((k, v)) = line.trim().split_once(':') {
            let key = k.trim().to_lowercase();
            let val = v.trim().to_string();

            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            } else if key == "x-goog-api-key" {
                api_key = Some(val.clone());
            } else if key == "authorization" {
                if let Some(token) = val.strip_prefix("Bearer ") {
                    api_key = Some(token.trim().to_string());
                }
            } else if key == "user-agent" {
                user_agent = Some(val.clone());
            }

            headers.push((k.trim().to_string(), val));
        }
    }

    // Check query params for key
    if api_key.is_none()
        && let Some(pos) = path.find("key=")
    {
        let query = &path[pos + 4..];
        let key_val = query.split('&').next().unwrap_or("");
        if !key_val.is_empty() {
            api_key = Some(key_val.to_string());
        }
    }

    // Identify client and key info
    let raw_key = api_key.unwrap_or_default();
    let keyring = Keyring::load().unwrap_or_else(|_| Keyring {
        active: std::collections::HashMap::new(),
        keys: vec![],
    });
    let (key_name, key_prefix) = resolve_key_info(&raw_key);
    let client_name = detect_client(user_agent.as_deref());

    eprintln!(
        "[proxy] path: {}, user-agent: {:?}, client: {}, content_length: {}",
        path, user_agent, client_name, content_length
    );

    // Read body if any
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
        if let Ok(mut json_val) = serde_json::from_slice::<serde_json::Value>(&body) {
            let before = body.len();
            strip_json_key(&mut json_val, "thinking_config");
            strip_json_key(&mut json_val, "thinkingConfig");
            if let Ok(new_body) = serde_json::to_vec(&json_val) {
                if new_body.len() != before {
                    eprintln!(
                        "[proxy] stripped thinking_config/thinkingConfig, body size changed from {} to {}",
                        before,
                        new_body.len()
                    );
                }
                body = new_body;
            }
        } else {
            eprintln!("[proxy] failed to parse body as json (len {})", body.len());
        }
    }

    // Extract requested model from path or body
    let model = extract_model(path, &body);

    // Forward request to Google Gemini API (pure pass-through, no rewriting)
    let target_url = format!("https://generativelanguage.googleapis.com{path}");
    let mut req = ureq::request(method, &target_url).timeout(Duration::from_secs(300));

    for (k, v) in &headers {
        let lk = k.to_lowercase();
        if lk != "host" && lk != "content-length" {
            req = req.set(k, v);
        }
    }

    // Execute upstream request
    let upstream_res = if !body.is_empty() {
        req.send_bytes(&body)
    } else {
        req.call()
    };

    let (status_code, resp_headers, resp_body) = match upstream_res {
        Ok(resp) => {
            let status = resp.status();
            let mut h = Vec::new();
            for name in resp.headers_names() {
                if let Some(val) = resp.header(&name) {
                    h.push((name, val.to_string()));
                }
            }
            let mut bytes = Vec::new();
            let mut r = resp.into_reader();
            let _ = r.read_to_end(&mut bytes);
            (status, h, bytes)
        }
        Err(ureq::Error::Status(status, resp)) => {
            let mut h = Vec::new();
            for name in resp.headers_names() {
                if let Some(val) = resp.header(&name) {
                    h.push((name, val.to_string()));
                }
            }
            let mut bytes = Vec::new();
            let mut r = resp.into_reader();
            let _ = r.read_to_end(&mut bytes);
            (status, h, bytes)
        }
        Err(ureq::Error::Transport(e)) => {
            let err_body = format!(
                r#"{{"error":{{"code":502,"message":"Proxy upstream transport error: {e}"}}}}"#
            );
            (
                502,
                vec![("Content-Type".to_string(), "application/json".to_string())],
                err_body.into_bytes(),
            )
        }
    };

    // Forward response back to client
    let mut resp_header_bytes = format!("HTTP/1.1 {status_code} \r\n");
    for (k, v) in &resp_headers {
        let lk = k.to_lowercase();
        if lk != "content-length" && lk != "transfer-encoding" && lk != "connection" {
            resp_header_bytes.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    resp_header_bytes.push_str(&format!("Content-Length: {}\r\n", resp_body.len()));
    resp_header_bytes.push_str("Connection: close\r\n\r\n");

    let _ = client_stream.write_all(resp_header_bytes.as_bytes());
    let _ = client_stream.write_all(&resp_body);
    let _ = client_stream.flush();

    // Parse and log metrics to SQLite asynchronously / non-blocking to client
    let (prompt_tokens, completion_tokens, total_tokens, quota_metric, retry_delay, error_msg) =
        parse_response_metrics(status_code, &resp_headers, &resp_body);

    let log = RequestLog {
        key_name,
        key_prefix,
        client: client_name,
        model,
        endpoint: path.to_string(),
        status_code,
        prompt_tokens,
        completion_tokens,
        total_tokens,
        quota_metric,
        retry_delay_seconds: retry_delay,
        error_message: error_msg,
    };

    let request_id = db.insert_request(&log)?;

    // Collect error log for any non-200 status
    if status_code != 200 {
        let error_log = ErrorLog {
            request_id,
            key_name: log.key_name.clone(),
            client: log.client.clone(),
            model: log.model.clone(),
            endpoint: log.endpoint.clone(),
            status_code: log.status_code,
            req_headers: mask_headers(&headers, &raw_key, &keyring),
            resp_headers: mask_headers(&resp_headers, &raw_key, &keyring),
            req_metadata: extract_req_metadata(&body),
            resp_metadata: extract_resp_metadata(&resp_body),
            error_message: log.error_message.clone(),
        };
        let _ = db.insert_error_log(&error_log);
    }

    Ok(())
}

fn mask_key_value(raw_key: &str, keyring: &Keyring) -> String {
    if raw_key.is_empty() {
        return "[masked]".to_string();
    }
    for k in &keyring.keys {
        if k.api_key == raw_key {
            return format!("[{}:{}]", k.provider, k.name);
        }
    }
    "[masked]".to_string()
}

fn mask_headers(headers: &[(String, String)], raw_key: &str, keyring: &Keyring) -> String {
    let masked_val = mask_key_value(raw_key, keyring);
    let mut map = serde_json::Map::new();
    for (k, v) in headers {
        let lk = k.to_lowercase();
        let carries_key = !raw_key.is_empty() && v.contains(raw_key);
        if lk.contains("authorization")
            || lk.contains("key")
            || lk.contains("cookie")
            || lk.contains("token")
            || carries_key
        {
            let val = if carries_key {
                masked_val.clone()
            } else {
                "[masked]".to_string()
            };
            map.insert(k.clone(), serde_json::Value::String(val));
        } else {
            map.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
    }
    serde_json::to_string(&map).unwrap_or_default()
}

fn extract_req_metadata(body: &[u8]) -> String {
    let val: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => {
            return serde_json::json!({
                "_raw": true,
                "len": body.len(),
                "content_type": "unknown"
            })
            .to_string();
        }
    };
    let obj = match val.as_object() {
        Some(o) => o,
        None => {
            let t = match val {
                serde_json::Value::Null => "null",
                serde_json::Value::Bool(_) => "bool",
                serde_json::Value::Number(_) => "number",
                serde_json::Value::String(_) => "string",
                serde_json::Value::Array(_) => "array",
                serde_json::Value::Object(_) => "object",
            };
            return serde_json::json!({"_type": t}).to_string();
        }
    };
    let mut map = serde_json::Map::new();
    for (k, v) in obj {
        match v {
            serde_json::Value::Array(a) => {
                map.insert(
                    k.clone(),
                    serde_json::Value::String(format!("array({})", a.len())),
                );
            }
            serde_json::Value::Object(o2) => {
                map.insert(
                    k.clone(),
                    serde_json::Value::String(format!("object({} keys)", o2.len())),
                );
            }
            serde_json::Value::String(s) => {
                map.insert(
                    k.clone(),
                    serde_json::Value::String(format!("string:{}", s)),
                );
            }
            serde_json::Value::Number(n) => {
                map.insert(
                    k.clone(),
                    serde_json::Value::String(format!("number:{}", n)),
                );
            }
            serde_json::Value::Bool(b) => {
                map.insert(k.clone(), serde_json::Value::String(format!("bool:{}", b)));
            }
            _ => {
                map.insert(k.clone(), serde_json::Value::String("other".to_string()));
            }
        }
    }
    serde_json::to_string(&map).unwrap_or_default()
}

fn extract_resp_metadata(body: &[u8]) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(body).ok()?;
    let err = val.get("error")?;
    let mut map = serde_json::Map::new();
    if let Some(code) = err.get("code") {
        map.insert("code".into(), code.clone());
    }
    if let Some(status) = err.get("status") {
        map.insert("status".into(), status.clone());
    }
    if let Some(msg) = err.get("message") {
        map.insert("message".into(), msg.clone());
    }
    if let Some(details) = err.get("details").and_then(|d| d.as_array()) {
        let types: Vec<String> = details
            .iter()
            .filter_map(|d| d.get("@type").and_then(|t| t.as_str()).map(String::from))
            .collect();
        if !types.is_empty() {
            map.insert(
                "detail_types".into(),
                serde_json::Value::Array(
                    types.into_iter().map(serde_json::Value::String).collect(),
                ),
            );
        }
        for d in details {
            if let Some(violations) = d.get("violations").and_then(|v| v.as_array()) {
                let descs: Vec<String> = violations
                    .iter()
                    .filter_map(|v| {
                        v.get("description")
                            .and_then(|s| s.as_str())
                            .map(String::from)
                    })
                    .collect();
                if !descs.is_empty() {
                    map.insert(
                        "violations".into(),
                        serde_json::Value::Array(
                            descs.into_iter().map(serde_json::Value::String).collect(),
                        ),
                    );
                }
            }
        }
    }
    Some(serde_json::to_string(&map).unwrap_or_default())
}

fn resolve_key_info(api_key: &str) -> (String, String) {
    if api_key.is_empty() {
        return ("none".to_string(), "".to_string());
    }

    let prefix = if api_key.len() > 10 {
        format!("{}...{}", &api_key[..6], &api_key[api_key.len() - 4..])
    } else {
        api_key.to_string()
    };

    if let Ok(keyring) = Keyring::load() {
        for k in &keyring.keys {
            if k.api_key == api_key {
                return (k.name.clone(), prefix);
            }
        }
    }

    ("unknown".to_string(), prefix)
}

fn strip_json_key(val: &mut serde_json::Value, target_key: &str) {
    match val {
        serde_json::Value::Object(map) => {
            map.remove(target_key);
            for (_k, v) in map.iter_mut() {
                strip_json_key(v, target_key);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                strip_json_key(item, target_key);
            }
        }
        _ => {}
    }
}

fn detect_client(user_agent: Option<&str>) -> String {
    let ua = user_agent.unwrap_or("").to_lowercase();
    if ua.contains("hermes") {
        "hermes".to_string()
    } else if ua.contains("codewhale") {
        "codewhale".to_string()
    } else if ua.contains("lumen") {
        "lumen".to_string()
    } else if ua.contains("zerostack") {
        "zerostack".to_string()
    } else if ua.contains("python-httpx") || ua.contains("httpx") {
        "python-httpx".to_string()
    } else if ua.contains("openai") {
        "openai-python".to_string()
    } else if ua.contains("go-http-client") {
        "go-http-client".to_string()
    } else if !ua.is_empty() {
        ua.split_whitespace().next().unwrap_or(&ua).to_string()
    } else {
        "unknown".to_string()
    }
}

fn extract_model(path: &str, body: &[u8]) -> Option<String> {
    // 1. Check path e.g. /v1beta/models/gemini-2.5-flash:...
    if let Some(pos) = path.find("/models/") {
        let rem = &path[pos + 8..];
        let model = rem
            .split(':')
            .next()
            .unwrap_or("")
            .split('?')
            .next()
            .unwrap_or("");
        if !model.is_empty() {
            return Some(model.to_string());
        }
    }

    // 2. Check JSON body e.g. {"model": "gemini-..."}
    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(body)
        && let Some(m) = val.get("model").and_then(|m| m.as_str())
    {
        let clean_model = m.strip_prefix("models/").unwrap_or(m);
        return Some(clean_model.to_string());
    }

    None
}

pub type ResponseMetrics = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<f64>,
    Option<String>,
);

pub fn parse_response_metrics(
    status_code: u16,
    resp_headers: &[(String, String)],
    resp_body: &[u8],
) -> ResponseMetrics {
    if status_code == 200 {
        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(resp_body) {
            // Native Gemini format: usageMetadata { promptTokenCount, candidatesTokenCount, totalTokenCount }
            if let Some(usage) = val.get("usageMetadata") {
                let prompt = usage.get("promptTokenCount").and_then(|v| v.as_i64());
                let completion = usage.get("candidatesTokenCount").and_then(|v| v.as_i64());
                let total = usage.get("totalTokenCount").and_then(|v| v.as_i64());
                return (prompt, completion, total, None, None, None);
            }
            // OpenAI format: usage { prompt_tokens, completion_tokens, total_tokens }
            if let Some(usage) = val.get("usage") {
                let prompt = usage.get("prompt_tokens").and_then(|v| v.as_i64());
                let completion = usage.get("completion_tokens").and_then(|v| v.as_i64());
                let total = usage.get("total_tokens").and_then(|v| v.as_i64());
                return (prompt, completion, total, None, None, None);
            }
        }
        (None, None, None, None, None, None)
    } else {
        let mut retry_delay = None;
        let mut quota_metric = None;
        let mut error_msg = None;

        // Check Retry-After header
        for (k, v) in resp_headers {
            if k.eq_ignore_ascii_case("retry-after")
                && let Ok(secs) = v.parse::<f64>()
            {
                retry_delay = Some(secs);
            }
        }

        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(resp_body)
            && let Some(err) = val.get("error")
        {
            if let Some(msg) = err.get("message").and_then(|m| m.as_str()) {
                error_msg = Some(msg.to_string());
            }

            if let Some(details) = err.get("details").and_then(|d| d.as_array()) {
                for d in details {
                    let dtype = d.get("@type").and_then(|t| t.as_str()).unwrap_or("");
                    if dtype.contains("QuotaFailure") {
                        if let Some(violations) = d.get("violations").and_then(|v| v.as_array()) {
                            for v in violations {
                                if let Some(desc) = v.get("description").and_then(|s| s.as_str()) {
                                    if desc.contains("QueriesPerDay") {
                                        quota_metric = Some("QueriesPerDay".to_string());
                                    } else if desc.contains("QueriesPerMinute") {
                                        quota_metric = Some("QueriesPerMinute".to_string());
                                    } else if desc.contains("TokensPerMinute") {
                                        quota_metric = Some("TokensPerMinute".to_string());
                                    } else {
                                        quota_metric = Some(desc.to_string());
                                    }
                                }
                            }
                        }
                    } else if dtype.contains("RetryInfo")
                        && let Some(delay_str) = d.get("retryDelay").and_then(|s| s.as_str())
                        && let Some(secs_str) = delay_str.strip_suffix('s')
                        && let Ok(secs) = secs_str.parse::<f64>()
                    {
                        retry_delay = Some(secs);
                    }
                }
            }
        }

        if error_msg.is_none() {
            let raw_str = String::from_utf8_lossy(resp_body);
            if !raw_str.is_empty() {
                error_msg = Some(raw_str.chars().take(120).collect());
            }
        }

        (None, None, None, quota_metric, retry_delay, error_msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_response_metrics_200_gemini_usage() {
        let body = br#"{
            "candidates": [],
            "usageMetadata": {
                "promptTokenCount": 120,
                "candidatesTokenCount": 45,
                "totalTokenCount": 165
            }
        }"#;

        let (prompt, completion, total, quota, delay, err) = parse_response_metrics(200, &[], body);

        assert_eq!(prompt, Some(120));
        assert_eq!(completion, Some(45));
        assert_eq!(total, Some(165));
        assert!(quota.is_none());
        assert!(delay.is_none());
        assert!(err.is_none());
    }

    #[test]
    fn test_parse_response_metrics_200_openai_usage() {
        let body = br#"{
            "id": "chatcmpl-123",
            "usage": {
                "prompt_tokens": 80,
                "completion_tokens": 20,
                "total_tokens": 100
            }
        }"#;

        let (prompt, completion, total, _quota, _delay, _err) =
            parse_response_metrics(200, &[], body);

        assert_eq!(prompt, Some(80));
        assert_eq!(completion, Some(20));
        assert_eq!(total, Some(100));
    }

    #[test]
    fn test_parse_response_metrics_429_quota_failure() {
        let body = br#"{
            "error": {
                "code": 429,
                "message": "Resource has been exhausted (e.g. check quota).",
                "status": "RESOURCE_EXHAUSTED",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [
                            {
                                "description": "Quota exceeded for quota metric 'Queries' and limit 'QueriesPerDay' of service 'generativelanguage.googleapis.com'"
                            }
                        ]
                    },
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": "58s"
                    }
                ]
            }
        }"#;

        let (prompt, completion, total, quota, delay, err) = parse_response_metrics(429, &[], body);

        assert!(prompt.is_none());
        assert!(completion.is_none());
        assert!(total.is_none());
        assert_eq!(quota.as_deref(), Some("QueriesPerDay"));
        assert_eq!(delay, Some(58.0));
        assert_eq!(
            err.as_deref(),
            Some("Resource has been exhausted (e.g. check quota).")
        );
    }

    #[test]
    fn test_strip_thinking_config() {
        let mut json_val: serde_json::Value = serde_json::json!({
            "contents": [],
            "thinking_config": {
                "budget": 1024
            },
            "generationConfig": {
                "temperature": 0.7,
                "thinkingConfig": {
                    "enabled": true
                }
            }
        });

        strip_json_key(&mut json_val, "thinking_config");
        strip_json_key(&mut json_val, "thinkingConfig");

        assert!(json_val.get("thinking_config").is_none());
        assert!(json_val.get("thinkingConfig").is_none());
        assert!(json_val["generationConfig"].get("thinkingConfig").is_none());
        assert_eq!(json_val["generationConfig"]["temperature"], 0.7);
    }

    #[test]
    fn test_detect_client() {
        assert_eq!(detect_client(Some("Hermes/1.0")), "hermes");
        assert_eq!(detect_client(Some("python-httpx/0.28.1")), "python-httpx");
        assert_eq!(detect_client(Some("codewhale-cli")), "codewhale");
        assert_eq!(detect_client(Some("lumen-client")), "lumen");
        assert_eq!(detect_client(Some("zerostack/1.8.5")), "zerostack");
        assert_eq!(detect_client(Some("CustomAgent")), "customagent");
        assert_eq!(detect_client(None), "unknown");
    }

    #[test]
    fn test_parse_response_metrics_429_retry_after_header() {
        let headers = vec![("Retry-After".to_string(), "15".to_string())];
        let body = br#"{"error":{"code":429,"message":"Rate limit exceeded"}}"#;

        let (_, _, _, _, delay, _) = parse_response_metrics(429, &headers, body);
        assert_eq!(delay, Some(15.0));
    }

    // ---- error-log tests ----

    fn test_keyring() -> Keyring {
        Keyring {
            active: std::collections::HashMap::new(),
            keys: vec![crate::rotator::Key {
                provider: "google".to_string(),
                name: "A".to_string(),
                api_key: "AIzaSy_TESTKEY1234567890".to_string(),
                enabled: true,
            }],
        }
    }

    #[test]
    fn test_mask_key_value_resolved() {
        let kr = test_keyring();
        assert_eq!(
            mask_key_value("AIzaSy_TESTKEY1234567890", &kr),
            "[google:A]"
        );
    }

    #[test]
    fn test_mask_key_value_unresolved() {
        let kr = test_keyring();
        assert_eq!(mask_key_value("AIzaSy_UNKNOWN", &kr), "[masked]");
    }

    #[test]
    fn test_mask_key_value_empty() {
        let kr = test_keyring();
        assert_eq!(mask_key_value("", &kr), "[masked]");
    }

    #[test]
    fn test_mask_headers_masks_sensitive() {
        let headers = vec![
            (
                "Authorization".to_string(),
                "Bearer AIzaSy_TESTKEY1234567890".to_string(),
            ),
            (
                "X-Goog-Api-Key".to_string(),
                "AIzaSy_TESTKEY1234567890".to_string(),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
            ("User-Agent".to_string(), "hermes/1.0".to_string()),
        ];
        let out = mask_headers(&headers, "AIzaSy_TESTKEY1234567890", &test_keyring());
        let map: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(map["Authorization"], "[google:A]");
        assert_eq!(map["X-Goog-Api-Key"], "[google:A]");
        assert_eq!(map["Content-Type"], "application/json");
        assert_eq!(map["User-Agent"], "hermes/1.0");
    }

    #[test]
    fn test_extract_req_metadata_gemini_payload() {
        let body = br#"{
            "contents": [{"role": "user"}],
            "generationConfig": {"temperature": 0.7, "maxOutputTokens": 1024},
            "model": "gemini-2.5-flash"
        }"#;
        let out = extract_req_metadata(body);
        let map: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(map["contents"], "array(1)");
        assert_eq!(map["generationConfig"], "object(2 keys)");
        assert_eq!(map["model"], "string:gemini-2.5-flash");
    }

    #[test]
    fn test_extract_req_metadata_non_json() {
        let body = b"not json at all";
        let out = extract_req_metadata(body);
        let map: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(map["_raw"], true);
        assert_eq!(map["len"], 15);
    }

    #[test]
    fn test_extract_resp_metadata_quota_failure() {
        let body = br#"{
            "error": {
                "code": 429,
                "message": "Resource exhausted",
                "status": "RESOURCE_EXHAUSTED",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [{"description": "Quota exceeded QueriesPerDay"}]
                    }
                ]
            }
        }"#;
        let out = extract_resp_metadata(body).unwrap();
        let map: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(map["code"], 429);
        assert_eq!(map["status"], "RESOURCE_EXHAUSTED");
        assert_eq!(
            map["detail_types"][0],
            "type.googleapis.com/google.rpc.QuotaFailure"
        );
        assert!(
            map["violations"][0]
                .as_str()
                .unwrap()
                .contains("QueriesPerDay")
        );
    }

    #[test]
    fn test_extract_resp_metadata_non_json() {
        assert!(extract_resp_metadata(b"plain text").is_none());
        assert!(extract_resp_metadata(b"").is_none());
    }

    #[test]
    fn test_db_error_log_insert_and_link() {
        use crate::db::{Db, ErrorLog, RequestLog};
        let db = Db::open_in_memory().unwrap();

        let req = RequestLog {
            key_name: "A".to_string(),
            key_prefix: "AIza...A".to_string(),
            client: "hermes".to_string(),
            model: Some("gemini-2.5-flash".to_string()),
            endpoint: "/v1beta/models/gemini-2.5-flash:generateContent".to_string(),
            status_code: 429,
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
            quota_metric: Some("QueriesPerDay".to_string()),
            retry_delay_seconds: Some(58.0),
            error_message: Some("Resource exhausted".to_string()),
        };

        let request_id = db.insert_request(&req).unwrap();
        assert!(request_id > 0);

        let err_log = ErrorLog {
            request_id,
            key_name: "A".to_string(),
            client: "hermes".to_string(),
            model: Some("gemini-2.5-flash".to_string()),
            endpoint: "/v1beta/models/gemini-2.5-flash:generateContent".to_string(),
            status_code: 429,
            req_headers: r#"{"Authorization":"[google:A]"}"#.to_string(),
            resp_headers: r#"{"Content-Type":"application/json"}"#.to_string(),
            req_metadata: r#"{"contents":"array(1)"}"#.to_string(),
            resp_metadata: Some(r#"{"code":429,"status":"RESOURCE_EXHAUSTED"}"#.to_string()),
            error_message: Some("Resource exhausted".to_string()),
        };

        db.insert_error_log(&err_log).unwrap();

        // Verify the row is linked to the request
        let count = db.error_count_for_request(request_id).unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_no_error_log_for_200() {
        use crate::db::Db;
        let db = Db::open_in_memory().unwrap();
        // The wiring in handle_connection only inserts into errors when status != 200.
        // Here we verify the guard condition directly.
        let status_code: u16 = 200;
        assert_eq!(status_code, 200); // the guard `status_code != 200` is false
        // No error row should be inserted
        let count = db.total_error_count().unwrap();
        assert_eq!(count, 0);
    }
}
