# Testovací matice paygate (stav 2026-12-12)

| Oblast | Stav | Důkaz |
|---|---|---|
| Jednotkové a integrační testy (159) | OK | `cargo test`, CI zelené (4d0d861), `clippy -D warnings` |
| Rozšíření prohlížeče (Chromium) | OK | `tests/extension.spec.js` (lokálně; CI job nově, zatím neověřen na runneru) |
| nextdns-watch (7 testů) | OK | `python3 -m unittest` |
| Lokální nasazení, `dry_run = true` | OK | uživatelská služba, `Host: neverssl.com` vrací stránku klienta, `/api/status` `open:false`, cizí slug 404, `check-nextdns` vidí profil |
| NextDNS rewrite naostro (zavření) | OK | `dry_run=false`: rewrite `neverssl.com` → gate_ip vytvořen (ověřeno GET /rewrites). Denylist naostro NEOVĚŘENO |
| Cyklus platba → otevření → vypršení → zavření proti reálnému NextDNS | OK | samotest 2026-12-14: mock Esplora (1000 sats, 1 min), zkušební doména; rewrite smazán při platbě (open:true), po vypršení znovu vytvořen (open:false); rewrite `neverssl.com` nedotčen. Skutečná BTC platba a reálný Esplora NEOVĚŘENO |
| Dosažitelnost brány | ČÁSTEČNĚ | gate_ip = Tailscale IP studijka, :80 odpovídá v tailnetu; tablet v tailnetu NEOVĚŘEN, telefon bez tailnetu bránu nedosáhne |
| HTTPS náhradní stránka (CA) | NEOVĚŘENO | handshake v paměti; skutečný bind :443 a instalace CA na tabletu neproběhly |
| Firefox rozšíření, Tasker import | NEOVĚŘENO | XML i manifest nezkoušeny v reálném Taskeru/Firefoxu |
| systemd hardening (`deploy/paygate.service`) | NEOVĚŘENO | nespuštěno na reálném systemd 247+ |
| Notifikace „zaplať N sats" | NEPOSLÁNO | záměrně, dokud nefunguje živá brána |
