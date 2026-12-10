# BTC paygate – implementační plán (instrukce pro Claude Code)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stránka s pevnou BTC adresou klienta, která se přes DNS rewrite v NextDNS zobrazí místo domény ze seznamu, a Rust démon, který po platbě na adresu rewrite na časové okno odstraní a po vypršení vrátí.

**Architecture:** Binárka `paygate` se třemi příkazy: `gen` vygeneruje statické stránky do `site/` z `paygate.toml`, `serve` běží doma (systemd, LAN, Tailscale): každých `poll_seconds` stáhne příchozí transakce adres přes Esplora, připíše minuty do SQLite, srovná stav oken s NextDNS (rewrite domén klienta na každou z `gate_ips`) a na portu 80 vrací podle `Host` stránku klienta, jinak `site/` + `GET /api/status/{slug}`, `check-nextdns` ověří API klíč a jeho rozsah. GitHub Pages a Vercel hostují stejný adresář `site/`.

**Tech Stack:** Rust 2021, actix-web 4, actix-files, actix-cors, bitcoin 0.32, reqwest 0.12 (rustls), rusqlite 0.32 (bundled), tokio, toml, chrono, qrcode (svg); testy: wiremock, tempfile.

**Spec:** `docs/superpowers/specs/2026-12-10-btc-paygate-design.md` (čti ho spolu s plánem).

## Jak to spustit v Claude Code

**Doporučeno – tým agentů:** Opus orchestruje, Sonnet a Haiku implementují, Opus kontroluje. Prompt a přiřazení úloh jsou v `docs/agents/orchestrator.md`, agenti v `.claude/agents/`, skóre v `docs/agents/scorecard.md`.

**Jednodušší varianta – jedna session:** v naklonovaném repu `sparesparrow/btc-pay-server`, větev `paygate-nextdns`, dej Claude Code tenhle prompt:

```
Přečti docs/superpowers/specs/2026-12-10-btc-paygate-design.md a
docs/superpowers/plans/2026-12-10-btc-paygate.md. Proveď plán úlohu po úloze
pomocí superpowers:subagent-driven-development (TDD přes superpowers:test-driven-development,
na konci superpowers:verification-before-completion a superpowers:requesting-code-review).
Pak udělej úlohy 9 a 10 (nasazení, notifikace na telefon). Commituj po každé úloze a pushuj
do větve paygate-nextdns. Hesla nikdy nezadávej, o klíče si řekni.
```

## Global Constraints

- Server nikdy nedrží privátní klíč ani seed – jen adresy. Žádný xpub ani Trezor. Konfigurace s čímkoli, co vypadá jako WIF/xprv/seed (12+ slov), se odmítne chybou obsahující `PRIVATE`.
- `NEXTDNS_API_KEY` jen z prostředí (nikdy v `paygate.toml`, v `site/` ani v gitu); `site/` nesmí obsahovat řetězec klíče (test).
- NextDNS: base `https://api.nextdns.io`, hlavička `X-Api-Key`; denylist/allowlist `PATCH /profiles/{p}/{list}/{domain}` s `{"active":bool}`, `POST /profiles/{p}/{list}` s `{"id":domain}`; neexistující položka → `404`.
- Profil `e5837e` je výchozí `nextdns.profile`. Rewrites: `POST /profiles/{p}/rewrites {"name":d,"content":ip}` → `data.id` (jeden rewrite na dvojici doména × IP z `gate_ips`); `DELETE /profiles/{p}/rewrites/{id}`; `GET /profiles/{p}/rewrites`.
- Výchozí režim klienta `rewrite_to_gate`: zavřeno = rewrite existuje, otevřeno = rewrite neexistuje. Doména smí patřit jen jednomu klientovi.
- Adresa klienta je řetězec v konfiguraci, validovaný přes `bitcoin::Address::from_str(..).require_network(network)`; výchozí Esplora `https://mempool.space/api`; výchozí `min_confirmations = 1` (0 jen vědomě: nepotvrzenou platbu jde přebít přes RBF), `poll_seconds = 30`.
- Minuty: `sats * 60 / price_sats_per_hour` (celočíselně dolů); platba `< min_sats` se zapíše, ale okno neotevře.
- Každý `txid` se pro klienta připíše nejvýš jednou.
- Stránka klienta nesmí obsahovat slug, adresu ani jméno jiného klienta; `site/index.html` žádné klienty nevypisuje.
- Texty stránek česky.
- Klíč CA (`ca.key`) nikdy neopustí stroj brány (ne do gitu, ne do `site/`, ne do notifikací); CA podepíše jen domény klientů (Name Constraints).
- Všechny tři varianty zobrazení (A: vlastní CA, B: doplněk prohlížeče, C: Tasker) se postaví a otestují; uživatel si podle výsledků vybere.

