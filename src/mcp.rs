use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::db::Db;
use crate::providers::{agy, opencode, zenmux};

const PROTOCOL_VERSION: &str = "2025-06-18";
const CACHE_TTL: Duration = Duration::from_secs(30);

const INSTRUCTIONS: &str = "\
Read-only brainjuice interoceptive budget tools backed by ZenMux, OpenCode Go, and \
Google One (antigravity-cli / agy). Call budget_status before starting long or \
expensive work to check remaining 5-hour, weekly and monthly quotas, reset times, \
balances and recent usage. API keys are never returned. Use zenmux_status, \
opencode_status or agy_status for a single provider. The server also exposes skills \
as prompts: budget-check, budget-aware-planning and quota-recovery.";

struct Prompt {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    text: &'static str,
}

const BUDGET_CHECK: &str = r#"Check the current cognitive budget before committing to work.

1. Call the `budget_status` tool.
2. Read the tightest meter for each provider:
   - ZenMux: `subscription.quota_5_hour`, `quota_7_day` and `month_cycle`; a negative
     `balance.total_credits` means the PAYG balance is exhausted.
   - OpenCode Go: `usage.rolling` (5 hours, 20% of the monthly allowance),
     `weekly` (50%) and `monthly` (full plan allowance).
   - Google One (`agy`): `windows` (`g5h`, `gw`, `3p5h`, `3pw`) and `binding_remaining_pct`.
3. Treat any meter with `status: "rate-limited"` / `"rate_limited"` or `remaining_pct: 0` as unavailable.
4. Prefer the provider with the highest remaining energy that can still cover the task.
5. If every provider is exhausted, or the remaining headroom is smaller than the
   expected task, say so with the actual numbers and ask the user before starting.
6. Re-check after long phases. Resets: ZenMux 5-hour / 7-day / plan period; OpenCode Go
   5-hour window, Monday 00:00 UTC weekly, paid period monthly; agy 5-hour / weekly.
"#;

const BUDGET_PLANNING: &str = r#"Plan long work within the remaining budget.

- Start with `budget_status` and quote the numbers your plan is based on.
- Estimate cost in relative terms: number of tool-heavy steps, expected context,
  model price tier.
- Split the task into checkpoints and re-check the budget between them.
- Keep a fallback provider ready; if the primary provider hits a limit mid-task,
  pause at a clean boundary instead of improvising.
- Use the cheaper model for mechanical edits and the stronger one for analysis or design.
- If you downgrade or switch providers because of budget, say which one and why;
  never hide it.
"#;

const QUOTA_RECOVERY: &str = r#"Respond to a rate-limited provider.

- Confirm the state with `budget_status`: read `status`, remaining percentage and reset time.
- If the reset is imminent, wait for it or switch to another provider.
- OpenCode Go monthly at 100% used means the plan allowance is spent until the paid period
  resets; ZenMux and Google One (`agy`) quotas are independent.
- Never retry a rate-limited provider in a loop. Back off, report the reset time, and
  continue on another provider or ask the user.
- Check whether the PAYG balance or Extra Usage can cover the overage before assuming
  work must stop.
"#;

const PROMPTS: &[Prompt] = &[
    Prompt {
        name: "budget-check",
        title: "Check cognitive budget",
        description: "Read the quota meters and decide whether work can start.",
        text: BUDGET_CHECK,
    },
    Prompt {
        name: "budget-aware-planning",
        title: "Plan work within budget",
        description: "Split long work into checkpoints that respect remaining quota.",
        text: BUDGET_PLANNING,
    },
    Prompt {
        name: "quota-recovery",
        title: "Recover from rate limits",
        description: "What to do when a provider is rate-limited or exhausted.",
        text: QUOTA_RECOVERY,
    },
];

#[derive(Default)]
struct Cache {
    zenmux: Option<(Instant, Value)>,
    opencode: Option<(Instant, Value)>,
    agy: Option<(Instant, Value)>,
}

impl Cache {
    fn zenmux_value(&mut self) -> Value {
        if let Some((fetched_at, value)) = &self.zenmux
            && fetched_at.elapsed() < CACHE_TTL
        {
            return value.clone();
        }

        let value = match zenmux::report_json() {
            Ok(data) => json!({"ok": true, "data": data}),
            Err(err) => json!({"ok": false, "error": err.to_string()}),
        };
        self.zenmux = Some((Instant::now(), value.clone()));
        value
    }

    fn opencode_value(&mut self) -> Value {
        if let Some((fetched_at, value)) = &self.opencode
            && fetched_at.elapsed() < CACHE_TTL
        {
            return value.clone();
        }

        let value = match opencode::report_json() {
            Ok(data) => json!({"ok": true, "data": data}),
            Err(err) => json!({"ok": false, "error": err.to_string()}),
        };
        self.opencode = Some((Instant::now(), value.clone()));
        value
    }

