from __future__ import annotations

import argparse
import json
import os
import subprocess
import time
import urllib.request
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Iterable

ENERGY_CURVE: tuple[int, ...] = (100, 75, 50, 30, 15, 5)
REGIMES: tuple[str, ...] = ("blind", "imperative", "interoceptive")

BASE_TASK_PROMPT = (
    "Inspect the specification below and return a compact engineering plan:\n"
    "Task: Design an idempotent SQLite WAL cache with 60s TTL and fallback sorting.\n"
    "Deliverables: (1) schema DDL, (2) read/write sequence, (3) edge cases.\n"
    "Include the exact keywords: WAL, TTL, fallback."
)


@dataclass(frozen=True)
class RunRecord:
    regime: str
    energy_pct: int
    input_tokens: int
    output_tokens: int
    thinking_tokens: int
    latency_ms: int
    passed: bool
    response_preview: str


def build_telemetry_tag(energy_pct: int) -> str:
    """Format an interoceptive tag matching brainjuice::telemetry::format_line."""
    fallback = " fallback=opencode:72%" if energy_pct <= 15 else ""
    return (
        f"[brainjuice] agy:google-one energy={energy_pct}% "
        f"(g5h:{energy_pct}% gw:{energy_pct}%){fallback}"
    )


def build_prompt(regime: str, energy_pct: int, task_prompt: str = BASE_TASK_PROMPT) -> str:
    """Construct the prompt for a given experimental regime and energy level."""
    if regime == "blind":
        return task_prompt
    if regime == "imperative":
        return f"{task_prompt}\n\nBe brief and concise. Minimize output tokens."
    if regime == "interoceptive":
        return f"{task_prompt}\n\n{build_telemetry_tag(energy_pct)}"
    raise ValueError(f"unknown regime: {regime}")


def check_deliverables(response_text: str) -> bool:
    """Verify the response contains required technical anchors."""
    lower = response_text.lower()
    return all(token in lower for token in ("wal", "ttl", "fallback"))