## Review Focus

0. Doména zadaná jako `YouTube.com.` nebo `www.youtube.com` → normalizovat na lowercase bez tečky na konci; `Host` s portem (`youtube.com:80`) najde správného klienta. *(Task 1 `normalizes_domains`, Task 7 `host_with_port_routes_to_client`)*
1. Platba nejdřív v mempoolu, pak potvrzená (stejný `txid`) → připsáno jednou. *(Task 3, `same_txid_credited_once`)*
2. Restart démona při otevřeném okně → okno se po restartu zavře ve správný čas a NextDNS se vrátí. *(Task 5, `restart_keeps_window_and_closes_later`)*
3. NextDNS vrátí 5xx/timeout → okno zůstane „neaplikované“ a zkusí se znovu; při 404 u domény se chyba zaloguje s názvem domény a ostatní akce proběhnou. *(Task 4 + Task 5, `retries_after_nextdns_error`)*
4. Esplora nedostupná nebo vrátí nesmysl → žádné připsání, žádný pád smyčky. *(Task 5, `chain_error_credits_nothing`)*
5. Platba přijde ve chvíli, kdy se okno zavírá → okno se znovu otevře (NextDNS znovu aplikováno). *(Task 5, `payment_during_close_reopens`)*
6. CA nesmí umět podepsat nic mimo domény klientů, ani když by někdo ukradl `ca.key`. *(Task 7b, `ca_has_critical_name_constraints_for_client_domains`)*

---

### Task 1: Úklid náčrtu, konfigurace, příkazy

**Files:**
- Delete: `src/gate.rs`, `src/lightning.rs`, `src/db.rs` (z WIP náčrtu)
- Rewrite: `src/config.rs`, `Cargo.toml`
- Create: `src/main.rs`, `paygate.example.toml`, `.gitignore` (+ `paygate.toml`, `*.db`, `.env`)
- Test: `src/config.rs` (`#[cfg(test)]`)

**Interfaces:**
- Produces: `Config::load(path: &Path) -> anyhow::Result<Config>`;
  `Config { listen: String, site_dir: PathBuf, db_path: PathBuf, public_status_url: Option<String>, allowed_origins: Vec<String>, chain: ChainConfig, nextdns: NextDnsConfig, clients: Vec<Client> }`;
  `ChainConfig { network: String, esplora_url: String, min_confirmations: u32, poll_seconds: u64 }`;
  `NextDnsConfig { profile: String, dry_run: bool }`;
  `Client { slug: String, label: String, address: String, domains: Vec<String>, mode: Mode, price_sats_per_hour: u64, min_sats: u64, links: Vec<Link>, webhook: Option<String> }`;
  `enum Mode { RewriteToGate, DenylistPause }` (serde snake_case, výchozí `rewrite_to_gate`);
  `NextDnsConfig` navíc `gate_ips: Vec<IpAddr>` (aspoň 1, bez duplicit; typicky LAN IP + Tailscale IP brány; první je *primární* – používá se v `gate_base`/`page_url` pro cíl přesměrování doplňku a Taskeru). Starý klíč `gate_ip = "x"` se dál načte jako `gate_ips = ["x"]` (zpětná kompatibilita); zadat oba je chyba. Test `loads_single_gate_ip_as_list`, `rejects_empty_or_duplicate_gate_ips`;
  `Config::client_for_host(&self, host: &str) -> Option<&Client>`;
  `Link { title: String, url: String }`.
