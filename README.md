# BTC paygate

Stránka s pevnou BTC adresou klienta, která se přes DNS rewrite v NextDNS zobrazí
místo domény ze seznamu. Po platbě na adresu démon rewrite na časové okno odstraní
a po vypršení ho vrátí. Podrobnosti: `docs/superpowers/specs/2026-12-10-btc-paygate-design.md`,
plán: `docs/superpowers/plans/2026-12-10-btc-paygate.md`.

## Architektura

Binárka `paygate`:

- `paygate gen` vygeneruje statické stránky do `site/` z konfigurace (`--config`, výchozí `paygate.toml`).
- `paygate serve` běží doma (systemd). Každých `poll_seconds` stáhne příchozí transakce adres přes Esplora,
  připíše minuty do SQLite, srovná okna s NextDNS (rewrite domén klienta na `gate_ip`) a na portu 80 vrací
  podle `Host` stránku klienta; jinak `site/` a `GET /api/status/{slug}`.
- `paygate check-nextdns` ověří API klíč a jeho rozsah (musí vidět jen profil `e5837e`).
- `paygate ca init|export` a `paygate tasker --slug S --apps a,b` pro varianty A a C.

Server nikdy nedrží privátní klíč ani seed, jen příjmové adresy. Konfigurace s WIF/xprv/seedem se odmítne.
`NEXTDNS_API_KEY` je jen v prostředí, nikdy v `paygate.toml`, v `site/` ani v gitu.

Minuty = `sats * 60 / price_sats_per_hour` (celočíselně dolů); platba pod `min_sats` se zapíše, ale okno neotevře.

## Konfigurace a spuštění

```
cp paygate.example.toml paygate.toml   # soubor je v .gitignore
cargo build --release
./target/release/paygate gen --config paygate.toml
NEXTDNS_API_KEY=... ./target/release/paygate serve --config paygate.toml
```

**Pozor na testovací adresu.** `paygate.example.toml` i `paygate.pages.toml` obsahují veřejně známou
testovací adresu BIP84 (`bc1qcr8te...`). Kdokoli z ní může peníze odeslat, takže na ni nikdy neposílej
prostředky. Workflow `pages.yml` se proto spouští jen ručně (`workflow_dispatch`) a nic se nepublikuje
automaticky. Skutečná adresa z vlastní peněženky (nová, nepoužitá, žádný Trezor ani xpub) se vkládá
až v Úloze 9 (nasazení), do `/etc/paygate.toml` na stroji s bránou.

**Z adres klientů neutrácej s drobnými zpět na stejnou adresu.** Brána připisuje každý výstup na
adresu klienta jako platbu, takže drobné vrácené na tutéž adresu by klientovi otevřely okno. Při
utrácení z adresy klienta pošli drobné na jinou adresu peněženky (běžná peněženka to dělá sama).

## Přístup k NextDNS (runbook)

1. Uživatel se sám přihlásí na `my.nextdns.io` (heslo nikdy nezadává Claude ani nikdo jiný).
2. **Doporučeno (nejmenší oprávnění):** založit druhý NextDNS účet jen pro paygate, v profilu `e5837e`
   ho pozvat jako **editor** a API klíč vzít z tohoto druhého účtu. `paygate check-nextdns` vypíše,
   které profily klíč vidí a s jakou rolí; musí to být jen `e5837e` / `editor`.
3. Jednodušší varianta: klíč hlavního účtu (vidí všechny profily a umí všechno).
4. Klíč jde do `NEXTDNS_API_KEY` na stroji s backendem (systemd `EnvironmentFile`, mód 600).

### Rychlá kontrola logů (agent)

`scripts/nextdns_logs.py` jen čte (`GET /profiles/e5837e/logs`), klíč bere z `NEXTDNS_API_KEY`, nic dalšího nepotřebuje.
Je zaregistrovaný v `.mcp.json` jako MCP server `nextdns-logs` (nástroje `nextdns_logs_summary`, `nextdns_logs_search`)
a v Claude Code jako skill `/nextdns-logs [hodiny] [doména]`. Z příkazové řádky:

```bash
python3 -I scripts/nextdns_logs.py summary --hours 6 --baseline-hours 24   # hazard, allowlist, obcházení DNS, platby, nové domény
python3 -I scripts/nextdns_logs.py search --hours 6 --domain tipsport
```

Repozitář je veřejný: výstupy logů necommituj a nespouštěj to v GitHub Actions (artefakty i souhrny by byly veřejné).

## Nasazení na domácím stroji (systemd)

```
sudo install -m 755 target/release/paygate /usr/local/bin/paygate
sudo install -m 600 deploy/paygate.env.example /etc/paygate.env   # doplň NEXTDNS_API_KEY
sudo install -m 644 paygate.toml /etc/paygate.toml
sudo install -m 644 deploy/paygate.service /etc/systemd/system/paygate.service
sudo systemctl daemon-reload && sudo systemctl enable --now paygate
```

`gate_ip` v konfiguraci musí být dosažitelná ze zařízení: LAN IP brány doma, nebo její Tailscale IP.

## Tailscale

```
tailscale serve --bg 8080          # služba dostupná v tailnetu
tailscale funnel --bg 8080         # volitelně veřejně, jen kvůli /api/status
```

Funnel zveřejní celý port. Zvaž, zda ho vůbec zapínat; pro veřejný odkaz na stav nastav
`public_status_url` a `allowed_origins` (CORS).

## GitHub Pages a Vercel

Obě služby hostují stejný adresář `site/`.

- `.github/workflows/pages.yml`: jen ruční spuštění; staví a generuje z `paygate.pages.toml`
  (bez tajemství). Před prvním spuštěním nahraď testovací adresu skutečnou (Úloha 9).
- `vercel.json`: `outputDirectory: site`. `site/` se nekomitne (je generovaný a obsahuje adresu klienta);
  na Vercelu se nahrává výstup `paygate gen` ručně (`vercel deploy --prod` z adresáře s `site/`) až s
  nastavenou skutečnou adresou.
- Stránky používají vložené CSS a relativní odkazy, takže fungují i pod podcestou repa.

## Tři varianty zobrazení stránky

Chyba certifikátu místo stránky je nepřijatelná, proto se staví a testují všechny tři a uživatel
si podle výsledků vybere.

- **A, vlastní CA:** `paygate ca init`, `paygate ca export`. CA má Name Constraints jen na domény klientů.
  Na Androidu: *Nastavení, Zabezpečení, Šifrování a pověření, Instalovat certifikát, Certifikát CA*;
  před instalací porovnej SHA-256 otisk. **`ca.key` nikdy neopustí stroj brány** (ne do gitu, ne do `site/`,
  ne do notifikací). Aplikace uživatelské CA ignorují.
- **B, doplněk prohlížeče:** adresář `extension/`; při zavřeném okně přesměruje domény klientů na stránku
  s adresou. Chrome: „Načíst rozbalené“; Firefox Android přes `web-ext sign` nebo Nightly.
- **C, Tasker:** `paygate tasker --slug S --apps a,b > Paygate.prj.xml`, import v Taskeru
  (dlouhé podržení na Projekty, Import). Pro aplikace.

## Testy

```
cargo test
cargo clippy --all-targets -- -D warnings
```
