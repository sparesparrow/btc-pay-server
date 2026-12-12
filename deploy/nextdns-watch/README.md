# nextdns-watch

Každých 11 minut stáhne z NextDNS Logs API nové dotazy profilu a uloží stručný přehled (domény, blokace, důvody).
Jen čte, nic v NextDNS nemění. Klíč bere z `NEXTDNS_API_KEY` (soubor `~/.config/secrets/paygate.env`, mód 600),
profil z `NEXTDNS_PROFILE`.

```bash
python3 -m unittest deploy/nextdns-watch/test_nextdns_watch.py
install -Dm755 deploy/nextdns-watch/nextdns_watch.py ~/.local/share/nextdns-watch/nextdns_watch.py
install -Dm644 deploy/nextdns-watch/nextdns-watch.{service,timer} -t ~/.config/systemd/user/
systemctl --user enable --now nextdns-watch.timer
```

Aby časovač běžel i bez přihlášení: `loginctl enable-linger "$USER"`.
