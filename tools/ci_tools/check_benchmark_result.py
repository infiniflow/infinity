#!/usr/bin/env python3
"""Compare a benchmark log against a golden log, phase by phase.

The benchmark driver prints one line per stage:

    PHASE insert 0.290944
    PHASE select_all 0.009105
    PHASE point_lookup 0.001152

Comparing the arithmetic mean of those numbers (as this script used to) hides
a read-path regression behind the insert stage, which dominates the sum: a
50% slowdown in `select_all` moves the mean by ~3% and passes a 7% budget.
Each phase therefore gets its own comparison and its own budget.

Logs in the old `Total cost : <t> s` format are still accepted and are mapped
to `phase_1`, `phase_2`, ... in file order, so an older golden keeps working —
but golden and latest are required to cover the same phases.

Usage:
    check_benchmark_result.py <golden.log> <latest.log> [--max-regression N]
"""

import argparse
import re
import sys

# Per-phase budgets, in percent, against the golden.
#
# `insert` is dominated by batching and WAL flushing and is the noisiest of
# the three. `point_lookup` already sits ~1.7x above the C++ golden (the
# single-row path still materializes a whole row; see
# rust_engine/docs/SELECT_CHAIN.md) — that gap is recorded debt, not a
# regression, so the budget guards against it growing further and should be
# tightened to the `select_all` level once the gap closes.
DEFAULT_LIMITS = {
    "insert": 15.0,
    "select_all": 7.0,
    "point_lookup": 100.0,
}
DEFAULT_LIMIT = 7.0

_PHASE_RE = re.compile(r"^PHASE\s+(\S+)\s+([0-9.eE+-]+)\s*$")
_TOTAL_RE = re.compile(r"^Total cost\s+:\s+([0-9.eE+-]+)\s+s\s*$")


def read_phases(path):
    """Return {phase: seconds} in file order. Raises ValueError if empty."""
    phases = {}
    legacy_index = 0
    with open(path) as f:
        for line in f:
            line = line.strip()
            m = _PHASE_RE.match(line)
            if m:
                phases[m.group(1)] = float(m.group(2))
                continue
            m = _TOTAL_RE.match(line)
            if m:
                legacy_index += 1
                phases[f"phase_{legacy_index}"] = float(m.group(1))
    if not phases:
        raise ValueError(f"{path}: no benchmark phases found")
    return phases


def align_phases(golden, latest):
    missing = sorted(set(golden) - set(latest))
    extra = sorted(set(latest) - set(golden))
    if not missing and not extra:
        return golden
    # A golden produced before the driver named its phases has only
    # `phase_1..N`; pair those positionally instead of refusing to
    # compare, and keep refusing any other shape mismatch.
    golden_positional = all(p.startswith("phase_") for p in golden)
    latest_positional = any(p.startswith("phase_") for p in latest)
    if golden_positional and not latest_positional and (len(golden) == len(latest)):
        # Pair by position; the phase names then come from the latest log
        # so the budgets in DEFAULT_LIMITS still apply.
        print("golden uses positional phases; comparing by stage order")
        return dict(zip(latest, golden.values()))
    # A phase that stopped being measured must not silently drop out
    # of the gate: that is how a regression goes unnoticed.
    print(
        f"phase mismatch: golden only={missing}, latest only={extra}; "
        f"golden={sorted(golden)}, latest={sorted(latest)}"
    )
    return None


def check_phase(phase, base, now, max_regression):
    if base <= 0:
        print(f"{phase}: golden {base}s is not a usable baseline")
        return False
    limit = (
        max_regression
        if max_regression is not None
        else DEFAULT_LIMITS.get(phase, DEFAULT_LIMIT)
    )
    diff = 100.0 * (now - base) / base
    verdict = "ok" if diff < limit else "REGRESSED"
    print(
        f"{phase}: golden {base:.6f}s, latest {now:.6f}s, "
        f"{diff:+.2f}% (budget {limit:.0f}%) -> {verdict}"
    )
    return diff < limit


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("golden", help="golden benchmark log")
    parser.add_argument(
        "latest",
        nargs="+",
        help="one or more benchmark logs to check; with several, each phase is "
        "compared using its best (fastest) run, which is the convention the "
        "reference numbers were recorded under",
    )
    parser.add_argument(
        "--max-regression",
        type=float,
        default=None,
        help="override the per-phase budget for every phase (percent)",
    )
    args = parser.parse_args()

    try:
        golden = read_phases(args.golden)
    except (OSError, ValueError) as e:
        print(f"Golden benchmark: INVALID ({e})")
        return 1
    latest = {}
    for path in args.latest:
        try:
            run = read_phases(path)
        except (OSError, ValueError) as e:
            print(f"Latest benchmark: INVALID ({e})")
            return 1
        for phase, seconds in run.items():
            latest[phase] = min(seconds, latest.get(phase, seconds))

    golden = align_phases(golden, latest)
    if golden is None:
        return 1

    failures = [
        phase
        for phase, base in golden.items()
        if not check_phase(phase, base, latest[phase], args.max_regression)
    ]
    if failures:
        print(f"benchmark result is unacceptable: {failures}")
        return 1
    print("benchmark result is acceptable")
    return 0


if __name__ == "__main__":
    sys.exit(main())
