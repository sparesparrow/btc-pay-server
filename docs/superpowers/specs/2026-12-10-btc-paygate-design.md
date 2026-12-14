# BTC paygate – návrh

Datum: 2026-12-10 · Repo: `sparesparrow/btc-pay-server`, větev `paygate-nextdns`

## Záměr

Každý klient má vlastní stránku s **pevnou bitcoinovou adresou** (obyčejná příjmová adresa z libovolné
peněženky, kterou už vlastník má – žádný Trezor ani xpub). Tahle stránka se zobrazí **místo domény ze seznamu**,
když pro ni neběží žádné časové okno: NextDNS (profil `e5837e`) přepíše doménu na IP brány a brána podle
hlavičky `Host` ukáže stránku klienta. Když na adresu přijde platba, otevře se **časové okno**: backend přes
NextDNS API přepis odstraní a doména funguje normálně. Po vypršení okna přepis vrátí. Stránka sama nic citlivého
neobsahuje ani nedělá, takže může být veřejně na internetu (GitHub Pages, Vercel) i v lokální síti a na Tailscale.
Ze stránky můžou vést odkazy jinam (např. na stránku s APK pro PICO).

## Cíle

- Stránka na klienta: adresa, QR kód, odkaz `bitcoin:`, ceník (kolik minut za kolik sats), odkazy, volitelně stav okna.
- Náhradní stránka: brána poslouchá na portu 80 a pro doménu ze seznamu klienta vrátí jeho stránku.
- Hlídač plateb: sleduje adresy všech klientů přes Esplora API (mempool.space), každou transakci připíše jen jednou.
- Přepočet: `minuty = sats × 60 / price_sats_per_hour`, platby se sčítají (prodlužují okno).
- NextDNS: zavřeno = rewrite `doména → každá IP z gate_ips`; otevřeno = rewrite smazaný. Alternativně `denylist_pause`. Volitelně webhook (Tasker/Join).
- Stav (platby, okna) přežije restart.

## Mimo rozsah

- Faktury, Lightning, převod kurzu na Kč, účty klientů, přihlašování.
- Generování adres – adresy jsou dané předem v konfiguraci, jedna na klienta.
- Hardwarová peněženka, xpub, podepisování transakcí.

## Anti-cíle (selhání, i kdyby to „fungovalo“)

- Privátní klíč nebo seed kdekoli na serveru či ve stránce. Server zná jen **adresy** (watch-only).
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
- Pevná adresa = všechny platby klienta jsou na blockchainu veřejně vidět pohromadě. Na adresu klienta se nesmí
  posílat nic jiného (každá příchozí platba se počítá jako platba za okno).
- Rewrites: `POST /profiles/{p}/rewrites {"name":domain,"content":ip}` → vrátí `id`; `DELETE /profiles/{p}/rewrites/{id}`;
  `GET /profiles/{p}/rewrites`. Duplicitní záznam → `200` s chybou `conflict`. Limit 500 na profil.
- **HTTPS:** náhradní stránka se ukáže jen u `http://`. U `https://` prohlížeč dostane cizí certifikát a ukáže chybu
  certifikátu; u domén na HSTS preload (youtube.com, google.com…) nejde obejít. Aplikace prostě selžou. Doména tedy
  bez okna spolehlivě **nefunguje**, ale stránka s adresou se spolehlivě zobrazí jen přes `http://` nebo přímý odkaz.
- Rewrite je pro celý profil: když zaplatí klient A, doména se odemkne všem zařízením na profilu. Doména proto smí
  patřit jen jednomu klientovi na profil.
- `gate_ips` (seznam) obsahuje adresy dosažitelné ze zařízení: LAN IP brány doma a/nebo její Tailscale IP pro zařízení v tailnetu. Víc adres = víc A záznamů téže domény; prohlížeč zkusí další, když první nejde (mimo domov to stojí timeout LAN adresy). Cizí síť se stejnou LAN adresou by mohla odpovědět místo brány – stránka klienta je veřejná, takže jde o nepohodlí, ne o únik. Předpoklad: NextDNS povolí víc rewritů téhož jména (ověřit v Task 9).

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
| **A (zvoleno)** | Statické stránky všude + jeden **Rust démon doma** (RPi/PC) přes Tailscale: hlídá adresy, drží časovače, volá NextDNS, je cílem DNS přepisu a servíruje náhradní stránku | Navazuje na tvůj Rust repo; spolehlivé časovače; klíč nikdy neopustí domácí stroj | Démon musí běžet (systemd); náhradní stránka jen přes http |
| B | Next.js na Vercelu: API routes + Vercel Cron | Vše na jednom místě | Cron jen 1×/den na Hobby → zavření okna by se zpozdilo až o den; klíč v cloudu; zahazuje Rust základ |
| C | Hlídač přímo na zařízení (Tasker poll mempool.space) | Bez serveru | Logika rozházená po telefonech, těžko testovatelné, každé zařízení zvlášť |

