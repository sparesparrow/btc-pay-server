use std::path::Path;

use anyhow::{Context, Result};

use crate::config::{Client, Config};

const CLIENT_HTML: &str = include_str!("../templates/client.html");
const INDEX_HTML: &str = include_str!("../templates/index.html");
const NOT_FOUND_HTML: &str = include_str!("../templates/404.html");
const STYLE_CSS: &str = include_str!("../templates/style.css");
const STATUS_JS: &str = include_str!("../templates/status.js");

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn qr_svg(uri: &str) -> Result<String> {
    let code = qrcode::QrCode::new(uri.as_bytes()).context("cannot build QR code")?;
    Ok(code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(256, 256)
        .build())
}

/// Only http(s) links are allowed on a page; anything else is dropped.
fn links_html(c: &Client) -> String {
    let items: Vec<String> = c
        .links
        .iter()
        .filter(|l| l.url.starts_with("https://") || l.url.starts_with("http://"))
        .map(|l| {
            format!(
                "<li><a href=\"{}\" rel=\"noopener\">{}</a></li>",
                esc(&l.url),
                esc(&l.title)
            )
        })
        .collect();
    if items.is_empty() {
        String::new()
    } else {
        format!(
            "<section class=\"card\"><ul>{}</ul></section>",
            items.join("\n")
        )
    }
}

fn client_page(cfg: &Config, c: &Client, qr: &str) -> String {
    // CSS and JS are inlined: the page is served on any path of a gated domain,
    // so relative or absolute asset URLs would not resolve there.
    let status_url = cfg.public_status_url.as_deref().unwrap_or("");
    CLIENT_HTML
        .replace("{{LABEL}}", &esc(&c.label))
        .replace("{{ADDRESS}}", &esc(&c.address))
        .replace("{{URI}}", &esc(&format!("bitcoin:{}", c.address)))
        .replace("{{PRICE}}", &c.price_sats_per_hour.to_string())
        .replace("{{MIN}}", &c.min_sats.to_string())
        .replace("{{LINKS}}", &links_html(c))
        .replace("{{STATUS_URL}}", &esc(status_url))
        .replace("{{SLUG}}", &esc(&c.slug))
        .replace("{{QR}}", qr)
        .replace("{{STYLE}}", STYLE_CSS)
        .replace("{{SCRIPT}}", STATUS_JS)
}

