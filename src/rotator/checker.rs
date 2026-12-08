use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    QuotaExhausted(String),
    InvalidKey(String),
    NetworkError(String),
}

pub fn check_key(provider: &str, api_key: &str) -> CheckStatus {
    match provider.to_lowercase().as_str() {
        "google" => check_google_key(api_key),
        "groq" => check_groq_key(api_key),
        "openrouter" => check_openrouter_key(api_key),
        _ => check_bearer_key(provider, api_key),
    }
}

pub fn check_google_key(api_key: &str) -> CheckStatus {
    let url = format!("https://generativelanguage.googleapis.com/v1beta/models?key={api_key}");
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();

    match agent.get(&url).call() {
        Ok(_) => CheckStatus::Ok,
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            parse_http_error(code, &body)
        }
        Err(ureq::Error::Transport(err)) => CheckStatus::NetworkError(err.to_string()),
    }
}

pub fn check_groq_key(api_key: &str) -> CheckStatus {
    let url = "https://api.groq.com/openai/v1/models";
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();

    match agent
        .get(url)
        .set("Authorization", &format!("Bearer {api_key}"))
        .call()
    {
        Ok(_) => CheckStatus::Ok,
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            parse_http_error(code, &body)
        }
        Err(ureq::Error::Transport(err)) => CheckStatus::NetworkError(err.to_string()),
    }
}

pub fn check_openrouter_key(api_key: &str) -> CheckStatus {
    let url = "https://openrouter.ai/api/v1/auth/key";
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();

    match agent
        .get(url)
        .set("Authorization", &format!("Bearer {api_key}"))
        .call()
    {
        Ok(_) => CheckStatus::Ok,
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            parse_http_error(code, &body)
        }
        Err(ureq::Error::Transport(err)) => CheckStatus::NetworkError(err.to_string()),
    }
}

pub fn check_bearer_key(provider: &str, api_key: &str) -> CheckStatus {
    let url = format!("https://api.{provider}.com/v1/models");
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();

    match agent
        .get(&url)
        .set("Authorization", &format!("Bearer {api_key}"))
        .call()
    {
        Ok(_) => CheckStatus::Ok,
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            parse_http_error(code, &body)
        }
        Err(ureq::Error::Transport(err)) => CheckStatus::NetworkError(err.to_string()),
    }
}

fn parse_http_error(code: u16, body: &str) -> CheckStatus {
    let lower = body.to_lowercase();
    match code {
        429 => {
            let desc = if lower.contains("perday")
                || lower.contains("per_day")
                || lower.contains("day")
                || lower.contains("quota")
            {
                "Quota exhausted (Daily limit / Quota)".to_string()
            } else if lower.contains("perminute")
                || lower.contains("per_minute")
                || lower.contains("rate_limit")
            {
                "Rate limited (Per minute)".to_string()
            } else {
                format!(
                    "Rate limited / Quota exhausted (HTTP 429): {}",
                    extract_error_message(body)
                )
            };
            CheckStatus::QuotaExhausted(desc)
        }
        400 | 401 | 403 => {
            let msg = if lower.contains("api_key_invalid")
                || lower.contains("invalid api key")
                || lower.contains("api key not valid")
                || lower.contains("unauthorized")
                || lower.contains("invalid_api_key")
            {
                "Invalid API key".to_string()
            } else {
                format!("HTTP {code} ({})", extract_error_message(body))
            };
            CheckStatus::InvalidKey(msg)
        }
        other => {
            CheckStatus::NetworkError(format!("HTTP {other} ({})", extract_error_message(body)))
        }
    }
}

fn extract_error_message(json_body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(json_body) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
        {
            return msg.to_string();
        }
        if let Some(msg) = val.get("message").and_then(|m| m.as_str()) {
            return msg.to_string();
        }
    }
    if json_body.len() > 80 {
        format!("{}...", &json_body[..80])
    } else {
        json_body.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_error_message_from_json() {
        let json = r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}"#;
        assert_eq!(
            extract_error_message(json),
            "API key not valid. Please pass a valid API key."
        );
    }
}
