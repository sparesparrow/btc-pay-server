# Testovací matice paygate (stav 2026-12-12)

| Oblast | Stav | Důkaz |
|---|---|---|
| Jednotkové a integrační testy (159) | OK | `cargo test`, CI zelené (4d0d861), `clippy -D warnings` |
| Rozšíření prohlížeče (Chromium) | OK | `tests/extension.spec.js` (lokálně; CI job nově, zatím neověřen na runneru) |
| nextdns-watch (7 testů) | OK | `python3 -m unittest` |
| Lokální nasazení, `dry_run = true` | OK | uživatelská služba, `Host: neverssl.com` vrací stránku klienta, `/api/status` `open:false`, cizí slug 404, `check-nextdns` vidí profil |
| NextDNS rewrite/denylist naostro | NEOVĚŘENO | `dry_run`; tvary odpovědí POST/DELETE rewrites a denylist jen z wiremocku |
| Platba na skutečnou adresu → minuty → otevření | NEOVĚŘENO | jen simulace (Esplora mock); čeká na testovací platbu uživatele |
| Dosažitelnost brány z internetu | NEVYŘEŠENO | studijko je za hotspotem; potřebuje VPS/relay s veřejnou IP |
| HTTPS náhradní stránka (CA) | NEOVĚŘENO | handshake v paměti; skutečný bind :443 a instalace CA na tabletu neproběhly |
| Firefox rozšíření, Tasker import | NEOVĚŘENO | XML i manifest nezkoušeny v reálném Taskeru/Firefoxu |
| systemd hardening (`deploy/paygate.service`) | NEOVĚŘENO | nespuštěno na reálném systemd 247+ |
| Notifikace „zaplať N sats" | NEPOSLÁNO | záměrně, dokud nefunguje živá brána |