Zvoleno **A**. Vercel a GitHub Pages slouží jen jako hosting stejných statických stránek; LAN a Tailscale
servíruje přímo démon. Volitelný stav okna na stránce čte `GET /api/status/{slug}` z démona (přes Tailscale Funnel);
když není dostupný, stránka funguje dál bez něj.

## Zobrazení náhradní stránky přes HTTPS (rozhodnuto: postavit a otestovat všechny tři)

Chyba certifikátu místo stránky je nepřijatelná. Zařízení jsou vlastní, takže:

- **A – vlastní CA na zařízeních:** brána vystavuje certifikáty pro domény klientů podepsané vlastní CA, která má
  Name Constraints jen na tyto domény. CA se jednou nainstaluje do tabletu a telefonu. Funguje v prohlížečích
  (i HSTS domény, protože certifikát je pro zařízení platný); aplikace uživatelské CA ignorují. Nová doména = nová CA.
  CA je dvouúrovňová: `ca init` vygeneruje kořenový klíč jen v paměti, podepíše jím mezilehlou CA se stejnými kritickými
  Name Constraints (povolené jsou domény klientů a nesplnitelné `rfc822Name invalid`, zakázané 0.0.0.0/0 a ::/0)
  a kořenový klíč zahodí. Na disku jsou `ca.crt` (kořen, instaluje se do zařízení), `int.crt` a `int.key`.
  Zbytkové riziko: Name Constraints neomezují Common Name. Starý klient, který při chybějícím SAN kontroluje CN,
  by přijal certifikát s CN mimo domény klientů; všechny dnešní prohlížeče a Android CN ignorují a naše listy mají
  vždy SAN. Neomezené zůstávají i typy jmen URI, directoryName a otherName, které prohlížeče pro TLS server nepoužívají.
- **B – doplněk prohlížeče:** při zavřeném okně přesměruje domény klientů na stránku s adresou. Bez certifikátů,
  jen v prohlížeči s doplňkem (počítač, Firefox na Androidu).
- **C – Tasker na Androidu:** při otevření hlídané aplikace a zavřeném okně otevře stránku s adresou. Pro aplikace.

Uživatel: „Určitě něco fungovat nebude, tak si pak vybereme variantu, která funguje. Otestuj všechny.“
Výsledek je testovací matice zařízení × varianta; volba varianty proběhne po testu.

## Blokovací stránka = naše stránka s BTC adresou (rozhodnuto 2026-12-10)

- Vlastní blokovací stránka NextDNS (Settings → Block Page) **nejde upravit**, adresu na ni nedostaneme.
  Proto pro domény brány NextDNS **neblokuje**, ale **přepisuje** (Rewrites) na `gate_ip`; blokovací stránkou je
  tak stránka brány s BTC adresou, QR kódem a ceníkem.
- Platí jen pro domény klientů brány. Běžné blocklisty (reklamy, trackery) dál řeší NextDNS; jejich Block Page
  doporučeno **vypnout** (jinak chyba certifikátu, pokud není nainstalovaná NextDNS Root CA).
- Domény brány nesmí být zároveň v denylistu ani v blokované kategorii, jinak NextDNS vrátí svou stránku
  místo rewritu. `paygate check-nextdns` to ověří.

## Rozhodnuté body

- Jazyk backendu: Rust (navazuje na `btc-pay-server`); rozpracovaný náčrt ve větvi se přepracuje.
- Adresy: vlastník vloží do konfigurace pro každého klienta jednu příjmovou adresu z libovolné své peněženky (doporučeno nová, nepoužitá adresa; bc1…). Brána ověří formát a síť.
- Ověřování přes Esplora (`https://mempool.space/api`), `min_confirmations` konfigurovatelné, výchozí 1 (0 jen vědomě: nepotvrzenou platbu jde přebít přes RBF).
- Slug klienta je náhodný token (např. `k7f3q9…`), ne jméno – URL nic neprozradí a nejde hádat.

## Ponecháno na implementaci

- Vzhled stránky (jednoduchý, čitelný na telefonu, světlý/tmavý režim).
- Interval dotazování (výchozí 30 s), počet opakování při chybě API.

## Otevřené otázky (nebrání začátku)

- Kdo jsou klienti a které domény přesně. Konfigurace to umí obecně.
- Doplněk na Androidu (Tasker otevře stránku brány místo hlídané aplikace) – zatím mimo plán.
- Ceník (sats za hodinu) a minimální platba.