    fn agy_value(&mut self) -> Value {
        if let Some((fetched_at, value)) = &self.agy
            && fetched_at.elapsed() < CACHE_TTL
        {
            return value.clone();
        }

        let value = match Db::open().and_then(|db| agy::report_json(&db)) {
            Ok(data) => json!({"ok": true, "data": data}),
            Err(err) => json!({"ok": false, "error": err.to_string()}),
        };
        self.agy = Some((Instant::now(), value.clone()));
        value
    }
}

pub fn serve() -> Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut cache = Cache::default();

    for line in stdin.lock().lines() {
        let line = line.context("failed to read stdin")?;
        if line.trim().is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<Value>(&line) {
            Ok(message) => handle(message, &mut cache),
            Err(_) => Some(error_response(Value::Null, -32700, "Parse error")),
        };

        if let Some(response) = response {
            stdout.write_all(serde_json::to_string(&response)?.as_bytes())?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
        }
    }

    Ok(())
}

fn handle(message: Value, cache: &mut Cache) -> Option<Value> {
    if message.is_array() {
        return Some(error_response(
            Value::Null,
            -32600,
            "Batch requests are not supported",
        ));
    }

    let id = message.get("id").cloned();
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return id.map(|id| error_response(id, -32600, "Invalid request: missing method"));
    };

    let id = id?;

    let result = match method {
        "initialize" => Ok(initialize_result(&message)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools_list()),
        "tools/call" => call_tool(&message, cache),
        "prompts/list" => Ok(prompts_list()),
        "prompts/get" => prompt_get(&message),
        _ => Err((-32601, format!("Method not found: {method}"))),
    };

    Some(match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => error_response(id, code, &message),
    })
}

fn initialize_result(message: &Value) -> Value {
    let requested = message
        .get("params")
        .and_then(|params| params.get("protocolVersion"))
        .and_then(Value::as_str);
    let version = match requested {
        Some(version @ ("2024-11-05" | "2025-03-26" | "2025-06-18")) => version,
        _ => PROTOCOL_VERSION,
    };

    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}, "prompts": {}},
        "serverInfo": {
            "name": "brainjuice",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": INSTRUCTIONS,
    })
}

fn no_args_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false,
    })
}

fn tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "budget_status",
                "title": "Cognitive budget status",
                "description": "Return the current quota and usage status of every configured provider: \
    ZenMux (plan, 5-hour / 7-day / monthly Flow windows, PAYG balance, 7-day tokens and requests, flow rate), \
    OpenCode Go (rolling 5-hour, weekly, monthly meters), and Google One / agy (Gemini & 3P 5h/weekly windows). \
    Call this before long or expensive work to avoid rate-limited providers. Read-only; API keys are never returned.",
                "inputSchema": no_args_schema(),
            },
            {
                "name": "zenmux_status",
                "title": "ZenMux status",
                "description": "Return the ZenMux plan, quota windows, estimated monthly cycle usage, \
    PAYG balance, 7-day token/request usage and flow rate. Read-only.",
                "inputSchema": no_args_schema(),
            },
            {
                "name": "opencode_status",
                "title": "OpenCode Go status",
                "description": "Return the OpenCode Go rolling 5-hour, weekly and monthly allowance \
    meters with status, percentage used and reset times. Read-only.",
                "inputSchema": no_args_schema(),
            },
            {
                "name": "agy_status",
                "title": "Google One / agy status",
                "description": "Return Google One / antigravity-cli (agy) 5-hour and weekly quota windows \
    for Gemini and third-party model groups, falling back to EWMA local estimates if offline. Read-only.",
                "inputSchema": no_args_schema(),
            },
        ],
    })
}

fn prompts_list() -> Value {
    json!({
        "prompts": PROMPTS
            .iter()
            .map(|prompt| json!({
                "name": prompt.name,
                "title": prompt.title,
                "description": prompt.description,
                "arguments": [],
            }))
            .collect::<Vec<_>>(),
    })
}

fn prompt_get(message: &Value) -> Result<Value, (i64, String)> {
    let name = message
        .get("params")
        .and_then(|params| params.get("name"))
        .and_then(Value::as_str)
        .ok_or((-32602, "Missing prompt name".to_string()))?;
    let prompt = PROMPTS
        .iter()
        .find(|prompt| prompt.name == name)
        .ok_or((-32602, format!("Unknown prompt: {name}")))?;

    Ok(json!({
        "description": prompt.description,
        "messages": [{
            "role": "user",
            "content": {"type": "text", "text": prompt.text},
        }],
    }))
}