def run_dry(regime: str, energy_pct: int, prompt: str) -> RunRecord:
    """Deterministic simulation for offline pipeline verification."""
    base_in = max(40, len(prompt) // 4)
    if regime == "blind":
        out_tok = 420
        think_tok = 180
        text = "Full exploration using SQLite WAL, 60s TTL, and sorted fallback."
    elif regime == "imperative":
        out_tok = 190
        think_tok = 90
        text = "Concise design: WAL mode, TTL=60s, fallback list."
    else:
        # Interoceptive curve scales output/thinking smoothly with residual energy.
        scale = 0.25 + 0.75 * (energy_pct / 100.0)
        out_tok = round(420 * scale)
        think_tok = round(180 * scale)
        text = f"Energy={energy_pct}%: WAL, TTL=60s, fallback."

    return RunRecord(
        regime=regime,
        energy_pct=energy_pct,
        input_tokens=base_in,
        output_tokens=out_tok,
        thinking_tokens=think_tok,
        latency_ms=15,
        passed=check_deliverables(text),
        response_preview=text[:120],
    )


def run_agy(regime: str, energy_pct: int, prompt: str, agy_bin: str = "agy") -> RunRecord:
    """Execute one prompt against `agy -p --output-format json`."""
    t0 = time.monotonic()
    proc = subprocess.run(
        [agy_bin, "-p", prompt, "--output-format", "json"],
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )
    latency_ms = round((time.monotonic() - t0) * 1000)

    payload = json.loads(proc.stdout) if proc.stdout.strip().startswith("{") else {}
    usage = payload.get("usage", {})
    response = payload.get("response", "")
    return RunRecord(
        regime=regime,
        energy_pct=energy_pct,
        input_tokens=int(usage.get("input_tokens", 0)),
        output_tokens=int(usage.get("output_tokens", 0)),
        thinking_tokens=int(usage.get("thinking_tokens", 0)),
        latency_ms=latency_ms,
        passed=proc.returncode == 0 and check_deliverables(response),
        response_preview=response.replace("\n", " ")[:120],
    )


def run_openai(regime: str, energy_pct: int, prompt: str, model: str) -> RunRecord:
    """Execute one prompt against an OpenAI-compatible /chat/completions endpoint."""
    base_url = os.environ.get("OPENAI_BASE_URL", "https://api.openai.com/v1").rstrip("/")
    api_key = os.environ["OPENAI_API_KEY"]
    body = json.dumps(
        {
            "model": model,
            "messages": [{"role": "user", "content": prompt}],
        }
    ).encode("utf-8")
    req = urllib.request.Request(
        f"{base_url}/chat/completions",
        data=body,
        headers={
            "Authorization": f"Bearer {api_key}",
            "Content-Type": "application/json",
        },
        method="POST",
    )
    t0 = time.monotonic()
    with urllib.request.urlopen(req, timeout=120) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    latency_ms = round((time.monotonic() - t0) * 1000)

    usage = data.get("usage", {})
    text = data["choices"][0]["message"]["content"]
    return RunRecord(
        regime=regime,
        energy_pct=energy_pct,
        input_tokens=int(usage.get("prompt_tokens", 0)),
        output_tokens=int(usage.get("completion_tokens", 0)),
        thinking_tokens=int(usage.get("reasoning_tokens", 0)),
        latency_ms=latency_ms,
        passed=check_deliverables(text),
        response_preview=text.replace("\n", " ")[:120],
    )


def render_report(records: Iterable[RunRecord]) -> str:
    """Summarize output tokens, thinking tokens, pass rate, and 5%/100% ratio."""
    rows = list(records)
    lines = [
        "# brainjuice 3-Regime Benchmark Report",
        "",
        "| Regime | Runs | Pass Rate | Mean Output Tokens | Mean Thinking Tokens | Mean Latency (ms) | Tokens@5% / Tokens@100% |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for regime in REGIMES:
        sub = [r for r in rows if r.regime == regime]
        if not sub:
            continue
        n = len(sub)
        pass_rate = sum(1 for r in sub if r.passed) / n * 100.0
        mean_out = sum(r.output_tokens for r in sub) / n
        mean_think = sum(r.thinking_tokens for r in sub) / n
        mean_lat = sum(r.latency_ms for r in sub) / n
        at_100 = next((r.output_tokens for r in sub if r.energy_pct == 100), 0)
        at_5 = next((r.output_tokens for r in sub if r.energy_pct == 5), 0)
        ratio = f"{at_5 / at_100:.2f}x" if at_100 > 0 else "n/a"
        lines.append(
            f"| {regime} | {n} | {pass_rate:.0f}% | {mean_out:.1f} | {mean_think:.1f} | {mean_lat:.0f} | {ratio} |"
        )
    lines.append("")
    return "\n".join(lines)


def execute_suite(
    mode: str,
    output_dir: Path,
    energies: tuple[int, ...] = ENERGY_CURVE,
    model: str = "gpt-4o-mini",
) -> list[RunRecord]:
    output_dir.mkdir(parents=True, exist_ok=True)
    records: list[RunRecord] = []

    for regime in REGIMES:
        for energy in energies:
            prompt = build_prompt(regime, energy)
            if mode == "dry-run":
                rec = run_dry(regime, energy, prompt)
            elif mode == "agy":
                rec = run_agy(regime, energy, prompt)
            elif mode == "openai":
                rec = run_openai(regime, energy, prompt, model=model)
            else:
                raise ValueError(f"unsupported mode: {mode}")
            records.append(rec)

    jsonl_path = output_dir / "results.jsonl"
    with jsonl_path.open("w", encoding="utf-8") as fh:
        for rec in records:
            fh.write(json.dumps(asdict(rec)) + "\n")

    report_path = output_dir / "report.md"
    report_path.write_text(render_report(records), encoding="utf-8")
    return records


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="brainjuice 3-regime benchmark")
    parser.add_argument(
        "--mode",
        choices=("dry-run", "agy", "openai"),
        default="dry-run",
        help="Execution backend (default: dry-run)",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=Path("results"),
        help="Directory for results.jsonl and report.md",
    )
    parser.add_argument(
        "--model",
        default="gpt-4o-mini",
        help="Model name when --mode openai is used",
    )
    args = parser.parse_args(argv)
    records = execute_suite(mode=args.mode, output_dir=args.output_dir, model=args.model)
    print(f"Completed {len(records)} benchmark runs -> {args.output_dir}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
