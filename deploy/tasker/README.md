# Tasker: varianta C (stránka brány v aplikacích na Androidu)

Tasker projekt otevře stránku brány, když uživatel na telefonu spustí vybranou aplikaci
a okno klienta je zavřené. Rozhoduje démon přes `GET /api/status/{slug}`; telefon jen čte odpověď.

**Stav ověření:** XML je dobře utvořené (testy v `src/tasker.rs`). Struktura je jen **schematická
aproximace** projektu Tasker. Nebyla ověřena proti skutečnému exportu z Taskeru, může se neimportovat
a nemusí odpovídat jeho formátu. Spolehlivá cesta je ruční sestavení podle kroků níže.

## Co profil dělá

- Kontext **Application**: seznam balíčků hlídaných aplikací.
- Úloha spuštěná při otevření některé z nich:
  1. `HTTP Request` GET `http://<brána>/api/status/<slug>` (odpověď je v `%http_data`),
  2. `If %http_data !~ *"open":true*`: `Go Home`, `Browse URL` na stránku klienta,
     `Flash "Zaplať a odemkni"`,
  3. `End If`.

**Při chybě se blokuje.** Akce `HTTP Request` má zapnuté „pokračovat po chybě“ (`<se>false</se>`
v XML). Při nedosažitelné bráně je `%http_data` prázdné, podmínka `!~` platí a ukáže se stránka
brány. Bez toho by Tasker úlohu po chybě přerušil a aplikace by zůstala dostupná. Na telefonu
ověř: vypni Wi‑Fi i data, otevři hlídanou aplikaci, musí se ukázat stránka brány (nebo chyba prohlížeče).

## Generování

```
sudo paygate tasker --slug <slug> --apps com.google.android.youtube,com.google.android.apps.youtube.music \
  --config /etc/paygate/paygate.toml --out ~/Paygate.prj.xml
sudo chown "$USER" ~/Paygate.prj.xml
```

- `--config` je skutečná konfigurace (`/etc/paygate/paygate.toml` je `chmod 600`, root, proto `sudo`). `--out` ukazuje mimo repozitář.
- Adresa stránky: `public_page_url`, jinak jako adresa brány níže.
- Výchozí výstup `deploy/tasker/Paygate.prj.xml` je v repu jen vzor z `paygate.example.toml`
  (testovací slug a adresa). Reálný export do repa necommituj; bez `--out` příkaz s jinou konfigurací než `paygate.example.toml` selže.
- Adresa brány (stav): `public_status_url` (koncové `/` se odřízne), jinak `http://<první gate_ips>`.
  IPv6 adresa se uvede v hranatých závorkách.
- Názvy balíčků: `adb shell pm list packages | grep -i youtube`, nebo výběr v Taskeru v kontextu Application.

## Import

Na záložce Projekty dlouze podrž a zvol Import, pak vyber vygenerovaný soubor.

## Ruční sestavení (když import nefunguje)

1. Nový profil, kontext **Application**, přidej balíčky.
2. Nová úloha, například „Paygate“:
   - `HTTP Request`: metoda GET, URL `http://<brána>/api/status/<slug>`. Zapni „pokračovat po chybě“
     (continue after error), aby úloha po chybě nepřestala a přepnutí na stránku brány proběhlo.
     Přesný název volby ověř v aplikaci.
   - `If %http_data !~ *"open":true*`,
   - `Go Home`,
   - `Browse URL`: `http://<brána>/<slug>/`,
   - `Flash`: `Zaplať a odemkni`,
   - `End If`.

## Známá omezení

- **HTTP bez TLS:** adresa brány bez `public_status_url` je `http://`. Novější Androidy mohou
  čistý HTTP blokovat. Pokud `HTTP Request` stránku nedosáhne, nastav `public_status_url` na HTTPS adresu.
- Profil funguje jen na telefonech s Taskerem a jen pro vybrané aplikace.
- Zavření okna řeší démon. Tasker jen čte stav při otevření aplikace.
