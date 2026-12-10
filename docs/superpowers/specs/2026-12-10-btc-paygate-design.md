# BTC paygate – návrh

Datum: 2026-12-10 · Repo: `sparesparrow/btc-pay-server`, větev `paygate-nextdns`

## Záměr

Každý klient dostane vlastní veřejnou stránku (jedna URL = jeden klient) s **pevnou bitcoinovou adresou**.
Když na ni přijde platba, otevře se pro klienta **časové okno** a backend zavolá **NextDNS API**
(profil `e5837e`), aby změnu provedl. Po vypršení okna backend změnu vrátí. Stránka sama nic citlivého
neobsahuje ani nedělá, takže může být veřejně na internetu (GitHub Pages, Vercel) i v lokální síti a na Tailscale.
Ze stránky můžou vést odkazy jinam (např. na stránku s APK pro PICO).

## Cíle

- Statická stránka na klienta: adresa, QR kód, odkaz `bitcoin:`, ceník (kolik minut za kolik sats), odkazy, volitelně stav okna.
- Hlídač plateb: sleduje adresy všech klientů přes Esplora API (mempool.space), každou transakci připíše jen jednou.
- Přepočet: `minuty = sats × 60 / price_sats_per_hour`, platby se sčítají (prodlužují okno).
- Akce NextDNS při otevření a opačná akce při zavření; volitelně webhook (Tasker/Join, vlastní nástroj).
- Stav (platby, okna) přežije restart.

## Mimo rozsah

- Faktury, Lightning, převod kurzu na Kč, účty klientů, přihlašování.
- Generování adres za běhu – adresy jsou dané předem v konfiguraci (index z xpub).

## Anti-cíle (selhání, i kdyby to „fungovalo“)

- Privátní klíč nebo seed kdekoli na serveru či ve stránce. Server zná jen **xpub/zpub**.
- NextDNS API klíč ve stránce, v repu nebo v prohlížeči. Žije jen v env proměnné backendu.
- Okno otevřené podle toho, co pošle prohlížeč. Platbu ověřuje výhradně backend na blockchainu.
- Jedna platba připsaná dvakrát (mempool → potvrzení, restart).
- Stránka jednoho klienta prozradí adresu nebo existenci jiného klienta (žádný výpis klientů).

## Omezení

- NextDNS API: `https://api.nextdns.io`, hlavička `X-Api-Key`, klíč z „API“ sekce na `https://my.nextdns.io/account`.
  API je v betě. Prohlížeč z cizí domény hlavičku poslat nemůže → volání jen ze serveru.
- Denylist/allowlist: `POST /profiles/{p}/denylist {"id":"example.com"}`,
  `PATCH /profiles/{p}/denylist/{domain} {"active":false|true}`, `DELETE /profiles/{p}/denylist/{domain}`;
  totéž pro `allowlist`. Úprava neexistující položky → `404`.
- Rozsah API klíče NextDNS není zdokumentovaný (nejspíš celý účet).
- Vercel (Hobby) neumí běžet trvale ani spouštět cron častěji než denně → časovač okna nemůže žít na Vercelu.
- Pevná adresa = všechny platby klienta jsou na blockchainu veřejně vidět pohromadě.

## Přístup k účtu NextDNS (runbook)

1. Uživatel se sám přihlásí na `my.nextdns.io` (heslo nikdy nezadává Claude).
2. **Doporučeno (nejmenší oprávnění):** založit druhý NextDNS účet jen pro paygate, v profilu `e5837e`
   ho pozvat jako **editor** a API klíč vzít z tohoto druhého účtu. Příkaz `paygate check-nextdns`
   vypíše, které profily klíč vidí a s jakou rolí – musí to být jen `e5837e` / `editor`.
3. Jednodušší varianta: klíč hlavního účtu (vidí všechny profily a umí všechno).
4. Klíč jde do `NEXTDNS_API_KEY` na stroji s backendem (systemd `EnvironmentFile`, mód 600).

## Zvažované přístupy

| | Přístup | Výhody | Nevýhody |
|---|---|---|---|
| **A (zvoleno)** | Statické stránky všude + jeden **Rust démon doma** (RPi/PC) přes Tailscale: hlídá adresy, drží časovače, volá NextDNS, servíruje stránky i v LAN | Navazuje na tvůj Rust repo; spolehlivé časovače; klíč nikdy neopustí domácí stroj; stránky můžou být kdekoli | Démon musí běžet (systemd) |
| B | Next.js na Vercelu: API routes + Vercel Cron | Vše na jednom místě | Cron jen 1×/den na Hobby → zavření okna by se zpozdilo až o den; klíč v cloudu; zahazuje Rust základ |
| C | Hlídač přímo na zařízení (Tasker poll mempool.space) | Bez serveru | Logika rozházená po telefonech, těžko testovatelné, každé zařízení zvlášť |

Zvoleno **A**. Vercel a GitHub Pages slouží jen jako hosting stejných statických stránek; LAN a Tailscale
servíruje přímo démon. Volitelný stav okna na stránce čte `GET /api/status/{slug}` z démona (přes Tailscale Funnel);
když není dostupný, stránka funguje dál bez něj.

## Rozhodnuté body

- Jazyk backendu: Rust (navazuje na `btc-pay-server`); rozpracovaný náčrt ve větvi se přepracuje.
- Adresy: BIP84 `m/…/0/{index}` z účtového zpub Trezoru, index je v konfiguraci klienta.
- Ověřování přes Esplora (`https://mempool.space/api`), `min_confirmations` konfigurovatelné, výchozí 0.
- Slug klienta je náhodný token (např. `k7f3q9…`), ne jméno – URL nic neprozradí a nejde hádat.

## Ponecháno na implementaci

- Vzhled stránky (jednoduchý, čitelný na telefonu, světlý/tmavý režim).
- Interval dotazování (výchozí 30 s), počet opakování při chybě API.

## Otevřené otázky (nebrání začátku)

- Kdo jsou klienti a jaká akce v NextDNS přesně (které domény / služby). Konfigurace to umí obecně.
- Ceník (sats za hodinu) a minimální platba.