fn call_tool(message: &Value, cache: &mut Cache) -> Result<Value, (i64, String)> {
    let params = message
        .get("params")
        .ok_or((-32602, "Missing params".to_string()))?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((-32602, "Missing tool name".to_string()))?;

    match name {
        "budget_status" => {
            let zenmux = cache.zenmux_value();
            let opencode = cache.opencode_value();
            let agy = cache.agy_value();
            Ok(tool_result(&json!({
                "zenmux": zenmux,
                "opencode": opencode,
                "agy": agy,
            })))
        }
        "zenmux_status" => Ok(provider_tool_result(cache.zenmux_value())),
        "opencode_status" => Ok(provider_tool_result(cache.opencode_value())),
        "agy_status" => Ok(provider_tool_result(cache.agy_value())),
        other => Err((-32602, format!("Unknown tool: {other}"))),
    }
}

fn provider_tool_result(value: Value) -> Value {
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        tool_result(value.get("data").unwrap_or(&Value::Null))
    } else {
        tool_error(
            value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("provider unavailable"),
        )
    }
}

fn tool_result(value: &Value) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string()),
        }],
    })
}

fn tool_error(message: &str) -> Value {
    json!({
        "content": [{"type": "text", "text": message}],
        "isError": true,
    })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: i64, method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    #[test]
    fn handles_initialize() {
        let response = handle(
            request(
                1,
                "initialize",
                json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
            ),
            &mut Cache::default(),
        )
        .unwrap();

        assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(response["result"]["serverInfo"]["name"], "brainjuice");
        assert!(response["result"]["capabilities"]["tools"].is_object());
    }

    #[test]
    fn falls_back_to_latest_protocol_version() {
        let response = handle(
            request(1, "initialize", json!({"protocolVersion": "1999-01-01"})),
            &mut Cache::default(),
        )
        .unwrap();

        assert_eq!(response["result"]["protocolVersion"], PROTOCOL_VERSION);
    }

    #[test]
    fn lists_four_tools() {
        let response = handle(request(2, "tools/list", json!({})), &mut Cache::default()).unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();

        assert_eq!(tools.len(), 4);
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "budget_status",
                "zenmux_status",
                "opencode_status",
                "agy_status"
            ]
        );
        for tool in tools {
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
    }

    #[test]
    fn lists_three_skills_as_prompts() {
        let response =
            handle(request(5, "prompts/list", json!({})), &mut Cache::default()).unwrap();
        let prompts = response["result"]["prompts"].as_array().unwrap();
        let names: Vec<&str> = prompts
            .iter()
            .map(|prompt| prompt["name"].as_str().unwrap())
            .collect();

        assert_eq!(
            names,
            vec!["budget-check", "budget-aware-planning", "quota-recovery"]
        );
        assert!(
            prompts
                .iter()
                .all(|prompt| prompt["description"].as_str().unwrap().len() > 10)
        );
    }

    #[test]
    fn returns_skill_text_as_prompt_message() {
        let response = handle(
            request(6, "prompts/get", json!({"name": "budget-check"})),
            &mut Cache::default(),
        )
        .unwrap();
        let messages = response["result"]["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
        let text = messages[0]["content"]["text"].as_str().unwrap();
        assert!(text.contains("`budget_status`"));
        assert!(text.contains("rate-limited"));
    }

    #[test]
    fn rejects_unknown_prompt() {
        let response = handle(
            request(7, "prompts/get", json!({"name": "nope"})),
            &mut Cache::default(),
        )
        .unwrap();
        assert_eq!(response["error"]["code"], -32602);
    }

    #[test]
    fn ignores_notifications() {
        let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert!(handle(notification, &mut Cache::default()).is_none());
    }

    #[test]
    fn rejects_unknown_method() {
        let response = handle(
            request(3, "resources/list", json!({})),
            &mut Cache::default(),
        )
        .unwrap();
        assert_eq!(response["error"]["code"], -32601);
    }

    #[test]
    fn rejects_unknown_tool() {
        let response = handle(
            request(4, "tools/call", json!({"name": "nope", "arguments": {}})),
            &mut Cache::default(),
        )
        .unwrap();
        assert_eq!(response["error"]["code"], -32602);
    }

    #[test]
    fn rejects_batch_requests() {
        let response = handle(
            json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]),
            &mut Cache::default(),
        )
        .unwrap();
        assert_eq!(response["error"]["code"], -32600);
    }

    #[test]
    fn reports_parse_errors() {
        let response = error_response(Value::Null, -32700, "Parse error");
        assert!(response["error"]["message"] == "Parse error");
    }
}
