# Paygate – doplněk do prohlížeče (varianta B)

Doplněk každých 30 s zeptá brány na `GET {adresa brány}/api/status/{slug}`.
Když je okno zavřené (`open: false`), přesměruje navigaci hlavního rámce na
domény klienta na stránku brány (`page_url`); když je otevřené, pravidla smaže.
Když brána neodpovídá nebo vrátí nesmysl, platí poslední ohlášené okno (`open_until`):
dokud neskončí, zůstane otevřeno; po jeho konci, nebo když doplněk nikdy nic neobdržel,
se použijí pravidla pro zavřený stav.

Nepřesměrovává samotnou stránku brány ani adresu brány (žádná smyčka).
V kódu nejsou žádná tajemství; nastavení (adresa brány, slug) je jen v `storage.local` prohlížeče.

## Oprávnění

`host_permissions` je `<all_urls>`: přesměrování přes `declarativeNetRequest`
je vyžaduje pro libovolné domény klienta. Je to osobní rozbalené rozšíření,
ne pro obchod s doplňky.

## Instalace

Chrome / Chromium: `chrome://extensions` -> zapnout Režim pro vývojáře ->
Načíst rozbalené -> vybrat adresář `extension/`.

Firefox (dočasně): `about:debugging#/runtime/this-firefox` -> Načíst dočasný
doplněk -> vybrat `extension/manifest.json`. Po restartu prohlížeče je třeba znovu.

## Nastavení

Otevři Možnosti doplňku, zadej adresu brány (např. `http://192.168.1.10`) a slug,
klikni na „Načíst domény“ (volá `GET {adresa brány}/api/client/{slug}`) a ulož.

## Test

```
mkdir -p /tmp/pw && cd /tmp/pw && PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm i playwright-core
cd <repo> && NODE_PATH=/tmp/pw/node_modules xvfb-run -a node tests/extension.spec.js
```
