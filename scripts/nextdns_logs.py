#!/usr/bin/env python3
"""Read-only NextDNS query-log checker for agents: CLI and MCP (stdio) server in one file.

Only GET /profiles/{profile}/logs is ever called. The API key comes from the NEXTDNS_API_KEY
environment variable and is never printed or written anywhere. Standard library only.

CLI:
  nextdns_logs.py summary [--hours 6] [--baseline-hours 0] [--client IP] [--json]
  nextdns_logs.py search  [--hours 6] [--domain TEXT] [--status blocked|allowed|default|error]
                          [--client IP] [--limit 200]
MCP server (registered in .mcp.json as "nextdns-logs"):
  nextdns_logs.py --mcp
"""
import argparse
import collections
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

API = "https://api.nextdns.io"
PROFILE = os.environ.get("NEXTDNS_PROFILE", "e5837e")
MAX_ENTRIES = 50_000  # hard cap per fetch so a huge window cannot run away

GAMBLING_HINTS = (
    "casino", "kasino", "poker", "bet", "tipsport", "fortuna", "sazka", "allwyn", "synottip",
    "chance.cz", "merkurx", "grandwin", "jackpot", "slot", "spin", "wintino", "westace",
    "syngamtech", "neogames", "seondnsresolve", "seondfresolver", "seondf.com",
)
PAYMENT_HINTS = (
    "gopay", "finbricks", "transak", "checkout.com", "payment-gateway", "cpspay", "segopay",
    "moonpay", "coinbase", "binance", "revolut", "paypal", "skrill", "neteller", "trustly",
)
DOH_HINTS = ("cloudflare-dns.com", "dns.google", "dns.quad9.net", "doh.", "dns.adguard", "mullvad.net")


def _key():
    k = (os.environ.get("NEXTDNS_API_KEY") or "").strip()
    if not k:
        raise RuntimeError("NEXTDNS_API_KEY is not set in the environment")
    return k


def _get(path, params):
    url = f"{API}/profiles/{PROFILE}/{path}?{urllib.parse.urlencode(params)}"
    req = urllib.request.Request(url, headers={"X-Api-Key": _key(), "User-Agent": "nextdns-logs/1"})
    for attempt in range(4):
        try:
            with urllib.request.urlopen(req, timeout=30) as r:
                return json.load(r)
        except urllib.error.HTTPError as e:
            if e.code in (429, 500, 502, 503) and attempt < 3:
                time.sleep(2 ** attempt)
                continue
            raise RuntimeError(f"NextDNS API {e.code}: {e.read()[:200].decode(errors='replace')}") from None
        except urllib.error.URLError as e:
            if attempt < 3:
                time.sleep(2 ** attempt)
                continue
            raise RuntimeError(f"NextDNS API unreachable: {e.reason}") from None


def fetch(hours=6.0, until_hours=0.0, status=None, domain=None, client=None, cap=MAX_ENTRIES):
    """Log entries from `hours` ago up to `until_hours` ago, newest first."""
    params = {"from": f"-{int(hours * 60)}m", "limit": 1000, "raw": 1}
    if until_hours:
        params["to"] = f"-{int(until_hours * 60)}m"
    if status:
        params["status"] = status
    if domain:
        params["search"] = domain
    out, cursor = [], None
    while len(out) < cap:
        if cursor:
            params["cursor"] = cursor
        page = _get("logs", params)
        data = page.get("data") or []
        out += [e for e in data if not client or e.get("clientIp") == client]
        cursor = (page.get("meta") or {}).get("pagination", {}).get("cursor")
        if not cursor or not data:
            break
    return out[:cap]


def _reasons(e):
    return ",".join(r.get("id", "") for r in e.get("reasons") or [])


def _root(e):
    return e.get("root") or e.get("domain", "")


def _has(e, hints):
    d = e.get("domain", "").lower()
    return any(h in d for h in hints)