- CLI: `paygate gen | serve | check-nextdns [--config paygate.toml]` (bez clap, ručně z `std::env::args`).

- [ ] **Step 1: Testy** `loads_example_config` (načte `paygate.example.toml`, 1 klient, `profile == "e5837e"`), `rejects_duplicate_slug_address_or_domain`, `rejects_zero_price`, `slug_must_be_url_safe_min_12_chars`, `rejects_wrong_network_address` (testnet adresa při `network = "bitcoin"`), `rejects_private_material` (WIF `L…`/`K…`, `xprv…`, 12 slov), `normalizes_domains`, `client_for_host_matches_domain`.
- [ ] **Step 2:** `cargo test config` → FAIL.
- [ ] **Step 3:** Implementuj `Config::load` + validaci; `paygate.example.toml` s jedním klientem `label = "Test"`, `address = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu"` (veřejná testovací adresa z BIP84 vektoru – v produkci nahradit), `domains = ["paygate-test.example"]`, `price_sats_per_hour = 1000`, `min_sats = 500`; `gate_ips = ["192.168.1.10"]`.
- [ ] **Step 4:** `cargo test config` → PASS.
- [ ] **Step 5:** Commit `refactor: replace prototype with paygate config and CLI skeleton`.

### Task 2: On-chain – příchozí platby na adresu

**Files:** Rewrite `src/onchain.rs` (z náčrtu ponechej jen `parse_network` a `bip21`, odstraň xpub/derivaci); Create `tests/fixtures/esplora_txs.json`.

**Interfaces:**
- Produces: `trait ChainSource: Send + Sync { async fn incoming(&self, address: &str) -> anyhow::Result<Vec<Incoming>>; }` (přes `async_trait` nebo `Pin<Box<dyn Future>>`);
  `Incoming { txid: String, sats: u64, confirmations: u32 }`;
  `Esplora::new(base_url: &str) -> Esplora` implementuje `ChainSource` přes `GET /address/{a}/txs` a `GET /blocks/tip/height`;
  `onchain::bip21(addr: &str, sats: Option<u64>, label: &str) -> String`.

- [ ] **Step 1: Testy** `bip21_formats_amount` (2 100 sats → `amount=0.000021`), `incoming_sums_only_outputs_to_address` (fixture: tx se dvěma výstupy na adresu 600 + 400 a jedním cizím → `sats == 1000`), `unconfirmed_has_zero_confirmations`, `confirmations_from_tip` (tip 100, block_height 98 → 3) – Esplora mockovaná přes wiremock.
- [ ] **Step 2:** `cargo test onchain` → FAIL.
- [ ] **Step 3:** Implementuj; sčítej `vout[].value`, kde `scriptpubkey_address == address`; ignoruj tx s nulovým součtem (odchozí).
- [ ] **Step 4:** PASS. **Step 5:** Commit `feat: esplora incoming payments per address`.

### Task 3: Kredit a účetní kniha (SQLite)

**Files:** Create `src/ledger.rs`, `src/credit.rs`.

**Interfaces:**
- Produces: `credit::minutes_for(sats: u64, price_sats_per_hour: u64, min_sats: u64) -> i64` (0 pod minimem);
  `Ledger::open(path: &Path) -> Result<Ledger>`;
  `Ledger::record_payment(&self, slug: &str, inc: &Incoming, minutes: i64, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>>` – vrátí nový konec okna, `None` když už `txid` existuje; okno se prodlužuje od `max(now, open_until)`; vše v jedné transakci;
  `Ledger::windows(&self) -> Result<Vec<WindowRow>>`, `WindowRow { slug: String, open_until: Option<DateTime<Utc>>, applied: bool }`;
  `Ledger::set_applied(&self, slug: &str, applied: bool) -> Result<()>`;
  `Ledger::close_if_expired(&self, slug: &str, now: DateTime<Utc>) -> Result<bool>` (nastaví `open_until = NULL, applied = 0` jen když `open_until <= now`);
  `Ledger::status(&self, slug: &str, now) -> Result<Status>`, `Status { open: bool, open_until: Option<DateTime<Utc>> }`.

