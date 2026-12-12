# paygate

Platba v bitcoinu na adresu klienta otevře na omezený čas přístup k doméně přes NextDNS. Server zná jen veřejné adresy, nikdy privátní klíč ani seed.

Příkazy (`--config` je volitelný, výchozí `paygate.toml`):

```
paygate gen            # vygeneruje statický web do site_dir
paygate serve          # gen + hlídání plateb + HTTP
paygate check-nextdns  # vypíše profily, které API klíč vidí; kód 2 = klíč je širší nebo slabší, než má být
```

## Jak to funguje

1. Každý klient má vlastní adresu, doménu (včetně subdomén), cenu a minimální částku (`paygate.example.toml`).
2. Watcher každých `chain.poll_seconds` zjišťuje příchozí platby přes Esplora API (výchozí mempool.space). Platba od `min_sats` se započítá právě jednou (podle txid, náhrada RBF se nepočítá znovu) a prodlouží okno o `sats / price_sats_per_hour` hodin.
3. Po otevření okna watcher upraví NextDNS, po vypršení ho zase zavře. Při startu se zavře vše, co nemá otevřené okno.
4. Volitelný `webhook` klienta dostane upozornění o otevření okna.

## Dva režimy

### A: `rewrite_to_gate` (výchozí), veřejná brána na VPS

Zavřená doména se v NextDNS přepíše (rewrite) na `nextdns.gate_ip`. Prohlížeč dorazí na bránu, která na jakékoli cestě pod doménou klienta ukáže jeho stránku s adresou a QR kódem (`Cache-Control: no-store`). Po zaplacení se rewrite smaže.

- Brána musí poslouchat na portu 80 pod `gate_ip` (`serve` zkusí i `0.0.0.0:80`, neúspěch jen varuje) a `gate_ip` musí být z klientova zařízení dosažitelná (LAN, Tailscale, nebo veřejná IP VPS).
- HTTPS na zablokované doméně prohlížeč odmítne bez důvěryhodného certifikátu, viz varianty v `docs/`. Stránka na `http://` funguje hned.
- Upozornění pro veřejnou bránu (VPS): kdokoli, kdo pošle hlavičku `Host` s doménou klienta (stačí `curl -H 'Host: ...'`), dostane stránku klienta, tedy adresu a seznam jeho domén (`/api/client/{slug}` zná jen toho, kdo zná slug). Tajemstvím je jen to, kdo kterou doménu platí; nedávej do konfigurace domény, jejichž existenci nechceš prozradit.
- Rewrity, které démon vytvořil pro klienta nebo doménu odstraněnou z konfigurace, smaže při dalším startu. Záznam na denylistu (`denylist_pause`) se sám nemaže; smaž ho v NextDNS ručně. `paygate gen` jeho stránku ze `site_dir` odstraní.
- Esplora (mempool.space) se dotazuje na klienty postupně, jednoho po druhém v každém kole; při mnoha klientech nebo krátkém `chain.poll_seconds` hrozí limit počtu dotazů, zvyš interval nebo nastav vlastní `chain.esplora_url`.
- Vlastní CA pro HTTPS (`paygate ca init`): dvouúrovňová, kořenový klíč se nikdy nezapíše na disk (vznikne v paměti, podepíše mezilehlou CA a zahodí se). Na disku jsou `ca.crt` (kořen, ten instaluj do zařízení; otisk vypíše `paygate ca fingerprint`), `int.crt` a `int.key` (`chmod 600`, jen na stroji brány). Obě CA jsou omezená Name Constraints na domény klientů a zakazují IP adresy. Zbytkové riziko: Name Constraints neomezují Common Name, takže velmi starý klient, který bez SAN spoléhá na CN, by přijal certifikát s CN mimo domény; dnešní prohlížeče a Android CN ignorují. Přidání domény = `paygate ca init --force` a nová instalace `ca.crt`.
- Nasazení: `deploy/paygate.service` (systemd, běží pod dočasným uživatelem, port 80 přes `CAP_NET_BIND_SERVICE`). Konfiguraci unit načítá přes `LoadCredential=` z `/etc/paygate/paygate.toml` (`chmod 600`, root), klíč NextDNS jen z `/etc/paygate.env` (`chmod 600`).

```
sudo install -m 755 target/release/paygate /usr/local/bin/paygate
sudo install -d -m 700 /etc/paygate && sudo install -m 600 paygate.example.toml /etc/paygate/paygate.toml   # a upravit
sudo install -m 600 deploy/paygate.env.example /etc/paygate.env                                       # a doplnit klíč
sudo install -m 644 deploy/paygate.service /etc/systemd/system/paygate.service
sudo systemctl daemon-reload && sudo systemctl enable --now paygate
```

V `paygate.toml` nastav `db_path = "/var/lib/paygate/paygate.db"`, `site_dir = "/var/lib/paygate/site"` a (pro HTTPS) `tls_dir = "/var/lib/paygate/ca"`. `tls_dir` a `site_dir` se nesmí překrývat (konfigurace se jinak odmítne), `*.key`, `*.db` a `*.pem` se po HTTP nikdy neservírují.

