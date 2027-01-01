"""Time GET endpoints on two daemons that serve copies of the same database,
alternating between them, and check that both give the same answer.

  python3 compare.py OLD_PORT NEW_PORT DB [RUNS]

DB is either copy, opened read-only to pick ids. Prints median (min-max) ms
per endpoint and caller, the speed-up, and whether the bodies were equal.
"""

import json
import sqlite3
import statistics
import sys
import time
import urllib.error
import urllib.request

old, new, db = sys.argv[1:4]
runs = int(sys.argv[4]) if len(sys.argv) > 4 else 9
d = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
one = lambda q: d.execute(q).fetchone()[0]
# A build with a full log in either storage: rows on the old daemon, packs on the new.
big = one(
    "SELECT id FROM builds WHERE status = 'failed' AND finished_at IS NOT NULL "
    "ORDER BY (SELECT count(*) FROM build_logs l WHERE l.build_id = builds.id) DESC LIMIT 1"
)

ENDPOINTS = [
    ("owner", "/v1/credentials?apps=true"),
    ("owner", "/v1/audit-logs"),
    ("owner", "/v1/releases?limit=200"),
    ("dev", "/v1/releases?limit=200"),
    ("owner", "/v1/releases?state=complete&limit=200&offset=800"),
    ("owner", "/v1/builds"),
    ("dev", "/v1/builds"),
    ("dev", "/v1/builds?limit=200"),
    ("dev", "/v1/builds/actors"),
    ("dev", "/v1/builds?branch=main"),
    ("dev", "/v1/builds?status=failed"),
    ("dev", f"/v1/builds?created_after={int(time.time()) - 7 * 86400}"),
    ("owner", "/v1/builds?q=nothinghere"),
    ("dev", "/v1/builds?q=nothinghere"),
    ("owner", "/v1/builds?q=main"),
    ("owner", "/v1/builds?q=main&limit=200&offset=400"),
    ("owner", "/v1/builds?commit_sha=" + one("SELECT commit_sha FROM builds WHERE commit_sha IS NOT NULL LIMIT 1")),
    ("owner", "/v1/feedback/recent"),
    ("dev", "/v1/feedback/recent?days=30"),
    ("owner", f"/v1/builds/{big}/logs?limit=5000"),
    ("owner", f"/v1/builds/{big}/logs?limit=1000&after_sequence=9000"),
    ("owner", f"/v1/builds/{big}/logs?tail=100"),
    ("owner", f"/v1/builds/{big}/logs?step=test"),
    ("owner", f"/v1/builds/{big}/logs?search=compiling"),
    ("owner", f"/v1/builds/{big}/diagnosis"),
    ("owner", f"/v1/builds/{big}/failure-hint"),
]


def get(port, who, path):
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}{path}", headers={"Authorization": f"Bearer session-{who}"}
    )
    start = time.perf_counter()
    try:
        with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request, timeout=120) as answer:
            body = answer.read()
    except urllib.error.HTTPError as error:
        body = error.read()
    return (time.perf_counter() - start) * 1e3, body


def say(times):
    return f"{statistics.median(times):8.1f} ({min(times):.1f}-{max(times):.1f})"


def stable(body):
    """Bodies without the fields that differ between two daemons by design."""
    try:
        return json.dumps(json.loads(body), sort_keys=True)
    except ValueError:
        return body


print(f"{'who':6}{'endpoint':52}{'old ms':>24}{'new ms':>24}{'x':>7}  same  KB")
for who, path in ENDPOINTS:
    a, b, same, size = [], [], True, 0
    for _ in range(runs):
        ta, ya = get(old, who, path)
        tb, yb = get(new, who, path)
        a.append(ta)
        b.append(tb)
        same = same and stable(ya) == stable(yb)
        size = len(yb)
    shown = path.replace(big, "B")
    print(
        f"{who:6}{shown:52}{say(a):>24}{say(b):>24}"
        f"{statistics.median(a) / statistics.median(b):7.1f}  {'yes' if same else 'NO':4} {size / 1024:6.0f}"
    )