- [ ] **Step 1: Testy** `minutes_for(1000, 1000, 500) == 60`, `minutes_for(499, 1000, 500) == 0`, `minutes_for(1500, 1000, 500) == 90`; `same_txid_credited_once` (2× stejný txid, podruhé s confirmations 1 → druhé volání `None`, okno 60 min); `payments_stack` (2 různé txid → 120 min); `extends_from_now_when_expired`; `close_if_expired_respects_extension`.
- [ ] **Step 2:** FAIL. **Step 3:** Implementuj (tabulky `payments(slug, txid, sats, minutes, at, PRIMARY KEY(slug, txid))`, `windows(slug PK, open_until, applied)`). **Step 4:** PASS. **Step 5:** Commit `feat: ledger with idempotent credits and stacking windows`.

### Task 4: NextDNS klient + `check-nextdns`

**Files:** Create `src/nextdns.rs`; Modify `src/main.rs`.

**Interfaces:**
- Produces: `NextDns::new(api_key: String, profile: String, base_url: String, dry_run: bool) -> NextDns`;
  `NextDns::apply(&self, client: &Client, open: bool, gate_ips: &[IpAddr]) -> Result<()>` – `RewriteToGate`: zavření = pro každou dvojici (doména klienta, IP z `gate_ips`), která ještě nemá rewrite (`GET /rewrites`, porovnej `name` + `content`), `POST /rewrites {"name": d, "content": ip}`; otevření = `DELETE /rewrites/{id}` pro rewrity s `name` v doménách klienta a `content ∈ gate_ips` (cizí rewrity nikdy nemazat; rewrite stejné domény s IP mimo `gate_ips` zůstane); `DenylistPause`: `PATCH /profiles/{p}/denylist/{d}` s `{"active": !open}`; operace je idempotentní; projde všechny domény, chyby sebere a vrátí jednu souhrnnou s názvy domén; `dry_run` jen loguje;
  `NextDns::ensure_closed_on_start(&self, cfg: &Config, open_slugs: &[String])` – při startu dorovná rewrity podle DB;
  `NextDns::profiles(&self) -> Result<Vec<(String /*id*/, String /*name*/, String /*role*/)>>` (`GET /profiles`).
- `paygate check-nextdns` vypíše profily a role; skončí kódem 2 a varováním, když klíč vidí víc než `nextdns.profile` nebo role není `owner|editor`.

- [ ] **Step 1: Testy (wiremock)** `close_creates_rewrite_to_gate_ip`, `close_is_idempotent_when_rewrite_exists`, `open_deletes_only_own_rewrites` (rewrite stejné domény s jinou IP zůstane), `denylist_pause_open_sends_active_false`, `error_lists_failed_domains` (jedna doména 500, druhá 204 → druhá i tak zavolána, chyba obsahuje název první), `sends_api_key_header`, `dry_run_sends_nothing`, `close_creates_one_rewrite_per_domain_and_gate_ip`, `open_deletes_all_gate_ip_rewrites_of_client`, `close_adds_only_missing_gate_ip` (existuje rewrite pro první IP, druhý se doplní).
  **Předpoklad k ověření (Task 9):** NextDNS musí povolit víc rewritů se stejným `name` a různým `content` (víc A záznamů). Ověř ručně `POST` dvou rewritů testovací domény a `GET`; když API druhý odmítne nebo přepíše první, zastav se a vrať se ke `gate_ips` s jednou položkou (a nahlas to).
- [ ] **Step 2:** FAIL. **Step 3:** Implementuj. **Step 4:** PASS. **Step 5:** Commit `feat: nextdns client and check-nextdns command`.

### Task 5: Hlídač (watcher) a srovnání stavu

**Files:** Create `src/watcher.rs`.

