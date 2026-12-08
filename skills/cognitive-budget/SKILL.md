---
name: cognitive-budget
description: Use when starting long or expensive work, choosing a provider or model, or hitting rate limits — check the brainjuice MCP tools and act on remaining energy.
---

# Cognitive budget

Check remaining energy before committing to long work, and re-check between phases.

## Tools

Prefer the `brainjuice` MCP server:

- `budget_status` — ZenMux, OpenCode Go, and Google One (`agy`) in one call.
- `zenmux_status` — plan, 5h/7d/monthly quotas, PAYG balance, 7-day usage.
- `opencode_status` — rolling 5h, weekly and monthly meters.
- `agy_status` — Google One / `antigravity-cli` (`agy`) 5h and weekly meters for Gemini and third-party model groups (with EWMA local estimate fallback).

If the MCP tools are not available, use the CLI instead: `brainjuice stats`, `brainjuice zenmux`, `brainjuice opencode`, `brainjuice agy-status`.

## Workflow

1. Before a multi-file change, a long test loop, or an expensive refactor, call
   `budget_status`.
2. Read the tightest meter per provider:
   - ZenMux: `quota_5_hour`, `quota_7_day`, `month_cycle`; a negative
     `balance.total_credits` means the PAYG balance is exhausted.
   - OpenCode Go: `rolling` (5h), `weekly`, `monthly`.
   - Google One (`agy`): `binding_remaining_pct` and `windows` (`g5h`, `gw`, `3p5h`, `3pw`).
3. Treat `status: "rate-limited"` / `"rate_limited"` or `remaining_pct: 0` as unavailable.
4. Prefer the provider with the highest remaining energy that can cover the task.
5. If everything is exhausted, or the headroom is smaller than the expected
   task, say so with the actual numbers and ask the user before starting.
6. Re-check between long phases, and quote the numbers in status updates.

## Acting on limits

- Do not retry a rate-limited provider in a loop. Report its reset time.
- If the reset is imminent, wait or switch provider; tell the user which
  provider or model you switched to, and why.
- OpenCode Go resets: 5-hour window starts on first use, weekly on Monday
  00:00 UTC, monthly with the paid period.
- ZenMux 5-hour, 7-day and plan-period quotas reset independently.
- Google One (`agy`) tracks 5-hour demand smoothing and weekly individual tier limits separately for Gemini and third-party models.

## Safety

- The tools are read-only; never print or copy API key values.
- Data comes from the provider APIs or local EWMA calibration (`~` prefix) and can lag real time.
