use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use crate::db::{Db, QuotaAnchor};
use crate::metabolic::{
    WEEKLY_WINDOW_SECS, canonical_provider, evaluate_anchor, format_metabolic_tag,
    parse_compact_duration,
};
use crate::providers::{agy, opencode, zenmux};
use crate::rotator::{self, CheckStatus, Key, Keyring, check_key};
use crate::{hook, mcp, proxy};

fn print_help() {
    println!(
        "Usage:\n  \
         brainjuice rotate <provider> [--check]   Rotate to next key for provider (optional: verify quota)\n  \
         brainjuice check [provider]            Check quota and validity of keys (all or specific provider)\n  \
         brainjuice status                      Show active keys and indices by provider\n  \
         brainjuice list                        List all keys grouped by provider\n  \
         brainjuice set <provider> <name>       Jump to a specific key by name\n  \
         brainjuice enable <provider> <name>    Enable a key by name\n  \
         brainjuice disable <provider> <name>   Disable a key by name\n  \
         brainjuice proxy start [--foreground] [--port <p>]  Start proxy daemon (default port: 8088)\n  \
         brainjuice proxy stop                               Stop the running proxy daemon\n  \
         brainjuice proxy status [--port <p>]                Show proxy daemon status\n  \
         brainjuice stats                       Display proxy stats and ZenMux/OpenCode Go/agy account status\n  \
         brainjuice zenmux [--json]             Show ZenMux plan, quotas, cycle usage, balance and flow rate\n  \
         brainjuice opencode [--json]           Show OpenCode Go usage limits\n  \
         brainjuice agy-status [--json]         Show Google One / antigravity-cli (agy) quota status\n  \
         brainjuice agy [--auto-model] [--force] [--fallback-threshold <pct>] [--] <args...>  Run agy with interoception\n  \
         brainjuice sync --provider <p> --pct <0..100> --reset <dur> [--window <dur>]  Anchor rolling quota & burn-rate\n  \
         brainjuice mcp                         Run the MCP budget server on stdio\n  \
         brainjuice hook                        Run the Codewhale message_submit budget hook\n  \
         brainjuice hook agy-pre                Run the agy PreInvocation hook\n  \
         brainjuice hook agy-stop               Run the agy Stop hook\n  \
         brainjuice hook-turn                   Record the Codewhale session provider from turn_end\n  \
         brainjuice help                        Show this help message"
    );
}

fn cmd_rotate(provider: &str, check: bool) -> Result<()> {
    let mut keyring = Keyring::load()?;
    let prov_lower = provider.to_lowercase();

    let provider_indices: Vec<usize> = keyring
        .keys
        .iter()
        .enumerate()
        .filter(|(_, k)| k.provider.eq_ignore_ascii_case(&prov_lower))
        .map(|(i, _)| i)
        .collect();

    if provider_indices.is_empty() {
        bail!("unknown provider '{provider}' or no keys found for it");
    }

    if !check {
        let next_index = keyring.rotate_index_for_provider(&prov_lower)?;
        return rotator::rotate_to(&mut keyring, &prov_lower, next_index);
    }

    let current_idx = *keyring
        .active
        .get(&prov_lower)
        .unwrap_or(&provider_indices[0]);
    let pos = provider_indices
        .iter()
        .position(|&i| i == current_idx)
        .unwrap_or(0);
    let total = provider_indices.len();

    let mut candidate_index = None;
    for step in 1..=total {
        let next_pos = (pos + step) % total;
        let idx = provider_indices[next_pos];
        let key = &keyring.keys[idx];
        if !key.enabled {
            continue;
        }

        print!("Checking key '{}' [{}]... ", key.name, key.provider);
        match check_key(&key.provider, &key.api_key) {
            CheckStatus::Ok => {
                println!("✓ OK");
                candidate_index = Some(idx);
                break;
            }
            CheckStatus::QuotaExhausted(reason) => {
                println!("✗ {reason}");
            }
            CheckStatus::InvalidKey(reason) => {
                println!("✗ {reason}");
            }
            CheckStatus::NetworkError(err) => {
                println!("? Network error: {err}");
            }
        }
    }

    if let Some(target_index) = candidate_index {
        rotator::rotate_to(&mut keyring, &prov_lower, target_index)
    } else {
        bail!("no usable keys found with available quota for provider '{provider}'");
    }
}