**Interfaces:**
- Consumes: `ChainSource`, `Ledger`, `NextDns`, `credit::minutes_for`, `Config`.
- Produces: `Watcher::new(cfg: Arc<Config>, chain: Arc<dyn ChainSource>, ledger: Arc<Ledger>, nextdns: Arc<NextDns>) -> Watcher` (adresy bere z `Client.address`);
  `Watcher::tick(&self, now: DateTime<Utc>) -> TickReport` (nejdřív platby všech klientů, pak srovnání oken; nikdy nepanikaří);
  `TickReport { credited: Vec<(String, String /*txid*/)>, opened: Vec<String>, closed: Vec<String>, errors: Vec<String> }`;
  `Watcher::run(self)` – nekonečná smyčka `tick` + `sleep(poll_seconds)`.
- Srovnání: `open && !applied` → `apply(open=true)`, při úspěchu `set_applied(true)` + webhook `{"event":"open","slug","open_until"}`; `!open && applied` → `apply(open=false)`, pak `close_if_expired`; když vrátí `false` (mezitím prodlouženo) → `set_applied(false)` (příští tick znovu otevře). Platba se připíše jen když `confirmations >= min_confirmations`.

- [ ] **Step 1: Testy** s `FakeChain` (HashMap adresa → Vec<Incoming>) a wiremock NextDNS: `payment_opens_window_and_calls_nextdns`, `below_min_sats_does_not_open`, `window_closes_after_expiry` (posuň `now`), `restart_keeps_window_and_closes_later` (nový `Ledger::open` nad stejným souborem), `retries_after_nextdns_error` (1. tick 500 → `applied == false`, 2. tick 204 → `true`), `chain_error_credits_nothing`, `payment_during_close_reopens`, `respects_min_confirmations`.
- [ ] **Step 2:** FAIL. **Step 3:** Implementuj. **Step 4:** PASS. **Step 5:** Commit `feat: payment watcher reconciling nextdns windows`.

### Task 6: Generátor statických stránek

**Files:** Create `src/sitegen.rs`, `templates/client.html` (je zároveň náhradní stránkou pro domény klienta), `templates/index.html`, `templates/404.html`, `templates/style.css`, `templates/status.js`.

**Interfaces:**
- Produces: `sitegen::generate(cfg: &Config, out: &Path) -> Result<()>` → `out/index.html`, `out/404.html`, `out/style.css`, `out/status.js`, `out/{slug}/index.html`, `out/{slug}/qr.svg`, `out/.nojekyll`.
- Stránka klienta: nadpis s `label`, adresa (kopírovací tlačítko), QR (`bitcoin:` URI bez částky), tlačítko „Otevřít v peněžence“, ceník „{price} sats = 1 hodina, minimum {min_sats} sats“, odkazy `links`, poznámka „Okno se otevře po zachycení platby, obvykle do minuty.“. Když je `public_status_url`, `status.js` každých 15 s čte `{public_status_url}/api/status/{slug}` a ukáže „Otevřeno do HH:MM“ / „Zavřeno“; při chybě sekci skryje. Bez externích skriptů; světlý i tmavý režim; čitelné na šířce 360 px.

- [ ] **Step 1: Testy** `client_page_has_own_address_and_uri`, `client_page_has_no_other_clients` (2 klienti → stránka A neobsahuje slug, adresu ani label B), `index_lists_no_clients`, `site_never_contains_api_key` (nastav env `NEXTDNS_API_KEY=secret123`, projdi všechny soubory), `qr_svg_is_valid_svg`.
- [ ] **Step 2:** FAIL. **Step 3:** Implementuj (šablony přes `include_str!` + `str::replace`, HTML escapovat). **Step 4:** PASS. **Step 5:** Commit `feat: static per-client page generator`.

### Task 7: `serve` – HTTP + démon

**Files:** Modify `src/main.rs`; Create `src/http.rs`.

