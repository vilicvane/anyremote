"""Summarize source-clock phase, separately from driver callback arrival time."""
import argparse
import cmath
import json
import math
import statistics
from pathlib import Path


def percentile(values, p):
    values = sorted(values)
    return values[round((len(values) - 1) * p)] if values else None


def phase(values, origin, period):
    fractions = [((v - origin) % period) / period for v in values]
    if not fractions:
        return None
    center = sum(cmath.exp(2j * math.pi * f) for f in fractions) / len(fractions)
    mean = (cmath.phase(center) / (2 * math.pi)) % 1
    residuals = [abs((f - mean + 0.5) % 1 - 0.5) * period for f in fractions]
    return {
        "phase_ticks": mean * period,
        "concentration": abs(center),
        "p95_deviation_ticks": percentile(residuals, 0.95),
    }


def summarize(path):
    data = json.loads(path.read_text(encoding="utf-8-sig"))
    h = data["header"]
    assert h["version"] == 1 and h["frequency"] > 0
    assert h["count"] == len(data["driver"]) and h["dropped"] == 0
    assert h["display_rate"] == h["rate"], "This comparison requires equal display/gate rates"
    assert not any(r["wait_error"] for r in data["driver"]), "Driver gate wait failed"
    frequency = h["frequency"]
    period = frequency / h["rate"]
    milliseconds = 1000 / frequency
    start = h["start"]

    def in_stage(time, stage):
        elapsed_ms = (time - start) * milliseconds
        # Exclude transition transients at both ends of each stage.
        return stage * h["stage_ms"] + 250 <= elapsed_ms < (stage + 1) * h["stage_ms"] - 250

    stages = []
    for stage in range(6):
        driver = [r for r in data["driver"] if in_stage(r["acquired"], stage)]
        compositor = [r for r in data["composition"] if in_stage(r["observed"], stage)]
        assert len(driver) >= 10 and len(compositor) >= 10, "Insufficient steady samples"
        row = {"stage": stage, "driver_samples": len(driver), "compositor_samples": len(compositor)}
        for key, samples in [
            ("os_present", [r["os_present"] for r in driver]),
            ("dwm_vblank", [r["vblank"] for r in compositor]),
            ("dwm_compose", [r["compose"] for r in compositor]),
            ("acquired", [r["acquired"] for r in driver]),
            ("finished", [r["finished"] for r in driver]),
        ]:
            assert all(samples), f"Missing {key} timestamps"
            p = phase(samples, start, period)
            row[key] = {
                "phase_ms": p["phase_ticks"] * milliseconds,
                "concentration": p["concentration"],
                "p95_phase_deviation_ms": p["p95_deviation_ticks"] * milliseconds,
                "median_interval_ms": statistics.median(b-a for a, b in zip(samples, samples[1:])) * milliseconds,
            }
        actual = "finished" if h["mode"] == 1 else "acquired"
        gate_error = [(r[actual] - r["gate_target"]) * milliseconds for r in driver if r["gate_target"]]
        row["gate_lateness_median_ms"] = percentile(gate_error, 0.5)
        row["gate_lateness_p95_ms"] = percentile(gate_error, 0.95)
        row["acquired_minus_os_present_median_ms"] = statistics.median((r["acquired"] - r["os_present"]) * milliseconds for r in driver)
        row["reported_dwm_period_ms"] = statistics.median(r["refresh_period"] for r in compositor) * milliseconds
        stages.append(row)
    return {"source": str(path), "header": h, "stages": stages}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("traces", type=Path, nargs="+")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    results = [summarize(p) for p in args.traces]
    args.out.write_text(json.dumps(results, indent=2), encoding="utf-8")
    for result in results:
        print(result["source"])
        for r in result["stages"]:
            print(f"stage {r['stage']}: OS phase {r['os_present']['phase_ms']:.3f} ms; "
                  f"DWM phase {r['dwm_vblank']['phase_ms']:.3f} ms; "
                  f"acquire {r['acquired']['phase_ms']:.3f} ms; "
                  f"finish {r['finished']['phase_ms']:.3f} ms; "
                  f"gate lateness {r['gate_lateness_median_ms']}")
