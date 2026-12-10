# Orchestrátor BTC paygate (hlavní session, Opus)

Tenhle soubor je prompt pro hlavní session Claude Code. Agenti jsou definovaní v `.claude/agents/`:

| Agent | Model | Na co |
|---|---|---|
| `paygate-implementer` | Sonnet | logicky náročné úlohy |
| `paygate-helper` | Haiku | mechanické úlohy, ověřovací běhy, zápis matice |
| `paygate-reviewer` | Opus | nezávislá kontrola každé úlohy a celé větve |

## Prompt pro spuštění

Vlož do Claude Code (model Opus) v kořeni repa na větvi `paygate-nextdns`:

```
Jsi orchestrátor. Přečti docs/agents/orchestrator.md, spec
docs/superpowers/specs/2026-12-10-btc-paygate-design.md a plán
docs/superpowers/plans/2026-12-10-btc-paygate.md. Řiď se postupem
superpowers:subagent-driven-development, ale implementátory a reviewera ber
z .claude/agents/ podle tabulky přiřazení v orchestrator.md. Sám neimplementuj,
jen připravuj zadání, hodnoť a veď skóre v docs/agents/scorecard.md. Úlohy 9 a 10
(nasazení, testovací matice, notifikace) dělej sám. Hesla nikdy nezadávej,
o klíče a adresu si řekni.
```

## Přiřazení úloh

| Úloha | Agent | Proč |
|---|---|---|
| 1 Konfigurace a CLI | implementer (Sonnet) | validace, normalizace domén, odmítání privátních klíčů |
| 2 On-chain příjem | implementer (Sonnet) | parsování Esplory, potvrzení |
| 3 Ledger a kredit | implementer (Sonnet) | transakce v SQLite, idempotence |
| 4 NextDNS klient | implementer (Sonnet) | rewrity, idempotence, nemazat cizí |
| 5 Watcher | implementer (Sonnet) | souběh plateb a zavírání |
| 6 Generátor stránek | helper (Haiku) | šablony a escapování; při 2× BLOCKED → Sonnet |
| 7 HTTP server | implementer (Sonnet) | směrování podle Host, CORS |
| 7b Vlastní CA | implementer (Sonnet) | kryptografie, Name Constraints |
| 7c Doplněk prohlížeče | implementer (Sonnet) | MV3 + Playwright |
| 7d Tasker XML | helper (Haiku) | generování XML |
| 8 Nasazovací soubory | helper (Haiku) | workflow, systemd, README |
| 9–10 Nasazení a test | orchestrátor sám | potřebuje uživatele, tajemství a zařízení |

Ověřovací běhy (`cargo test`, `clippy`, kontrola `site/` na tajemství) před každým review může dělat helper.

## Smyčka pro každou úlohu

1. **Připrav task brief** (to je tvoje hlavní práce, implementátor nic jiného nevidí):
   ```
   ÚLOHA: <číslo a název z plánu>
   BASE: <git rev-parse HEAD před úlohou>
   SOUBORY: <z plánu>
   INTERFACES – Consumes: <přesné signatury z dřívějších úloh, jak SKUTEČNĚ existují v kódu (ověř grepem)>
   INTERFACES – Produces: <z plánu>
   TESTY: <jména a aserce z plánu>
   GLOBAL CONSTRAINTS: <jen řádky relevantní pro úlohu, doslovně>
   REVIEW FOCUS PRO TUTO ÚLOHU: <řádky z plánu>
   POZNÁMKY Z PŘEDCHOZÍCH ÚLOH: <rozhodnutí implementátorů, která se úlohy týkají>
   ```
2. **Dispatch** agenta podle tabulky a předej mu brief.
3. **Report:** `BLOCKED` → odpověz na otázku nebo uprav brief a pošli znovu (max. 2×). Pak eskaluj: Haiku → Sonnet → orchestrátor sám (zapiš do skóre).
4. **Review:** dispatch `paygate-reviewer` s číslem úlohy, `BASE..HEAD` a reportem.
5. `CHANGES_REQUESTED` → nový brief jen s nálezy pro stejného implementátora. Po 2 kolech bez APPROVE eskaluj.
6. `APPROVE` → `git push`, zapiš řádek do skóre, další úloha.

## Skóre (`docs/agents/scorecard.md`)

Po každé úloze přidej řádek:

| Úloha | Agent/model | Pokusy | Review kola | Testy | Skóre review (shoda/testy/bezp./kvalita) | Eskalace | Poznámka |
|---|---|---|---|---|---|---|---|

Na konci připiš shrnutí: který model zvládl které typy úloh na první pokus, kde byly nejčastější nálezy a co příště přiřadit jinak.

## Konec

1. `paygate-reviewer` nad celou větví (`<první BASE>..HEAD`).
2. Úlohy 9 a 10 podle plánu, včetně testovací matice všech tří variant a notifikací na telefon.
3. PR `paygate-nextdns → main` se shrnutím, odkazem na `docs/agents/scorecard.md` a `docs/test-matrix-2026-12.md`.