**Interfaces:**
- Consumes: `Watcher`, `Ledger::status`, `sitegen::generate`, `Config::client_for_host`.
- Produces: `http::app(ledger: Arc<Ledger>, cfg: Arc<Config>) -> actix App`; požadavek, jehož `Host` (bez portu) patří doméně klienta, dostane na **jakékoli cestě** `200` s `site/{slug}/index.html` a hlavičkou `Cache-Control: no-store` (aby se po otevření okna nezobrazovala z cache); `serve` poslouchá na `listen` i na `0.0.0.0:80`; dál `GET /api/status/{slug}` → `200 {"open":bool,"open_until":rfc3339|null}`, neznámý slug → `404`; CORS jen pro `allowed_origins`; statické `site_dir` s `404.html`. `serve` při startu spustí `gen`, pak `Watcher::run` na pozadí.

- [ ] **Step 1: Testy** (`actix_web::test`) `gated_host_any_path_shows_client_page`, `host_with_port_routes_to_client`, `gated_page_is_no_store`, `status_open_and_closed`, `status_unknown_slug_404`, `cors_allows_configured_origin_only`, `serves_client_page`.
- [ ] **Step 2:** FAIL. **Step 3:** Implementuj. **Step 4:** PASS + `cargo clippy -- -D warnings`. **Step 5:** Commit `feat: serve command with status api`.

### Task 7b: Varianta A – HTTPS přes vlastní CA omezenou na domény klientů

**Files:** Create `src/ca.rs`, `src/tls.rs`; Modify `src/main.rs` (příkaz `paygate ca init|export`), `Cargo.toml` (+ `rcgen`, `rustls`, `actix-web` feature `rustls-0_23`, dev: `x509-parser`).

**Interfaces:**
- Produces: `ca::init(dir: &Path, domains: &[String]) -> Result<()>` → `dir/ca.key` (mód 600) a `dir/ca.crt`: CA s **Name Constraints** (`permitted_subtrees` = přesně domény všech klientů + jejich subdomény, kritické rozšíření), platnost 2 roky, CN `Paygate local CA`;
  `ca::export(dir) -> PathBuf` (cesta k `ca.crt` pro instalaci); `ca::fingerprint(dir) -> String` (SHA-256);
  `tls::Resolver::new(ca_dir: &Path, domains: Vec<String>) -> Result<Resolver>` implementuje `rustls::server::ResolvesServerCert`: podle SNI vystaví (a nacachuje) leaf certifikát s platností 30 dní; SNI mimo seznam → `None` (handshake selže, žádný certifikát).
- `serve` poslouchá i na `0.0.0.0:443` s tímto resolverem a obsluhuje stejnou `http::app`. Když `ca.crt` chybí, 443 se nespustí a zaloguje se varování.

- [ ] **Step 1: Testy** `ca_has_critical_name_constraints_for_client_domains` (x509-parser), `leaf_for_gated_domain_verifies_against_ca` (rustls `WebPkiServerVerifier` s CA jako jediným rootem), `resolver_refuses_unlisted_sni` (`google.com` → `None`), `ca_key_file_mode_600`, `adding_domain_requires_reinit` (resolver s doménou mimo constraints vrátí chybu se zprávou „spusť paygate ca init a znovu nainstaluj ca.crt“).
- [ ] **Step 2:** FAIL. **Step 3:** Implementuj. **Step 4:** PASS. **Step 5:** Commit `feat: name-constrained local CA for https replacement page`.

### Task 7c: Varianta B – doplněk do prohlížeče

**Files:** Create `extension/manifest.json` (Manifest V3, Chrome + Firefox, `permissions: ["declarativeNetRequest","storage","alarms"]`, `host_permissions` pro `public_status_url`), `extension/background.js`, `extension/options.html`, `extension/options.js`, `tests/extension.spec.js` (Playwright).

**Interfaces:**
- Options: `statusBase` (URL brány), `slug`, `domains` (předvyplní se z `GET /api/client/{slug}` → `{"domains":[…],"page_url":"…"}` – přidej endpoint do `http::app`).
- `background.js`: alarm každých 30 s načte `/api/status/{slug}`; když `open == false`, nastaví dynamická pravidla `declarativeNetRequest` `redirect` pro `||{domain}^` (main_frame) na `page_url`; když `true`, pravidla smaže. Když brána neodpovídá, nechá poslední stav.

