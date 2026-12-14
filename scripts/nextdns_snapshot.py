#!/usr/bin/env python3
"""Read-only NextDNS snapshot for profile e5837e via dmeiser/nextdns-mcp (pinned by digest).

Usage: nextdns_snapshot.py LABEL --window closed|open [--domain D ...] [--out docs/test-matrix-2026-12.md]

The API key is read from the NEXTDNS_API_KEY environment variable by docker (passed by name,
never on the command line) and is never written to the output. The server runs with
NEXTDNS_READ_ONLY=true, and only listRewrites / getAllowlist are called.
Exit 1 if an allowlist entry is active while --window closed.
"""
import argparse, datetime, json, subprocess, sys

IMG = "ghcr.io/dmeiser/nextdns-mcp@sha256:f5cbbd75bb4f799e14b77eda0f9e2e0f0e031485de6c94a2ca7d285c13407bfb"  # v4.3.1
PROFILE = "e5837e"


def run(tools, ca_bundle=None):
    ca = ["-v", f"{ca_bundle}:/ca.crt:ro", "-e", "SSL_CERT_FILE=/ca.crt", "-e", "REQUESTS_CA_BUNDLE=/ca.crt"] if ca_bundle else []
    p = subprocess.Popen(
        ["docker", "run", "-i", "--rm", *ca, "-e", "NEXTDNS_API_KEY", "-e", f"NEXTDNS_DEFAULT_PROFILE={PROFILE}",
         "-e", "NEXTDNS_READ_ONLY=true", "-e", f"NEXTDNS_READABLE_PROFILES={PROFILE}", "-e", "NEXTDNS_WRITABLE_PROFILES=", IMG],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)

    def send(o):
        p.stdin.write(json.dumps(o) + "\n"); p.stdin.flush()

    def recv(i):
        for line in p.stdout:
            m = json.loads(line)
            if m.get("id") == i:
                return m
        raise SystemExit("MCP server closed without answering (is NEXTDNS_API_KEY set?)")

    send({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "snapshot", "version": "1"}}})
    recv(1)
    send({"jsonrpc": "2.0", "method": "notifications/initialized"})
    out = []
    for n, name in enumerate(tools, start=2):
        send({"jsonrpc": "2.0", "id": n, "method": "tools/call", "params": {
            "name": "call_tool", "arguments": {"name": name, "arguments": {"profile_id": PROFILE}}}})
        r = recv(n)
        text = r["result"]["content"][0]["text"]
        if r["result"].get("isError"):
            raise SystemExit(f"{name} failed: {text[:300]}")
        out.append(json.loads(text))
    p.stdin.close(); p.terminate()
    return out


def entries(payload):
    d = payload.get("data", payload) if isinstance(payload, dict) else payload
    return d if isinstance(d, list) else []


def main():
    a = argparse.ArgumentParser()
    a.add_argument("label")
    a.add_argument("--window", choices=["closed", "open"], required=True)
    a.add_argument("--domain", action="append", default=[])
    a.add_argument("--ca-bundle", help="host path of a CA bundle to trust inside the container (e.g. behind a TLS-inspecting proxy)")
    a.add_argument("--out", default="docs/test-matrix-2026-12.md")
    a = a.parse_args()
    domains = [d.lower() for d in (a.domain or ["neverssl.com"])]
    rewrites, allow = (entries(x) for x in run(["listRewrites", "getAllowlist"], a.ca_bundle))
    lines = [f"\n### {a.label}", "",
             f"- time (UTC): {datetime.datetime.now(datetime.timezone.utc):%Y-%m-%d %H:%M:%S}",
             f"- profile: `{PROFILE}`, window: **{a.window}**, mcp image: `{IMG}`", "",
             "Rewrites for client domains:", "", "| domain | rewrite id | content |", "|---|---|---|"]
    for d in domains:
        hit = [r for r in rewrites if str(r.get("name", "")).lower() == d]
        lines += [f"| {d} | {r.get('id')} | {r.get('content')} |" for r in hit] or [f"| {d} | – | (none) |"]
    others = [r for r in rewrites if str(r.get("name", "")).lower() not in domains]
    lines += ["", f"Other rewrites on profile (not client domains): {len(others)}", "",
              "Allowlist entries:", "", "| id | active |", "|---|---|"]
    lines += [f"| {e.get('id')} | {e.get('active', True)} |" for e in allow] or ["| (none) | – |"]
    bad = [e for e in allow if e.get("active", True)] if a.window == "closed" else []
    lines += ["", "**FAIL: active allowlist entries while window closed: " + ", ".join(str(e.get("id")) for e in bad) + "**"
              if bad else "Result: OK"]
    with open(a.out, "a", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")
    print("\n".join(lines))
    sys.exit(1 if bad else 0)


main()