fn cmd_check(provider: Option<&str>) -> Result<()> {
    let keyring = Keyring::load()?;

    if let Some(prov) = provider {
        let prov_lower = prov.to_lowercase();
        let provider_keys: Vec<(usize, &Key)> = keyring
            .keys
            .iter()
            .enumerate()
            .filter(|(_, k)| k.provider.eq_ignore_ascii_case(&prov_lower))
            .collect();

        if provider_keys.is_empty() {
            bail!("unknown provider '{prov}' or no keys found for it");
        }

        println!("Checking all keys for provider '{prov}'...");
        for (i, key) in provider_keys {
            let status = check_key(&key.provider, &key.api_key);
            let active_idx = keyring
                .active
                .get(&key.provider)
                .copied()
                .unwrap_or(usize::MAX);
            print_key_status(key, status, i == active_idx);
        }
    } else {
        println!("Checking all keys in keyring across all providers...");
        for (i, key) in keyring.keys.iter().enumerate() {
            let status = check_key(&key.provider, &key.api_key);
            let active_idx = keyring
                .active
                .get(&key.provider)
                .copied()
                .unwrap_or(usize::MAX);
            print_key_status(key, status, i == active_idx);
        }
    }

    Ok(())
}

fn print_key_status(key: &Key, status: CheckStatus, is_active: bool) {
    let active_tag = if is_active { " [active]" } else { "" };
    let enabled_tag = if !key.enabled { " (disabled)" } else { "" };

    let status_str = match status {
        CheckStatus::Ok => "✓ OK".to_string(),
        CheckStatus::QuotaExhausted(reason) => format!("✗ {reason}"),
        CheckStatus::InvalidKey(reason) => format!("✗ {reason}"),
        CheckStatus::NetworkError(err) => format!("? Network error: {err}"),
    };

    println!(
        "  {:<12} [{}] {enabled_tag}{active_tag} → {status_str}",
        key.name, key.provider
    );
}

fn cmd_status() -> Result<()> {
    let keyring = Keyring::load()?;
    let providers = keyring.list_providers();
    println!("Active keys by provider:");
    for p in providers {
        if let Some(active) = keyring.active_key_for_provider(&p) {
            let status_str = if active.enabled { "" } else { " (disabled)" };
            let provider_indices: Vec<usize> = keyring
                .keys
                .iter()
                .enumerate()
                .filter(|(_, k)| k.provider == p)
                .map(|(i, _)| i)
                .collect();
            let pos = provider_indices
                .iter()
                .position(|&i| keyring.keys.get(i).is_some_and(|k| k.name == active.name))
                .unwrap_or(0);
            println!(
                "  {:<12} → {}{}  ({}/{})",
                p,
                active.name,
                status_str,
                pos + 1,
                provider_indices.len()
            );
        }
    }
    Ok(())
}

fn cmd_list() -> Result<()> {
    let keyring = Keyring::load()?;
    let providers = keyring.list_providers();
    for p in providers {
        println!("[{p}]");
        let provider_keys: Vec<(usize, &Key)> = keyring
            .keys
            .iter()
            .enumerate()
            .filter(|(_, k)| k.provider == p)
            .collect();
        let active_idx = keyring.active.get(&p).copied();

        for (i, key) in provider_keys {
            let active_tag = if Some(i) == active_idx {
                "   ← active"
            } else {
                ""
            };
            let disabled_tag = if !key.enabled { " (disabled)" } else { "" };
            println!("  [{i}] {}{disabled_tag}{active_tag}", key.name);
        }
    }
    Ok(())
}

fn cmd_set(provider: &str, name: &str) -> Result<()> {
    let mut keyring = Keyring::load()?;
    let target_index = keyring
        .find_by_provider_and_name(provider, name)
        .with_context(|| format!("key '{name}' not found for provider '{provider}'"))?;
    let prov_lower = keyring.keys[target_index].provider.to_lowercase();
    rotator::rotate_to(&mut keyring, &prov_lower, target_index)
}

