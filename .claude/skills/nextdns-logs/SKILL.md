---
name: nextdns-logs
description: Check the NextDNS query logs of the paygate profile (default e5837e) for the last N hours - gambling domains that got through, allowlist (paygate window) hits, DNS-bypass attempts, payment/crypto sites, new domains. Use when asked to check, review or search DNS / NextDNS logs. Read-only.
argument-hint: "[hours] [domain or client filter]"
---

# NextDNS logs

Read-only. Only `GET /profiles/{profile}/logs` is called; the key comes from `NEXTDNS_API_KEY`
in the environment and must never be printed, logged or committed.

Arguments: `$ARGUMENTS` (first number = hours, default 6; any other word = domain filter, an IP = client filter).

1. Prefer the MCP tools if they are loaded (server `nextdns-logs` from `.mcp.json`):
   - `nextdns_logs_summary` `{hours, baseline_hours, client_ip}` – start here; use `baseline_hours: 24` to see new domains.
   - `nextdns_logs_search` `{hours, domain, status, client_ip, limit}` – drill into one domain / client / status.
2. Otherwise run the same thing from the shell (same output, about 1 s per few thousand entries):
   ```bash
   python3 -I scripts/nextdns_logs.py summary --hours 6 --baseline-hours 24
   python3 -I scripts/nextdns_logs.py search --hours 6 --domain tipsport
   python3 -I scripts/nextdns_logs.py search --hours 6 --status allowed
   ```
3. If `NEXTDNS_API_KEY` is missing, say so; do not ask for the key in chat.

Report, newest risk first:
- `gambling_not_blocked` – gambling domains that resolved (status default = filter gap; allowed = allowlist).
- `allowlist_hits` – should only appear while a paid paygate window is open; compare with the ledger.
- `bypass_attempts` – DoH/DNS resolver lookups, especially any that were not blocked.
- `payments` next to gambling activity (deposit flows), and odd `new_roots_vs_baseline`.
- Short note on everything else (ad/tracker blocks are normal noise).

Keep client IPs, but do not paste whole raw logs back to the user or into any file that gets committed:
this repository is public.
