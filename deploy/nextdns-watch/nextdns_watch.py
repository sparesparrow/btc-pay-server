#!/usr/bin/env python3
"""Read-only digest of NextDNS logs, run every 11 minutes by a systemd timer.

Snapshots stay on this machine (mode 600). Notifications carry counts only,
never domain names.
"""
import collections
import datetime as dt
import json
import os
import re
import subprocess
import sys
import urllib.parse
import urllib.request
from pathlib import Path

API = "https://api.nextdns.io/profiles/{}/logs"
OVERLAP = dt.timedelta(seconds=60)   # late-arriving entries
MAX_PAGES = 50
THREAT = re.compile(r"^(security|threat)|threat|malware|phishing|newly|cryptojacking|typosquat|dga|rebinding")
UNKNOWN = "__UNIDENTIFIED__"


def _time(s):
    return dt.datetime.fromisoformat(s.replace("Z", "+00:00"))


def _iso(t):
    return t.astimezone(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def _key(row):
    return "|".join([row.get("timestamp", ""), row.get("domain", ""), row.get("type", ""),
                     (row.get("device") or {}).get("id", "")])


def _write(path, text):
    tmp = path.with_suffix(".tmp")
    with os.fdopen(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w", encoding="utf-8") as f:
        f.write(text)
    os.replace(tmp, path)


def _top(rows, limit=10):
    return collections.Counter(r.get("root") or r.get("domain") for r in rows).most_common(limit)


def run_once(fetch, state_dir, known=None, spike=200):
    state_dir = Path(state_dir)
    state_dir.mkdir(parents=True, exist_ok=True)
    state_file = state_dir / "state.json"
    state = json.loads(state_file.read_text()) if state_file.exists() else {}
    last = _time(state["last"]) if state.get("last") else None
    seen = set(state.get("seen", []))

    params = {"from": _iso(last - OVERLAP) if last else "-11m", "sort": "asc", "limit": "1000"}
    rows, cursor = [], None
    for _ in range(MAX_PAGES):
        page = fetch(dict(params, cursor=cursor) if cursor else params)
        if "errors" in page or "data" not in page:
            raise RuntimeError("NextDNS API error: {}".format(
                [x.get("code") for x in page.get("errors", [])] or "no data"))
        rows += page["data"]
        cursor = (page.get("meta", {}).get("pagination") or {}).get("cursor")
        if not cursor:
            break
    new = [r for r in rows if _key(r) not in seen]

    devices = collections.defaultdict(list)
    for r in new:
        devices[(r.get("device") or {}).get("name") or (r.get("device") or {}).get("id") or UNKNOWN].append(r)
    blocked = [r for r in new if r.get("status") == "blocked"]
    threats = [r for r in blocked if any(THREAT.search(x.get("id", "")) for x in r.get("reasons") or [])]
    errors = [r for r in new if r.get("status") == "error"]
    unknown = sorted(d for d in devices if known and d not in known)

    summary = {
        "from": params["from"],
        "until": _iso(max((_time(r["timestamp"]) for r in new), default=last or dt.datetime.now(dt.timezone.utc))),
        "total": len(new),
        "status": dict(collections.Counter(r.get("status") for r in new)),
        "devices": {name: {"queries": len(rs),
                           "top": _top([r for r in rs if r.get("status") != "blocked"]),
                           "top_blocked": _top([r for r in rs if r.get("status") == "blocked"])}
                    for name, rs in devices.items()},
        "threats": [{"timestamp": r["timestamp"], "domain": r.get("domain"),
                     "reasons": [x.get("id") for x in r.get("reasons", [])]} for r in threats],
        "errors": len(errors),
        "unknown_devices": unknown,
        "blocked_spike": len(blocked) >= spike,
        "truncated": bool(cursor),
    }

    stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%S")
    _write(state_dir / "last.json", json.dumps(summary, ensure_ascii=False, indent=2))
    if new:
        _write(state_dir / f"snapshot-{stamp}.json", json.dumps(summary, ensure_ascii=False))
        newest = max([_time(r["timestamp"]) for r in rows] + ([last] if last else []))
        keep = [_key(r) for r in rows if _time(r["timestamp"]) >= newest - OVERLAP]
        _write(state_file, json.dumps({"last": _iso(newest), "seen": keep}))
    for old in sorted(state_dir.glob("snapshot-*.json"))[:-1000]:
        old.unlink()
    return summary


def alert_message(s):
    parts = []
    if s["threats"]:
        parts.append(f"hrozby: {len(s['threats'])}")
    if s["errors"]:
        parts.append(f"chyby DNS: {s['errors']}")
    if s["unknown_devices"]:
        parts.append(f"neznámá zařízení: {len(s['unknown_devices'])}")
    if s["blocked_spike"]:
        parts.append(f"nárůst blokací: {s['status'].get('blocked', 0)}")
    return "NextDNS " + ", ".join(parts) if parts else None


def api_fetch(profile, key):
    def fetch(params):
        req = urllib.request.Request(API.format(profile) + "?" + urllib.parse.urlencode(params),
                                     headers={"X-Api-Key": key, "User-Agent": "nextdns-watch"})
        with urllib.request.urlopen(req, timeout=30) as res:
            return json.load(res)
    return fetch


def main():
    key = os.environ.get("NEXTDNS_API_KEY")
    if not key:
        sys.exit("NEXTDNS_API_KEY is not set")
    state_dir = os.environ.get("NEXTDNS_WATCH_DIR", str(Path.home() / ".local/state/nextdns-watch"))
    known = {x.strip() for x in os.environ.get("NEXTDNS_KNOWN_DEVICES", "").split(",") if x.strip()}
    s = run_once(api_fetch(os.environ.get("NEXTDNS_PROFILE", "e5837e"), key), state_dir, known or None)
    print(f"queries={s['total']} status={s['status']} devices={len(s['devices'])}")
    msg = alert_message(s)
    if msg:
        print("ALERT:", msg)
        cmd = os.environ.get("NEXTDNS_NOTIFY_CMD")  # gets the message as its only argument
        if cmd:
            subprocess.run([cmd, msg], check=False, timeout=30)


if __name__ == "__main__":
    main()