fn cmd_stats() -> Result<()> {
    let db = Db::open()?;
    let stats = db.query_summary_today()?;
    let client_stats = db.query_client_summary_today()?;
    let model_stats = db.query_model_summary_today()?;
    let event_stats = db.query_provider_events_today()?;

    println!("Today's usage statistics (~/.local/share/brainjuice/metrics.db):");
    if stats.is_empty()
        && client_stats.is_empty()
        && model_stats.is_empty()
        && event_stats.is_empty()
    {
        println!("  No requests logged today.");
        println!(
            "  (Start the proxy with `brainjuice proxy` and point GEMINI_BASE_URL to it to log requests)"
        );
    }

    let max_len = stats
        .iter()
        .map(|s| s.key_name.chars().count())
        .chain(client_stats.iter().map(|cs| cs.client.chars().count()))
        .chain(model_stats.iter().map(|ms| ms.model.chars().count()))
        .chain(event_stats.iter().map(|es| es.provider.chars().count()))
        .max()
        .unwrap_or(5)
        .max(5);
    let col_width = max_len.max(28);

    if !stats.is_empty() {
        println!("\n[By Key]");
        println!(
            "{:<w$} {:>10} {:>12} {:>8} {:>8} {:>8} {:<24}",
            "KEY",
            "REQUESTS",
            "TOKENS",
            "200 OK",
            "429 ERR",
            "OTHER",
            "LAST 429 REASON",
            w = col_width
        );
        println!(
            "{:-<w$} {:-<10} {:-<12} {:-<8} {:-<8} {:-<8} {:-<24}",
            "",
            "",
            "",
            "",
            "",
            "",
            "",
            w = col_width
        );

        for s in stats {
            let reason = if s.count_429 > 0 {
                let metric = s.last_quota_metric.unwrap_or_else(|| "429".to_string());
                let delay_str = s
                    .last_retry_delay
                    .map(|d| format!(" ({d}s)"))
                    .unwrap_or_default();
                let time_str = s
                    .last_429_time
                    .map(|t| format!(" @ {t}"))
                    .unwrap_or_default();
                format!("{metric}{delay_str}{time_str}")
            } else {
                "-".to_string()
            };

            println!(
                "{:<w$} {:>10} {:>12} {:>8} {:>8} {:>8} {:<24}",
                s.key_name,
                s.total_requests,
                s.total_tokens,
                s.count_200,
                s.count_429,
                s.count_other,
                reason,
                w = col_width
            );
        }
    }

    if !client_stats.is_empty() {
        println!("\n[By Client]");
        println!(
            "{:<w$} {:>10} {:>12} {:>8} {:>8} {:>8}",
            "CLIENT",
            "REQUESTS",
            "TOKENS",
            "200 OK",
            "429 ERR",
            "OTHER",
            w = col_width
        );
        println!(
            "{:-<w$} {:-<10} {:-<12} {:-<8} {:-<8} {:-<8}",
            "",
            "",
            "",
            "",
            "",
            "",
            w = col_width
        );

        for cs in client_stats {
            println!(
                "{:<w$} {:>10} {:>12} {:>8} {:>8} {:>8}",
                cs.client,
                cs.total_requests,
                cs.total_tokens,
                cs.count_200,
                cs.count_429,
                cs.count_other,
                w = col_width
            );
        }
    }

    if !model_stats.is_empty() {
        println!("\n[By Model]");
        println!(
            "{:<w$} {:>10} {:>12} {:>8} {:>8} {:>8}",
            "MODEL",
            "REQUESTS",
            "TOKENS",
            "200 OK",
            "429 ERR",
            "OTHER",
            w = col_width
        );
        println!(
            "{:-<w$} {:-<10} {:-<12} {:-<8} {:-<8} {:-<8}",
            "",
            "",
            "",
            "",
            "",
            "",
            w = col_width
        );

        for ms in model_stats {
            println!(
                "{:<w$} {:>10} {:>12} {:>8} {:>8} {:>8}",
                ms.model,
                ms.total_requests,
                ms.total_tokens,
                ms.count_200,
                ms.count_429,
                ms.count_other,
                w = col_width
            );
        }
    }

    if !event_stats.is_empty() {
        println!("\n[Provider Events]");
        println!(
            "{:<w$} {:<14} {:>10} {:>12} {:>10} {:>10}",
            "PROVIDER",
            "HARNESS",
            "EVENTS",
            "TOKENS",
            "SATURATED",
            "AVG MS",
            w = col_width
        );
        println!(
            "{:-<w$} {:-<14} {:-<10} {:-<12} {:-<10} {:-<10}",
            "",
            "",
            "",
            "",
            "",
            "",
            w = col_width
        );

        for es in event_stats {
            println!(
                "{:<w$} {:<14} {:>10} {:>12} {:>10} {:>10}",
                es.provider,
                es.harness,
                es.total_events,
                es.total_tokens,
                es.saturated_count,
                es.avg_latency_ms,
                w = col_width
            );
        }
    }

    print_account_status(&db);

    Ok(())
}

