# Varianta C – Tasker na Androidu

Blokuje vybrané aplikace (např. YouTube), dokud není okno zaplacené.

## Vygenerování

```
paygate tasker --slug <slug> --apps com.google.android.youtube,com.example.app > deploy/tasker/Paygate.prj.xml
```

Soubor obsahuje jen veřejné adresy brány a názvy balíčků, žádná tajemství.

## Import

1. Pošli `Paygate.prj.xml` na telefon (Join, USB, LAN).
2. V Taskeru dlouze podrž záložku s projekty → **Import** → vyber soubor.
3. Povol Taskeru potřebná oprávnění (zobrazení nad aplikacemi, oznámení).

## Co profil dělá

Profil „Paygate“ se spustí při otevření některé z uvedených aplikací. Úloha
udělá `HTTP GET` na stavovou adresu brány. Pokud odpověď neobsahuje
`"open":true`, přejde na domovskou obrazovku, otevře stránku s platební
adresou a zobrazí „Zaplať a odemkni“. Při otevřeném okně nedělá nic.

## Upozornění

XML je sestavené podle formátu Taskeru a nebylo ověřeno na skutečném Taskeru.
Pokud import selže, vytvoř profil ručně podle popisu výše.