def summarize(entries, baseline=None, top=15):
    C = collections.Counter
    if not entries:
        return {"total": 0}
    ts = [e["timestamp"] for e in entries]
    s = {
        "window_utc": [min(ts), max(ts)],
        "total": len(entries),
        "status": dict(C(e.get("status") or "default" for e in entries)),
        "reasons": dict(C(r for e in entries for r in _reasons(e).split(",") if r).most_common(top)),
        "clients": dict(C(e.get("clientIp", "?") for e in entries).most_common(top)),
        "devices": dict(C((e.get("device") or {}).get("name", "") for e in entries if e.get("device")).most_common(top)),
        "top_roots": dict(C(_root(e) for e in entries).most_common(top)),
        "top_blocked": dict(C(e["domain"] for e in entries if e.get("status") == "blocked").most_common(top)),
        "query_types": dict(C(e.get("type", "?") for e in entries)),
    }

    def events(pred, limit=60):
        agg = {}
        for e in sorted(entries, key=lambda e: e["timestamp"]):
            if not pred(e):
                continue
            k = (e["domain"], e.get("status") or "default")
            a = agg.setdefault(k, {"domain": k[0], "status": k[1], "n": 0, "first": e["timestamp"][11:19],
                                   "last": "", "clients": set(), "reasons": _reasons(e)})
            a["n"] += 1
            a["last"] = e["timestamp"][11:19]
            a["clients"].add(e.get("clientIp", "?"))
        rows = sorted(agg.values(), key=lambda a: a["first"])[:limit]
        for a in rows:
            a["clients"] = sorted(a["clients"])
        return rows

    s["allowlist_hits"] = events(lambda e: e.get("status") == "allowed")
    s["bypass_attempts"] = events(lambda e: "bypass" in _reasons(e) or _has(e, DOH_HINTS))
    s["gambling"] = events(lambda e: "gambling" in _reasons(e) or _has(e, GAMBLING_HINTS))
    s["gambling_not_blocked"] = [a for a in s["gambling"] if a["status"] != "blocked"]
    s["payments"] = events(lambda e: _has(e, PAYMENT_HINTS))
    if baseline is not None:
        seen = {_root(e) for e in baseline}
        s["new_roots_vs_baseline"] = dict(C(_root(e) for e in entries if _root(e) not in seen).most_common(60))
    return s


def compact(e):
    return (f"{e['timestamp'][:19]} {e.get('status') or '-':8} {e.get('type', ''):5} "
            f"{e.get('clientIp', '?'):40} {e['domain']}  {_reasons(e)}").rstrip()


def run_summary(hours=6.0, baseline_hours=0.0, client=None):
    ents = fetch(hours, client=client)
    base = fetch(hours + baseline_hours, until_hours=hours, client=client) if baseline_hours else None
    return summarize(ents, base)


def run_search(hours=6.0, domain=None, status=None, client=None, limit=200):
    ents = fetch(hours, status=status, domain=domain, client=client, cap=max(limit, 1))
    return [compact(e) for e in ents[:limit]]


# ---------------------------------------------------------------- MCP (JSON-RPC over stdio)

TOOLS = [
    {
        "name": "nextdns_logs_summary",
        "description": (f"Summarize NextDNS query logs of profile {PROFILE} for the last N hours: status/reason/client "
                        "counts, top domains, allowlist hits, DNS-bypass attempts, gambling domains (and which were "
                        "NOT blocked), payment/crypto domains, optionally roots new versus a baseline window. Read-only."),
        "inputSchema": {"type": "object", "properties": {
            "hours": {"type": "number", "default": 6, "description": "Look-back window in hours."},
            "baseline_hours": {"type": "number", "default": 0,
                               "description": "If >0, also fetch this many hours before the window and list new root domains."},
            "client_ip": {"type": "string", "description": "Only this client IP."}}},
    },
    {
        "name": "nextdns_logs_search",
        "description": (f"List raw NextDNS log lines of profile {PROFILE} (newest first), filtered by domain substring, "
                        "status and/or client IP. Read-only."),
        "inputSchema": {"type": "object", "properties": {
            "hours": {"type": "number", "default": 6},
            "domain": {"type": "string", "description": "Domain substring (NextDNS search)."},
            "status": {"type": "string", "enum": ["default", "blocked", "allowed", "error"]},
            "client_ip": {"type": "string"},
            "limit": {"type": "integer", "default": 200, "maximum": 2000}}},
    },
]