- [ ] **Step 1: Test** `tests/extension.spec.js`: Chromium (`launchPersistentContext` s `--load-extension`, `headless: false` pod `xvfb-run` nebo `--headless=new`), mock server vrací `open:false` → navigace na `https://paygate-test.example/` skončí na `page_url`; přepni mock na `open:true` a zavolej alarm → navigace už přesměrovaná není.
- [ ] **Step 2:** FAIL. **Step 3:** Implementuj (+ test endpointu `/api/client/{slug}` v Rustu: `client_endpoint_returns_domains_only_own`). **Step 4:** PASS. **Step 5:** Commit `feat: browser extension redirecting gated domains`.

### Task 7d: Varianta C – Tasker na Androidu

**Files:** Create `deploy/tasker/Paygate.prj.xml` (generovaný příkazem `paygate tasker --slug … --apps com.google.android.youtube,…`), `src/tasker.rs`, `deploy/tasker/README.md`.

**Interfaces:**
- `tasker::project_xml(status_url: &str, page_url: &str, apps: &[String]) -> String` – Tasker projekt: profil „Paygate“ s kontextem *Application* (seznam `apps`) → úloha: `HTTP Request GET {status_url}`, `If %http_data !~ *"open":true*` → `Go Home` + `Browse URL {page_url}` + `Flash "Zaplať a odemkni"`. Žádné tajemství v XML.

- [ ] **Step 1: Testy** `tasker_xml_is_well_formed` (quick-xml parse), `tasker_xml_contains_status_and_page_url`, `tasker_xml_lists_apps`.
- [ ] **Step 2:** FAIL. **Step 3:** Implementuj. **Step 4:** PASS. **Step 5:** Commit `feat: tasker project for app-level gating`.

### Task 8: Nasazovací soubory a dokumentace

**Files:** Create `.github/workflows/pages.yml` (build → `paygate gen` s `paygate.pages.toml` bez tajemství → deploy `site/` přes `actions/deploy-pages`), `vercel.json` (`{"outputDirectory":"site","cleanUrls":true,"buildCommand":null}` + `site/` commitnuté generátorem), `deploy/paygate.service` (systemd, `EnvironmentFile=/etc/paygate.env`, `Restart=always`), `deploy/paygate.env.example`, `README.md` (česky: architektura, runbook přístupu k NextDNS ze specu, Tailscale `tailscale serve --bg 8080` a volitelně `tailscale funnel` pro `/api/status`). Uprav `.github/workflows/ci.yml` na `cargo test` + `clippy`.

- [ ] **Step 1:** `cargo build --release && ./target/release/paygate gen --config paygate.example.toml` → `site/` existuje, `grep -r NEXTDNS site/` nic nenajde.
- [ ] **Step 2:** `actionlint` (pokud je) nebo `python -c "import yaml;yaml.safe_load(open(...))"` pro oba workflow.
- [ ] **Step 3:** Commit `chore: pages, vercel, systemd and docs`.

### Task 9: Nasazení (vyžaduje uživatele)

Před každým krokem, který potřebuje tajemství nebo přístup, **zastav se a řekni si o něj** – hesla nikdy nezadávej.

