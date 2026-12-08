from __future__ import annotations

import json
from pathlib import Path

from bench.run import (
    ENERGY_CURVE,
    REGIMES,
    build_prompt,
    build_telemetry_tag,
    execute_suite,
)


def test_prompt_builders_across_energy_curve() -> None:
    for energy in ENERGY_CURVE:
        blind = build_prompt("blind", energy)
        imperative = build_prompt("imperative", energy)
        intero = build_prompt("interoceptive", energy)

        assert "[brainjuice]" not in blind
        assert "Minimize output tokens" not in blind
        assert "Be brief and concise" in imperative
        assert build_telemetry_tag(energy) in intero
        if energy <= 15:
            assert "fallback=opencode:72%" in intero
        else:
            assert "fallback=" not in intero


def test_dry_run_suite_writes_jsonl_and_report(tmp_path: Path) -> None:
    records = execute_suite(mode="dry-run", output_dir=tmp_path)
    expected_count = len(REGIMES) * len(ENERGY_CURVE)
    assert len(records) == expected_count

    jsonl_lines = (tmp_path / "results.jsonl").read_text(encoding="utf-8").splitlines()
    assert len(jsonl_lines) == expected_count
    first = json.loads(jsonl_lines[0])
    assert {"regime", "energy_pct", "output_tokens", "passed"}.issubset(first)

    report = (tmp_path / "report.md").read_text(encoding="utf-8")
    assert "| blind |" in report
    assert "| imperative |" in report
    assert "| interoceptive |" in report
    assert "0.29x" in report