def _call(name, a):
    if name == "nextdns_logs_summary":
        return json.dumps(run_summary(float(a.get("hours", 6)), float(a.get("baseline_hours", 0)), a.get("client_ip")),
                          indent=1, ensure_ascii=False)
    if name == "nextdns_logs_search":
        lines = run_search(float(a.get("hours", 6)), a.get("domain"), a.get("status"), a.get("client_ip"),
                           min(int(a.get("limit", 200)), 2000))
        return "\n".join(lines) or "(no matching entries)"
    raise ValueError(f"unknown tool {name}")


def mcp_loop():
    def send(o):
        sys.stdout.write(json.dumps(o) + "\n")
        sys.stdout.flush()

    for line in sys.stdin:
        if not line.strip():
            continue
        try:
            m = json.loads(line)
        except json.JSONDecodeError:
            continue
        mid, method = m.get("id"), m.get("method")
        if mid is None:
            continue  # notification
        if method == "initialize":
            ver = (m.get("params") or {}).get("protocolVersion", "2025-03-26")
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "protocolVersion": ver, "capabilities": {"tools": {}},
                "serverInfo": {"name": "nextdns-logs", "version": "1.0.0"}}})
        elif method == "ping":
            send({"jsonrpc": "2.0", "id": mid, "result": {}})
        elif method == "tools/list":
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS}})
        elif method == "tools/call":
            p = m.get("params") or {}
            try:
                text, err = _call(p.get("name"), p.get("arguments") or {}), False
            except Exception as e:  # report to the agent instead of crashing the server
                text, err = f"error: {e}", True
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": text}], "isError": err}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": f"method not found: {method}"}})


def main():
    if "--mcp" in sys.argv[1:]:
        return mcp_loop()
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("summary")
    s.add_argument("--hours", type=float, default=6)
    s.add_argument("--baseline-hours", type=float, default=0)
    s.add_argument("--client")
    s.add_argument("--json", action="store_true", help="full JSON instead of the short text report")
    q = sub.add_parser("search")
    q.add_argument("--hours", type=float, default=6)
    q.add_argument("--domain")
    q.add_argument("--status", choices=["default", "blocked", "allowed", "error"])
    q.add_argument("--client")
    q.add_argument("--limit", type=int, default=200)
    a = ap.parse_args()
    try:
        if a.cmd == "search":
            print("\n".join(run_search(a.hours, a.domain, a.status, a.client, a.limit)) or "(no matching entries)")
            return
        r = run_summary(a.hours, a.baseline_hours, a.client)
    except RuntimeError as e:
        sys.exit(f"error: {e}")
    if a.json or not r.get("total"):
        print(json.dumps(r, indent=1, ensure_ascii=False))
        return
    print(f"window {r['window_utc'][0]} .. {r['window_utc'][1]}  total {r['total']}  status {r['status']}")
    for k in ("reasons", "clients", "devices", "top_blocked"):
        if r[k]:
            print(f"\n{k}:")
            for x, n in r[k].items():
                print(f"  {n:6} {x}")
    for k in ("allowlist_hits", "bypass_attempts", "gambling_not_blocked", "payments"):
        print(f"\n{k}: {len(r[k])}")
        for e in r[k]:
            print(f"  {e['first']}-{e['last']} {e['n']:4} {e['status']:8} {e['domain']}  {','.join(c[-12:] for c in e['clients'])}")
    if "new_roots_vs_baseline" in r:
        print("\nnew_roots_vs_baseline:")
        for x, n in r["new_roots_vs_baseline"].items():
            print(f"  {n:5} {x}")


if __name__ == "__main__":
    main()