HTTPS (volitelné, jinak se port 443 nezapne): CA vytvoř jednou jako root a předej ji dynamickému uživateli služby. Při startu služby systemd změní vlastníka `StateDirectory=` (`/var/lib/private/paygate`) rekurzivně na jeho dočasný účet, proto stačí:

```
sudo install -d -m 700 /var/lib/private/paygate
sudo paygate ca init --config /etc/paygate/paygate.toml        # zapíše do tls_dir
sudo systemctl restart paygate                                  # systemd předá adresář dynamickému uživateli
sudo ls -ln /var/lib/private/paygate/ca                         # vlastník int.key není 0 = hotovo
paygate ca fingerprint --dir /var/lib/private/paygate/ca       # a ca.crt nainstaluj do zařízení
```

Změna `gate_ip`: démon při startu sám smaže své rewrity, které míří na starou adresu, a vytvoří nové (eviduje je podle id v databázi). Rewrity z doby před touto evidencí převezme, jen když míří na aktuální `gate_ip`; ty, co míří na starou adresu, před změnou smaž v NextDNS ručně.

### B: `denylist_pause`, odkaz z Pages bez serveru

Doména leží v NextDNS na denylistu; zavřeno = položka je aktivní, otevřeno = pozastavená (`active: false`). Chybějící položku si watcher při zavírání vytvoří. Stránku s adresou hostuje GitHub Pages nebo Vercel a klient na ni dostane odkaz (`page_url` v `GET /api/client/{slug}` a v projektu Tasker). Adresu stránek nastav v `public_page_url` (např. `https://uzivatel.github.io/paygate`); bez ní se odkaz skládá z `public_status_url`, případně z `gate_ip`, a míří tedy na server, ne na Pages. Server s watcherem je i tady potřeba, ale nemusí být veřejný.

- Pages: workflow `.github/workflows/pages.yml` při pushi na `main` spustí `paygate gen` s konfigurací ze secretu `PAYGATE_PAGES_TOML` (bez něj se nic nenasadí, jen oznámení v logu) a nasadí `site/`.
- Vercel: `vercel.json` ukazuje na `site/`; adresář se necommituje (`.gitignore`), vygeneruj ho `paygate gen` a nasaď.
- `public_status_url` v konfiguraci určuje, odkud stránka čte stav okna (`/api/status/{slug}`, tedy adresa serveru s watcherem); bez něj stav nezobrazuje. Origin stránky musí být v `allowed_origins`.

## Klíč NextDNS (runbook)

Klíč se nikdy nedává do `paygate.toml`, repa ani logu; jen `NEXTDNS_API_KEY` v prostředí (`/etc/paygate.env`, `chmod 600`).

1. Na nextdns.io vytvoř samostatný účet nebo sdílej profil jen s rolí editor a klíč vytvoř pro něj, ať klíč nedosáhne na jiné profily.
2. Ověř rozsah: `NEXTDNS_API_KEY=... paygate check-nextdns --config paygate.toml`. Kód 2 a varování znamenají, že klíč vidí i jiné profily nebo nemá roli owner/editor.
3. Rotace: vytvoř nový klíč, zapiš ho do `/etc/paygate.env`, `systemctl restart paygate`, starý klíč smaž v NextDNS.
4. Při podezření na únik klíč hned smaž v NextDNS; server po restartu s chybným klíčem jen loguje chyby a nic dalšího nezmění.
5. Nejdřív vyzkoušej `nextdns.dry_run = true`: nic se nezapisuje, jen loguje, co by se stalo.

## Bezpečnostní poznámky

- Adresa v `paygate.example.toml` je testovací vektor z veřejných klíčů BIP84. Nikdy na ni neplať, kdokoli zná její privátní klíč. Před použitím ji nahraď adresou z vlastní peněženky.
- Konfigurace obsahující něco, co vypadá jako WIF, xprv nebo seed (12 a více slov z BIP39), se odmítne chybou `PRIVATE`. Obsah se do chyby neopisuje.
- Slug v adrese stránky je jen nahodilý token proti uhodnutí (`openssl rand -hex 8`), ne tajemství; stránka klienta neobsahuje žádného jiného klienta.
- `min_confirmations = 0` otevře okno už po zachycení transakce v mempoolu. Pro vyšší částky nastav 1 a víc, nepotvrzená platba může být nahrazena.
- Stav (`/api/status/{slug}`) a `/api/client/{slug}` vrací jen otevřeno/zavřeno a domény daného klienta. CORS povoluje `allowed_origins` a `http(s)://` domény klientů.
- Repo je veřejné: do repa nepatří klíče, skutečné domény klientů ani jejich adresy. Skutečnou konfiguraci drž mimo git (`paygate.toml` je v `.gitignore`).