fn print_account_status(db: &Db) {
    if let Ok(keyring) = Keyring::load() {
        let has_provider = |provider: &str| keyring.keys.iter().any(|key| key.provider == provider);

        if has_provider("zenmux-monitor") {
            match zenmux::status_lines() {
                Ok(lines) => println!("\n{lines}"),
                Err(err) => eprintln!("warning: ZenMux status unavailable: {err}"),
            }
        }

        if has_provider("opencode") {
            match opencode::status_lines() {
                Ok(lines) => println!("\n{lines}"),
                Err(err) => eprintln!("warning: OpenCode Go status unavailable: {err}"),
            }
        }
    }

    if let Ok(lines) = agy::status_lines(db) {
        println!("\n{lines}");
    }

    if let Ok(anchors) = db.list_anchors() {
        let now = now_secs();
        let active: Vec<_> = anchors.into_iter().filter(|a| a.reset_at > now).collect();
        if !active.is_empty() {
            println!("\n[Metabolic Anchors]");
            for anchor in active {
                let state = evaluate_anchor(&anchor, agy::default_weekly_cap_tokens(db), now);
                println!("  {}", format_metabolic_tag(&state, now, &[]));
            }
        }
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn cmd_sync(args: &[String]) -> Result<()> {
    let mut provider: Option<String> = None;
    let mut pct: Option<f64> = None;
    let mut reset: Option<String> = None;
    let mut window_secs: i64 = WEEKLY_WINDOW_SECS;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(val) = arg.strip_prefix("--provider=") {
            provider = Some(val.to_string());
        } else if arg == "--provider" {
            i += 1;
            provider = Some(args.get(i).context("--provider requires a value")?.clone());
        } else if let Some(val) = arg.strip_prefix("--pct=") {
            pct = Some(
                val.parse::<f64>()
                    .with_context(|| format!("invalid --pct value '{val}'"))?,
            );
        } else if arg == "--pct" {
            i += 1;
            let val = args.get(i).context("--pct requires a value")?;
            pct = Some(
                val.parse::<f64>()
                    .with_context(|| format!("invalid --pct value '{val}'"))?,
            );
        } else if let Some(val) = arg.strip_prefix("--reset=") {
            reset = Some(val.to_string());
        } else if arg == "--reset" {
            i += 1;
            reset = Some(args.get(i).context("--reset requires a value")?.clone());
        } else if let Some(val) = arg.strip_prefix("--window=") {
            window_secs = parse_compact_duration(val)?;
        } else if arg == "--window" {
            i += 1;
            let val = args.get(i).context("--window requires a value")?;
            window_secs = parse_compact_duration(val)?;
        } else {
            bail!("unknown sync argument '{arg}'");
        }
        i += 1;
    }

    let provider_raw = provider.context("sync requires --provider <name> (e.g., google-one)")?;
    let pct_val = pct.context("sync requires --pct <0..100>")?;
    if !(0.0..=100.0).contains(&pct_val) {
        bail!("--pct must be between 0 and 100 (got {pct_val})");
    }
    let reset_raw = reset.context("sync requires --reset <duration> (e.g., 5d, 12h, 3d12h)")?;
    let reset_secs = parse_compact_duration(&reset_raw)?;

    let canonical = canonical_provider(&provider_raw);
    let now = now_secs();
    let anchor = QuotaAnchor {
        provider: canonical.clone(),
        pct_remaining: pct_val / 100.0,
        reset_at: now + reset_secs,
        window_secs,
        anchored_at: now,
        drift_tokens: 0,
    };

    let db = Db::open()?;
    db.upsert_anchor(&anchor)?;

    let fallbacks = db
        .latest_fallbacks(&canonical, 300, now)
        .unwrap_or_default();
    let state = evaluate_anchor(&anchor, agy::default_weekly_cap_tokens(&db), now);
    println!("{}", format_metabolic_tag(&state, now, &fallbacks));
    Ok(())
}

fn cmd_set_enabled(provider: &str, name: &str, enabled: bool) -> Result<()> {
    let mut keyring = Keyring::load()?;
    let target_index = keyring
        .find_by_provider_and_name(provider, name)
        .with_context(|| format!("key '{name}' not found for provider '{provider}'"))?;

    keyring.keys[target_index].enabled = enabled;
    keyring.save()?;

    let action_str = if enabled { "Enabled" } else { "Disabled" };
    println!("{action_str} key: {name}");
    Ok(())
}

pub fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    if args.get(1).map(String::as_str) == Some("agy") {
        let code = agy::cmd_wrapper(&args[2..])?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    if args.get(1).map(String::as_str) == Some("sync") {
        return cmd_sync(&args[2..]);
    }

    match args.len() {
        1 => {
            print_help();
            Ok(())
        }
        2 => match args[1].as_str() {
            "check" => cmd_check(None),
            "status" => cmd_status(),
            "list" => cmd_list(),
            "stats" => cmd_stats(),
            "zenmux" => zenmux::cmd(false),
            "opencode" => opencode::cmd(false),
            "agy-status" => agy::cmd_status(false),
            "mcp" => mcp::serve(),
            "hook" => hook::run(),
            "hook-turn" => hook::record_turn(),
            "proxy" => proxy::run_proxy_command("status", 8088, false),
            "help" | "-h" | "--help" => {
                print_help();
                Ok(())
            }
            "rotate" => {
                bail!("missing provider name for 'rotate' command (e.g., brainjuice rotate groq)")
            }
            "set" => bail!(
                "missing provider and key name for 'set' command (e.g., brainjuice set google C)"
            ),
            "enable" => bail!(
                "missing provider and key name for 'enable' command (e.g., brainjuice enable google C)"
            ),
            "disable" => bail!(
                "missing provider and key name for 'disable' command (e.g., brainjuice disable google C)"
            ),
            other => bail!("unknown command '{other}'"),
        },
        3 => match (args[1].as_str(), args[2].as_str()) {
            ("rotate", provider) => cmd_rotate(provider, false),
            ("check", provider) => cmd_check(Some(provider)),
            ("set", _) | ("enable", _) | ("disable", _) => {
                bail!(
                    "missing key name for '{}' command (e.g., brainjuice {} google C)",
                    args[1],
                    args[1]
                )
            }
            ("zenmux", "--json") => zenmux::cmd(true),
            ("opencode", "--json") => opencode::cmd(true),
            ("agy-status", "--json") => agy::cmd_status(true),
            ("hook", "agy-pre") => hook::run_agy_pre(),
            ("hook", "agy-stop") => hook::run_agy_stop(),
            ("proxy", action) => proxy::run_proxy_command(action, 8088, false),
            (other, _) => bail!("unknown command or flag '{other} {}'", args[2]),
        },
        4 => match (args[1].as_str(), args[2].as_str(), args[3].as_str()) {
            ("rotate", provider, "--check") => cmd_rotate(provider, true),
            ("set", provider, name) => cmd_set(provider, name),
            ("enable", provider, name) => cmd_set_enabled(provider, name, true),
            ("disable", provider, name) => cmd_set_enabled(provider, name, false),
            ("proxy", action, "--foreground") => proxy::run_proxy_command(action, 8088, true),
            ("proxy", action, port_str) => {
                let port = port_str
                    .parse::<u16>()
                    .with_context(|| format!("invalid port number '{port_str}'"))?;
                proxy::run_proxy_command(action, port, false)
            }
            (other, arg1, arg2) => bail!("unknown command arguments '{other} {arg1} {arg2}'"),
        },
        _ => {
            if args.get(1).map(String::as_str) == Some("proxy") {
                let action = args.get(2).map(String::as_str).unwrap_or("");
                let mut port = 8088u16;
                let mut foreground = false;
                let mut i = 3;
                while i < args.len() {
                    match args[i].as_str() {
                        "--foreground" => foreground = true,
                        "--port" => {
                            i += 1;
                            if i >= args.len() {
                                bail!("--port requires a value");
                            }
                            port = args[i]
                                .parse::<u16>()
                                .with_context(|| format!("invalid port number '{}'", args[i]))?;
                        }
                        other => bail!("unknown proxy argument '{other}'"),
                    }
                    i += 1;
                }
                proxy::run_proxy_command(action, port, foreground)
            } else {
                bail!("unexpected arguments provided")
            }
        }
    }
}