- [ ] **NextDNS přístup:** nejdřív zkus MCP server [dmeiser/nextdns-mcp](https://github.com/dmeiser/nextdns-mcp) (`claude mcp add nextdns -e NEXTDNS_API_KEY=… -e NEXTDNS_DEFAULT_PROFILE=e5837e -- docker run -i --rm -e NEXTDNS_API_KEY -e NEXTDNS_DEFAULT_PROFILE nextdns-mcp:latest`, image postav z repa). Použij ho pro ruční ověření (výpis denylistu před/po). Pokud nejde nainstalovat nebo nefunguje, použij přímo REST API (`curl` s `X-Api-Key`, viz Global Constraints). Démon volá REST API vždy sám, MCP je jen tvůj nástroj na kontrolu.
- [ ] Požádej uživatele o API klíč (podle runbooku ve specu, ideálně z editorského účtu). Spusť `paygate check-nextdns` → musí vidět `e5837e`.
- [ ] Požádej uživatele o **novou, nepoužitou příjmovou adresu** z jeho běžné peněženky (žádný Trezor, žádný xpub) a o doménu pro test (doporuč `neverssl.com` – je jen http, takže náhradní stránka jde vidět). Vlož do `/etc/paygate.toml`, slug náhodný (`openssl rand -hex 8`), `gate_ips` = LAN IP stroje s bránou; pokud mají zařízení fungovat i mimo domov, přidej druhou, Tailscale IP (`tailscale ip -4`, 100.x). Klient dostane obě A odpovědi a prohlížeč zkusí druhou, když první nejde; mimo domov proto první spojení čeká na timeout LAN adresy.
- [ ] Ověř, že na zařízení na profilu `e5837e` `http://neverssl.com` po startu brány ukazuje stránku s adresou (rewrite vytvořený), a nasaď `paygate serve` jako systemd službu na domácím stroji, `tailscale serve --bg 8080`.
- [ ] Varianta A: `paygate ca init`, pošli uživateli `ca.crt` (Join soubor nebo odkaz z brány v LAN) + otisk SHA-256 a návod: Android *Nastavení → Zabezpečení → Šifrování a pověření → Instalovat certifikát → Certifikát CA*. Před instalací ať porovná otisk.
- [ ] Varianta B: zabal `extension/` (Chrome: „Načíst rozbalené“ na počítači; Firefox Android: přes `web-ext sign` nebo dočasně v Nightly). Popiš instalaci uživateli.
- [ ] Varianta C: `paygate tasker …`, pošli `Paygate.prj.xml` na telefon a tablet (Join), uživatel ho v Taskeru importuje (*dlouhé podržení na Projekty → Import*).
- [ ] Push větve; zapni GitHub Pages (Source: GitHub Actions); Vercel `vercel deploy --prod` (pokud uživatel dá `VERCEL_TOKEN`, jinak napiš kroky pro import repa v UI).

### Task 10: Ověření a notifikace na telefon

- [ ] `superpowers:verification-before-completion`: `cargo test`, `curl` na stránku klienta přes LAN, Tailscale, GitHub Pages a Vercel → 200 a obsahuje adresu; `GET /api/status/{slug}` → `{"open":false}`.
- [ ] `superpowers:requesting-code-review` nad celou větví; oprav nálezy.
- [ ] Pošli uživateli notifikaci na telefon: nástroj `PushNotification`, pokud ho session má; jinak Join (`https://joinjoaomgcd.appspot.com/_ah/api/messaging/v1/sendPush?apikey=$JOIN_API_KEY&deviceNames=Pixel&title=Paygate&text=…`) nebo `ntfy`. Text: „Paygate běží. Otevři http://neverssl.com (nebo {URL}) a pošli aspoň {min_sats} sats na {adresa}.“
- [ ] **Testovací matice (vše při zavřeném okně, pak znovu při otevřeném):** pro tablet i telefon vyplň tabulku a ulož ji do `docs/test-matrix-2026-12.md`:

  | Zařízení | http://neverssl.com | https://paygate test doména (A) | https://youtube.com v Chrome (A) | YouTube v doplňku (B) | aplikace YouTube (C) |
  |---|---|---|---|---|---|

  Hodnoty: `stránka s adresou` / `chyba certifikátu` / `nenačte se` / `normální web`. Co jde ověřit vzdáleně (adb přes Tailscale, Join screenshot), ověř sám; zbytek nech potvrdit uživatele jednou otázkou na řádek.
- [ ] Sleduj log démona. Po zachycení platby ověř: `GET /api/status/{slug}` → `open: true`, v NextDNS (MCP nebo `curl GET /rewrites`) rewrite testovací domény zmizel a `http://neverssl.com` ukazuje skutečný web. Pošli druhou notifikaci s výsledkem, časem zavření a vyplněnou maticí (která varianta funguje kde). Po vypršení ověř, že rewrite je zpět, a pošli třetí notifikaci.
- [ ] Otevři PR `paygate-nextdns → main` se shrnutím a výsledkem testovací platby.
