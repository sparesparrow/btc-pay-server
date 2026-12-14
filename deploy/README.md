# Nasazení (domácí stroj, systemd)

```bash
cargo build --release && sudo install -m 755 target/release/paygate /usr/local/bin/paygate
sudo install -m 600 -o root -g root deploy/paygate.env.example /etc/paygate.env   # doplň NEXTDNS_API_KEY
sudo install -m 644 paygate.example.toml /etc/paygate.toml                        # uprav adresu, slug, doménu, gate_ips
sudo install -m 644 deploy/paygate.service /etc/systemd/system/paygate.service
sudo systemctl daemon-reload && sudo systemctl enable --now paygate
systemd-analyze security paygate        # kontrola hardeningu
```

Pravidla: `NEXTDNS_API_KEY` je jen v `/etc/paygate.env` (600). Konfigurace s WIF/xprv/seedem
nebo s `nextdns.api_key` se odmítne při startu. Server drží jen veřejné adresy.
`sudo -u nobody` nic nevidí: `ls -l /etc/paygate.env` musí ukázat `-rw------- root root`.
