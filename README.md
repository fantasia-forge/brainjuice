<p align="center">
  <img src="assets/icon.svg" width="128" alt="brainjuice icon"/>
</p>

# brainjuice

[![CI](https://github.com/fantasia-forge/brainjuice/actions/workflows/ci.yml/badge.svg)](https://github.com/fantasia-forge/brainjuice/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

**Metabolic interoception for LLMs** — Fantasia Forge.

> *"LLMs do not need more megawatts; they need to feel the cost of their thinking."*

Instead of treating HTTP `429` rate limits as opaque external exceptions handled by blind retry/backoff loops, `brainjuice` injects each backend's residual energy (rolling quotas, reset windows, and available fallbacks) directly into the model context on every turn.

Without fine-tuning or rigid imperative rules, models exhibit homeostatic self-regulation: divergent exploration when energy is high, concise exploitation when energy drops.

---

## Architecture

`brainjuice` is a single local-first Rust binary (`edition = 2024`) backed by SQLite in `WAL` mode, with no async runtime and no external runtime dependencies.

```
                  ┌──────────────────────────────────────────┐
                  │         Client Harnesses & CLIs          │
                  │  Codewhale   agy (Google One)   Hermes   │
                  └─────┬─────────────┬───────────────┬──────┘
                        │             │               │
         hook / hook-turn│   agy-pre/stop & wrapper   │ HTTP (:8088)
                        ▼             ▼               ▼
                  ┌──────────────────────────────────────────┐
                  │                brainjuice                │
                  │  telemetry ─ hook ─ mcp ─ proxy ─ cli    │
                  └─────┬─────────────────────────────┬──────┘
                        │                             │
        ┌───────────────┴───────────────┐             │
        ▼                               ▼             ▼
┌───────────────────┐         ┌──────────────────┐  ┌─────────────────────────┐
│    providers/     │         │     rotator/     │  │   SQLite WAL store      │
│  opencode         │         │  keyring.toml    │  │ ~/.local/share/         │
│  zenmux           │         │  checker         │  │   brainjuice/metrics.db │
│  agy (EWMA+usage) │         │  targets:        │  │                         │
└───────────────────┘         │   hermes         │  │ - requests / errors     │
                              │   codewhale      │  │ - sessions              │
                              │   lumen          │  │ - quota_snapshots       │
                              │   zerostack      │  │ - provider_events       │
                              └──────────────────┘  │ - calibration_models    │
                                                    └─────────────────────────┘
```

---

## Interoceptive Telemetry Line

Every hook and wrapper renders a compact, model-agnostic energy line where `100%` means full capacity and `0%` means exhausted:

```text
[brainjuice] <provider>:<account> energy=<~pct>% (<window>:<pct>%[RL][@<reset>] ...) [status=<state>] [fallback=<p>:<pct>%,...]
```

Examples:

```text
[brainjuice] opencode:main energy=33% (5h:100%@11-23T23:43Z w:33%@11-30 m:0%RL@12-15) fallback=zenmux:62%,agy:49%
[brainjuice] zenmux:starter energy=49% (5h:49%@11-23T22:57Z 7d:62%@11-30 m:88%@12-23)
[brainjuice] agy:google-one energy=49% (gw:49%@12-14 g5h:99%@12-08T23:37Z) fallback=opencode:67%
[brainjuice] agy:google-one energy=~42% (g5h:42% gw:78%)
```

- `energy=` reports the tightest active window (`min(remaining_pct)`).
- `~` marks locally estimated capacity (EWMA + token window sums) when live telemetry is unreachable.
- `RL` marks a rate-limited window.
- `fallback=` lists other backends with cached healthy quota within the last 300s.

---

## Integrations

### 1. Codewhale (`~/.codewhale/config.toml`)

```toml
[[hooks.hooks]]
name = "brainjuice-budget"
event = "message_submit"
command = "~/.cargo/bin/brainjuice hook"
timeout_secs = 20

[[hooks.hooks]]
name = "brainjuice-provider"
event = "turn_end"
command = "~/.cargo/bin/brainjuice hook-turn"
timeout_secs = 5
```

- `hook-turn` records `session_id -> provider` in SQLite (`sessions`).
- `hook` reads the provider (or `BRAINJUICE_HOOK_PROVIDER`), caches snapshots for 60s in `quota_snapshots`, and appends `[brainjuice] ...` to the submitted message.

Register the MCP server:

```bash
codewhale mcp add brainjuice --command ~/.cargo/bin/brainjuice --arg mcp
```

### 2. Google One / `antigravity-cli` (`agy`)

`agy` uses OAuth against internal CodeAssist endpoints and is invisible to standard API proxies. `brainjuice` integrates with it in two complementary ways:

1. **Native hooks (`~/.gemini/config/hooks.json`)**:
   ```json
   {
     "brainjuice": {
       "PreInvocation": [
         {
           "type": "command",
           "command": "~/.cargo/bin/brainjuice hook agy-pre",
           "timeout": 15
         }
       ],
       "Stop": [
         {
           "type": "command",
           "command": "~/.cargo/bin/brainjuice hook agy-stop",
           "timeout": 10
         }
       ]
     }
   }
   ```
   `agy-pre` emits strict protojson `injectSteps` at `invocationNum == 0` or whenever binding energy drops to `<= 15%`. `agy-stop` logs token consumption, detects saturation (`429`, `RESOURCE_EXHAUSTED`, `MAX_TOKEN_BUDGET_EXCEEDED`), and updates the EWMA calibration model.

2. **CLI wrapper (`brainjuice agy`)**:
   ```bash
   brainjuice agy --auto-model --fallback-threshold 10 -- -p "refactor module" --output-format json
   ```
   - **Pre-execution**: loads active weekly anchor (`quota_anchors`) or fetches `agy usage --json` (60s SQLite cache; falls back to EWMA estimate offline), prints `[brainjuice | ...]` to `stderr`, and enforces the metabolic regime:
     - `ABONDANCE` (`> 60%` and `>= time_left_ratio`): `Neon`/`Pro`/high effort allowed.
     - `ECONOME` (`< time_left_ratio` or `<= 60%`): prefers `Hydrogen`/`Carbon`, lower `--effort`, concise output (`--auto-model` downgrades `Neon`/`Thinking` to `gemini-4-carbon-medium` or `gemini-4-hydrogen-medium` with `--effort medium`).
     - `SURVIE` (`<= 15%`): blocks `Neon`/`Pro`/`Thinking` unless `--force` is passed or `--auto-model` downgrades to `gemini-4-hydrogen-low` with `--effort low`.
   - **Intra-account fallback**: surfaces `fallback=claude-3p:100%` when the Gemini bucket tightens while the Claude 5.5 bucket still has quota.
   - **Post-execution**: parses JSON/NDJSON usage + `stderr`, records latency/tokens/exit code in `provider_events`, accumulates anchor `drift_tokens`, detects silent model downgrades, and recalibrates `calibration_models`.

3. **Weekly calibration & burn-rate anchoring (`brainjuice sync`)**:
   ```bash
   brainjuice sync --provider google-one --pct 50 --reset 5d
   # Supports compact durations: 5d, 12h, 3d12h, 45m
   ```
   Anchors `quota_anchors` in SQLite, resets local drift, and computes `target_daily_burn = pct_remaining / max(days_left, 0.1)`:
   ```text
   [brainjuice | google-one: 50% left (reset 5d0h) | burn-budget: 10.0%/day | state: ECONOME -> prefer Hydrogen/Carbon, lower effort, concise]
   ```

### 3. Generic Harnesses (MCP + Passive Proxy)

- **MCP (`brainjuice mcp`)**: stdio JSON-RPC server (`2025-06-18`) exposing read-only tools `budget_status`, `zenmux_status`, `opencode_status`, `agy_status` (30s cache, never returns API keys) and prompts `budget-check`, `budget-aware-planning`, `quota-recovery`.
- **Passive Gemini HTTP proxy (`brainjuice proxy start`)**: listens on `127.0.0.1:8088`, strips `thinking_config`/`thinkingConfig`, masks sensitive headers, logs requests and non-200 errors into SQLite `requests`/`errors` without storing prompt/completion text.

---

## Configuration & CLI Reference

Copy `keyring.toml.example` to `~/.config/brainjuice/keyring.toml` (permissions `600`).

```bash
cargo install --path .

brainjuice status                    # Active keys by provider
brainjuice list                      # List keys (values never printed)
brainjuice rotate <provider> [--check]
brainjuice set <provider> <name>
brainjuice enable|disable <provider> <name>
brainjuice check [provider]

brainjuice zenmux [--json]           # ZenMux Flow & cycle estimate
brainjuice opencode [--json]         # OpenCode Go 5h/w/m meters
brainjuice agy-status [--json]       # Google One / agy 5h/w meters
brainjuice agy [--auto-model] [--force] -- ... # Wrapper around agy CLI
brainjuice sync --provider <p> --pct <0..100> --reset <dur> # Anchor quota & burn-rate
brainjuice stats                     # SQLite stats + provider status

brainjuice proxy start|stop|status [--foreground] [--port <p>]
brainjuice mcp                       # MCP server on stdio
brainjuice hook [agy-pre|agy-stop]   # Harness hooks
brainjuice hook-turn                 # Codewhale turn_end hook
```

---

## 3-Regime Benchmark (`bench/`)

`bench/` evaluates whether dynamic interoception changes agent token spend and task completion compared to blind execution or static brevity prompts across an energy curve `[100%, 75%, 50%, 30%, 15%, 5%]`:

1. **Blind**: base task prompt with no budget context.
2. **Imperative**: static `"Be brief and concise. Minimize output tokens."`.
3. **Interoceptive**: dynamic `[brainjuice] agy:google-one energy=<e>% ...` injection.

```bash
uv --directory bench run pytest
uv --directory bench run brainjuice-bench --mode dry-run --output-dir bench/results
# Live run against agy:
uv --directory bench run brainjuice-bench --mode agy --output-dir bench/results
```

---

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
