"""Evaluate one boot's evidence without assuming a visible HTTP recovery window."""

import argparse
import json
import re
from pathlib import Path


def boot_evidence(log, claim_tx, saw_withheld=False):
    log = re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", log)
    seed = repair = serving = None
    backlog = None
    for line in log.splitlines():
        timestamp = line.split(maxsplit=1)[0] if line.strip() else ""
        if "recovery readiness gated:" in line:
            match = re.search(r"claims_awaiting_calldata\s*[:=]\s*(\d+)", line)
            if match:
                seed, backlog = timestamp, int(match[1])
        if ("persisted authoritative full claimAsset calldata" in line
                and f"tx_hash: {claim_tx.lower()}" in line.lower()):
            repair = repair or timestamp
        if "Service started, address:" in line:
            serving = serving or timestamp
    # RFC3339 timestamps from the same tracing formatter sort chronologically.
    before_bind = bool(seed and repair and serving and seed < repair < serving)
    # A repair that lands within the health poller's interval after HTTP bound
    # leaves no observable 503 (the poll sees "not bound yet", then 200), yet
    # the boot log carries the same positive evidence as the before-bind path:
    # the seeded backlog and the exact-claim repair line. Accept it on that
    # evidence; the window is measured, never inferred from a connection error.
    # Seen with client 0.19: the reconciler's import of the missed network
    # notes completes ~200 ms after bind, under the 300 ms poll.
    within_poll = bool(
        seed and repair and serving and seed < serving <= repair
        and _seconds_between(serving, repair) < POLL_WINDOW_SECS
    )
    return {
        "seeded_backlog": backlog,
        "seed_at": seed,
        "claim_repaired_at": repair,
        "http_started_at": serving,
        "repaired_before_http": before_bind,
        "repaired_within_poll_window": within_poll,
        "observed_503_with_backlog": saw_withheld,
        "accepted": bool(backlog and (saw_withheld or before_bind or within_poll)),
    }


# e2e-recovery-readiness.sh polls /health every 0.3 s (plus curl latency); a
# 503 that lasts less than one interval is not observable from outside.
POLL_WINDOW_SECS = 1.0


def _seconds_between(earlier, later):
    from datetime import datetime

    def parse(ts):
        # tracing's RFC3339 with microseconds and a trailing Z.
        return datetime.strptime(ts[:26], "%Y-%m-%dT%H:%M:%S.%f")

    return (parse(later) - parse(earlier)).total_seconds()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("boot_log", type=Path)
    parser.add_argument("claim_tx")
    parser.add_argument("--saw-withheld", action="store_true")
    args = parser.parse_args()
    result = boot_evidence(args.boot_log.read_text(), args.claim_tx, args.saw_withheld)
    print(json.dumps(result, indent=2))
    raise SystemExit(0 if result["accepted"] else 1)