pub fn generate(cfg: &Config, out: &Path) -> Result<()> {
    std::fs::create_dir_all(out).with_context(|| format!("cannot create {}", out.display()))?;
    let write = |p: &Path, s: &str| {
        std::fs::write(p, s).with_context(|| format!("cannot write {}", p.display()))
    };
    // Inline CSS: 404.html is served at arbitrary depths and the site may live
    // under a repo subpath (GitHub Pages), so no absolute asset URLs.
    write(
        &out.join("index.html"),
        &INDEX_HTML.replace("{{STYLE}}", STYLE_CSS),
    )?;
    write(
        &out.join("404.html"),
        &NOT_FOUND_HTML.replace("{{STYLE}}", STYLE_CSS),
    )?;
    write(&out.join("style.css"), STYLE_CSS)?;
    write(&out.join("status.js"), STATUS_JS)?;
    write(&out.join(".nojekyll"), "")?;
    for c in &cfg.clients {
        let dir = out.join(&c.slug);
        std::fs::create_dir_all(&dir)?;
        let qr = qr_svg(&format!("bitcoin:{}", c.address))?;
        write(&dir.join("qr.svg"), &qr)?;
        write(&dir.join("index.html"), &client_page(cfg, c, &qr))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const ADDR2: &str = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";

    fn cfg() -> Config {
        let text = format!(
            r#"
[chain]
network = "bitcoin"
[nextdns]
gate_ip = "192.168.1.10"

[[clients]]
slug = "slugaaaaaaaa1"
label = "Alfa <b>"
address = "{ADDR}"
domains = ["a.example"]
price_sats_per_hour = 1000
min_sats = 500
links = [{{ title = "APK", url = "https://apk.example/x" }}]

[[clients]]
slug = "slugbbbbbbbb2"
label = "Bravo"
address = "{ADDR2}"
domains = ["b.example"]
price_sats_per_hour = 2000
min_sats = 700
"#
        );
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.toml");
        std::fs::write(&p, text).unwrap();
        Config::load(&p).unwrap()
    }

    fn read(p: &Path) -> String {
        std::fs::read_to_string(p).unwrap()
    }

    #[test]
    fn client_page_has_own_address_and_uri() {
        let out = tempfile::tempdir().unwrap();
        generate(&cfg(), out.path()).unwrap();
        let h = read(&out.path().join("slugaaaaaaaa1/index.html"));
        assert!(h.contains(ADDR));
        assert!(h.contains(&format!("bitcoin:{ADDR}")));
        assert!(!h.contains("amount="));
        assert!(h.contains("1000 sats = 1 hodina, minimum 500 sats"));
        assert!(h.contains("Okno se otevře po zachycení platby, obvykle do minuty."));
        assert!(h.contains("Otevřít v peněžence"));
        assert!(h.contains("https://apk.example/x"));
        assert!(h.contains("Alfa &lt;b&gt;"));
        assert!(!h.contains("<b>"));
        assert!(out.path().join(".nojekyll").exists());
        assert!(out.path().join("status.js").exists());
        assert!(out.path().join("style.css").exists());
    }

    #[test]
    fn client_page_has_no_other_clients() {
        let out = tempfile::tempdir().unwrap();
        generate(&cfg(), out.path()).unwrap();
        let h = read(&out.path().join("slugaaaaaaaa1/index.html"));
        assert!(!h.contains("slugbbbbbbbb2"));
        assert!(!h.contains(ADDR2));
        assert!(!h.contains("Bravo"));
        assert!(!h.contains("b.example"));
    }

    #[test]
    fn index_lists_no_clients() {
        let out = tempfile::tempdir().unwrap();
        generate(&cfg(), out.path()).unwrap();
        for f in ["index.html", "404.html"] {
            let h = read(&out.path().join(f));
            for needle in [
                "slugaaaaaaaa1",
                "slugbbbbbbbb2",
                ADDR,
                ADDR2,
                "Alfa",
                "Bravo",
            ] {
                assert!(!h.contains(needle), "{f} leaks {needle}");
            }
        }
    }

    fn walk(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, files);
            } else {
                files.push(p);
            }
        }
    }

    #[test]
    fn site_never_contains_api_key() {
        std::env::set_var("NEXTDNS_API_KEY", "secret123");
        let mut c = cfg();
        c.public_status_url = Some("https://status.example".into());
        let out = tempfile::tempdir().unwrap();
        generate(&c, out.path()).unwrap();
        let mut files = Vec::new();
        walk(out.path(), &mut files);
        assert!(files.len() >= 7);
        for f in files {
            assert!(!read(&f).contains("secret123"), "{} leaks key", f.display());
        }
    }

    #[test]
    fn copy_button_has_http_fallback() {
        let dir = tempfile::tempdir().unwrap();
        generate(&cfg(), dir.path()).unwrap();
        let page = read(&dir.path().join("slugaaaaaaaa1/index.html"));
        assert!(page.contains("execCommand(\"copy\")"));
        assert!(page.contains("isSecureContext"));
    }

    #[test]
    fn index_and_404_have_no_absolute_asset_paths() {
        let out = tempfile::tempdir().unwrap();
        generate(&cfg(), out.path()).unwrap();
        for f in ["index.html", "404.html"] {
            let h = read(&out.path().join(f));
            assert!(!h.contains("href=\"/"), "{f} has absolute href");
            assert!(!h.contains("src=\"/"), "{f} has absolute src");
            assert!(h.contains("<style>"), "{f} lacks inline style");
            assert!(!h.contains("{{"), "{f} has unreplaced placeholder");
        }
    }

    #[test]
    fn qr_svg_is_valid_svg() {
        let out = tempfile::tempdir().unwrap();
        generate(&cfg(), out.path()).unwrap();
        let s = read(&out.path().join("slugaaaaaaaa1/qr.svg"));
        assert!(s.contains("<svg") && s.trim_end().ends_with("</svg>"));
    }

    #[test]
    fn status_url_only_when_configured() {
        let mut c = cfg();
        c.public_status_url = Some("https://status.example".into());
        let out = tempfile::tempdir().unwrap();
        generate(&c, out.path()).unwrap();
        let h = read(&out.path().join("slugaaaaaaaa1/index.html"));
        assert!(h.contains("data-status-url=\"https://status.example\""));
        let out2 = tempfile::tempdir().unwrap();
        generate(&cfg(), out2.path()).unwrap();
        let h2 = read(&out2.path().join("slugaaaaaaaa1/index.html"));
        assert!(h2.contains("data-status-url=\"\""));
    }
}
