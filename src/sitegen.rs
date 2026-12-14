//! Static pages: one self-contained page per client, plus index and 404.

use crate::config::Config;
use crate::onchain::bip21;
use anyhow::{Context, Result};
use qrcode::render::svg;
use qrcode::QrCode;
use std::path::Path;

/// First receiving address of the public BIP84 test mnemonic; anyone can spend from it.
const TEST_VECTOR_ADDRESS: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";

const CLIENT_HTML: &str = include_str!("../templates/client.html");
const INDEX_HTML: &str = include_str!("../templates/index.html");
const NOT_FOUND_HTML: &str = include_str!("../templates/404.html");
const STYLE_CSS: &str = include_str!("../templates/style.css");
const STATUS_JS: &str = include_str!("../templates/status.js");

/// Writes the whole site into `out`. Every page is self-contained (CSS, JS and QR inline):
/// the client page is served on any path of a foreign domain, where relative links
/// would come back as HTML. `style.css` and `status.js` are written for completeness.
pub fn generate(cfg: &Config, out: &Path) -> Result<()> {
    let style = format!("<style>\n{STYLE_CSS}</style>");
    let script = format!("<script>\n{STATUS_JS}</script>");
    write(out, "style.css", STYLE_CSS)?;
    write(out, "status.js", STATUS_JS)?;
    write(out, ".nojekyll", "")?;
    write(out, "index.html", &render(INDEX_HTML, &[("STYLE", style.clone())]))?;
    write(out, "404.html", &render(NOT_FOUND_HTML, &[("STYLE", style.clone())]))?;

    for client in &cfg.clients {
        let uri = bip21(&client.address);
        let code = QrCode::new(uri.as_bytes())
            .with_context(|| format!("QR code of client {}", client.label))?;
        let svg = code
            .render::<svg::Color>()
            .min_dimensions(240, 240)
            .quiet_zone(true)
            .build();
        // The XML prolog is only valid at the start of a file, not inside HTML.
        let inline_svg = svg.find("<svg").map_or(svg.as_str(), |i| &svg[i..]).trim_end();

        let status_url = cfg
            .public_status_url
            .as_deref()
            .map(|_| cfg.status_url(&client.slug))
            .unwrap_or_default();
        let status_origin = cfg
            .public_status_url
            .as_deref()
            .and_then(origin_of)
            .map_or_else(|| "'none'".to_string(), |origin| escape(&origin));
        // The BIP84 test vector (private key public) must never look like a place to pay.
        let (banner, wallet) = if client.address == TEST_VECTOR_ADDRESS {
            (
                "<p class=\"warn\" role=\"alert\">TESTOVACÍ ADRESA S VEŘEJNÝM KLÍČEM – NIKDY NEPLAŤ</p>"
                    .to_string(),
                String::new(),
            )
        } else {
            (
                String::new(),
                format!("<a class=\"btn primary\" href=\"{}\">Otevřít v peněžence</a>", escape(&uri)),
            )
        };
        let links: String = client
            .links
            .iter()
            .filter(|l| l.url.starts_with("https://") || l.url.starts_with("http://"))
            .map(|l| {
                format!(
                    "<li><a href=\"{}\" rel=\"noopener\">{}</a></li>",
                    escape(&l.url),
                    escape(&l.title)
                )
            })
            .collect();
        let links = if links.is_empty() {
            String::new()
        } else {
            format!("<div class=\"card\"><ul class=\"links\">{links}</ul></div>")
        };
        let page = render(
            CLIENT_HTML,
            &[
                ("TITLE", escape(&client.label)),
                ("STYLE", style.clone()),
                ("SCRIPT", script.clone()),
                ("MIN_SATS", client.min_sats.to_string()),
                ("PRICE", client.price_sats_per_hour.to_string()),
                ("STATUS_URL", escape(&status_url)),
                ("STATUS_ORIGIN", status_origin),
                ("QR", inline_svg.to_string()),
                ("ADDRESS", escape(&client.address)),
                ("BANNER", banner),
                ("WALLET", wallet),
                ("LINKS", links),
            ],
        );
        write(out, &format!("{}/index.html", client.slug), &page)?;
        write(out, &format!("{}/qr.svg", client.slug), &svg)?;
    }
    remove_stale_client_dirs(cfg, out)
}

/// A removed client must stop being published: delete directories of an earlier run (those
/// holding nothing but the generated `index.html` and `qr.svg`) that no client owns any more.
fn remove_stale_client_dirs(cfg: &Config, out: &Path) -> Result<()> {
    for entry in std::fs::read_dir(out).with_context(|| format!("cannot read {}", out.display()))? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        let generated = path.is_dir()
            && path.join("index.html").is_file()
            && path.join("qr.svg").is_file()
            && std::fs::read_dir(&path)?.count() == 2;
        if generated && cfg.client(name).is_none() {
            std::fs::remove_dir_all(&path)
                .with_context(|| format!("cannot remove {}", path.display()))?;
        }
    }
    Ok(())
}

/// `scheme://host[:port]` of an http(s) URL.
fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let valid = matches!(scheme, "http" | "https")
        && !authority.is_empty()
        && !authority.contains(['@', ' ', ';', '\'', '"']);
    valid.then(|| format!("{scheme}://{authority}"))
}

/// One pass over the template, so that a value containing `{{X}}` is never expanded.
fn render(template: &str, values: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(template.len() * 2);
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 2..];
        match tail.find("}}") {
            Some(end) => {
                let name = &tail[..end];
                match values.iter().find(|(key, _)| *key == name) {
                    Some((_, value)) => out.push_str(value),
                    None => {
                        out.push_str("{{");
                        out.push_str(name);
                        out.push_str("}}");
                    }
                }
                rest = &tail[end + 2..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Escapes the five HTML/XML special characters.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn write(out: &Path, relative: &str, content: &str) -> Result<()> {
    let path = out.join(relative);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    std::fs::write(&path, content).with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ChainConfig, Client, Link, Mode, NextDnsConfig};
    use crate::onchain::bip21;
    use std::fs;
    use tempfile::TempDir;

    const ADDR_A: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const ADDR_B: &str = "bc1qnjg0jd8228aq7egyzacy8cys3knf9xvrerkf9g";

    fn client(slug: &str, label: &str, address: &str, domain: &str) -> Client {
        Client {
            slug: slug.into(),
            label: label.into(),
            address: address.into(),
            domains: vec![domain.into()],
            mode: Mode::RewriteToGate,
            price_sats_per_hour: 1000,
            min_sats: 500,
            links: Vec::new(),
            webhook: None,
        }
    }

    fn config(clients: Vec<Client>) -> Config {
        Config {
            listen: "127.0.0.1:0".into(),
            site_dir: "site".into(),
            db_path: "paygate.db".into(),
            tls_dir: "ca".into(),
            public_status_url: None,
            public_page_url: None,
            allowed_origins: Vec::new(),
            chain: ChainConfig::default(),
            nextdns: NextDnsConfig {
                profile: "abc123".into(),
                dry_run: false,
                gate_ips: vec!["192.168.1.10".parse().unwrap()],
            },
            clients,
        }
    }

    fn two() -> Config {
        config(vec![
            client("slug-aaaaaaaa", "Alfa", ADDR_A, "alfa.example"),
            client("slug-bbbbbbbb", "Beta", ADDR_B, "beta.example"),
        ])
    }

    fn built(cfg: &Config) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let out = dir.path().join("site");
        generate(cfg, &out).unwrap();
        (dir, out)
    }

    fn read(out: &Path, file: &str) -> String {
        fs::read_to_string(out.join(file)).unwrap()
    }

    #[test]
    fn writes_expected_files() {
        let (_dir, out) = built(&two());
        for file in [
            "index.html",
            "404.html",
            "style.css",
            "status.js",
            ".nojekyll",
            "slug-aaaaaaaa/index.html",
            "slug-aaaaaaaa/qr.svg",
            "slug-bbbbbbbb/index.html",
            "slug-bbbbbbbb/qr.svg",
        ] {
            assert!(out.join(file).is_file(), "{file}");
        }
        // Running again over an existing site works.
        generate(&two(), &out).unwrap();
    }

    #[test]
    fn removes_pages_of_clients_no_longer_configured() {
        let (_dir, out) = built(&two());
        // Something that is not a generated client directory stays.
        fs::create_dir_all(out.join("assets")).unwrap();
        fs::write(out.join("assets/index.html"), "mine").unwrap();
        fs::create_dir_all(out.join("slug-cccccccc")).unwrap();
        fs::write(out.join("slug-cccccccc/notes.txt"), "mine").unwrap();
        // A client directory of an earlier run.
        fs::create_dir_all(out.join("slug-gone-0000")).unwrap();
        fs::write(out.join("slug-gone-0000/index.html"), "OLD").unwrap();
        fs::write(out.join("slug-gone-0000/qr.svg"), "OLD").unwrap();

        let one = config(vec![client("slug-aaaaaaaa", "Alfa", ADDR_A, "alfa.example")]);
        generate(&one, &out).unwrap();
        assert!(out.join("slug-aaaaaaaa/index.html").is_file());
        assert!(!out.join("slug-bbbbbbbb").exists(), "removed client still published");
        assert!(!out.join("slug-gone-0000").exists());
        assert!(out.join("assets/index.html").is_file());
        assert!(out.join("slug-cccccccc/notes.txt").is_file());
    }

    #[test]
    fn client_page_has_own_address_and_uri() {
        let (_dir, out) = built(&two());
        let page = read(&out, "slug-bbbbbbbb/index.html");
        assert!(page.contains(ADDR_B));
        assert!(page.contains(&format!("href=\"{}\"", bip21(ADDR_B))));
        assert!(page.contains("Beta"));
        assert!(page.contains("1000 sats = 1 hodina, minimum 500 sats"));
        assert!(page.contains("Okno se otevře po zachycení platby, obvykle do minuty."));
        assert!(page.contains("Otevřít v peněžence") && page.contains("Zkopírovat adresu"));
        assert!(page.contains(
            "Doména je zamčená. Pošli aspoň 500 sats na adresu, odemkne se do minuty."
        ));
        assert!(!page.contains("TESTOVACÍ ADRESA"), "banner on a normal address");
    }

    #[test]
    fn test_vector_address_gets_banner_and_no_wallet_button() {
        let (_dir, out) = built(&two());
        let page = read(&out, "slug-aaaaaaaa/index.html"); // ADDR_A, the public test vector
        assert!(page.contains("TESTOVACÍ ADRESA S VEŘEJNÝM KLÍČEM – NIKDY NEPLAŤ"));
        assert!(!page.contains("Otevřít v peněžence"));
        assert!(!page.contains("bitcoin:"), "no payment link for a test vector");
        // The address and the copy button stay, for looking at the page.
        assert!(page.contains(ADDR_A) && page.contains("Zkopírovat adresu"));
        assert!(!page.contains("{{"));
    }

    #[test]
    fn client_page_is_self_contained() {
        let mut cfg = two();
        cfg.public_status_url = Some("https://gate.example".into());
        let (_dir, out) = built(&cfg);
        let page = read(&out, "slug-aaaaaaaa/index.html");
        assert!(page.contains("<style>") && page.contains("<script>") && page.contains("<svg"));
        assert!(!page.contains("<?xml"), "xml prolog inside html");
        for forbidden in ["href=\"style.css", "src=\"status.js", "src=\"qr.svg", "<link", "src=\"http"] {
            assert!(!page.contains(forbidden), "{forbidden}");
        }
        assert!(page.contains("data-url=\"https://gate.example/api/status/slug-aaaaaaaa\""));
        // Without a public status url the status block has nothing to read.
        let (_dir, out) = built(&two());
        assert!(read(&out, "slug-aaaaaaaa/index.html").contains("data-url=\"\""));
    }

    #[test]
    fn client_page_has_csp_limited_to_status_origin() {
        let csp = |origin: &str| {
            format!(
                "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
                 style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:; \
                 connect-src {origin}; base-uri 'none'; form-action 'none'\">"
            )
        };
        let mut cfg = two();
        cfg.public_status_url = Some("https://gate.example:8443/some/path/".into());
        let (_dir, out) = built(&cfg);
        assert!(read(&out, "slug-aaaaaaaa/index.html").contains(&csp("https://gate.example:8443")));
        let (_dir, out) = built(&two());
        let page = read(&out, "slug-aaaaaaaa/index.html");
        assert!(page.contains(&csp("'none'")), "{page}");
        assert!(!page.contains("{{"), "unreplaced placeholder");
    }

    #[test]
    fn client_page_has_no_other_clients() {
        let (_dir, out) = built(&two());
        let page = read(&out, "slug-aaaaaaaa/index.html");
        for other in ["slug-bbbbbbbb", ADDR_B, "Beta", "beta.example"] {
            assert!(!page.contains(other), "{other}");
        }
    }

    #[test]
    fn page_explains_a_payment_that_nextdns_has_not_applied() {
        let (_dir, out) = built(&two());
        let page = read(&out, "slug-aaaaaaaa/index.html");
        assert!(page.contains("Platba přijata, čeká na NextDNS"));
        assert!(page.contains("s.applied"));
    }

    #[test]
    fn index_lists_no_clients() {
        let (_dir, out) = built(&two());
        for file in ["index.html", "404.html", "style.css", "status.js"] {
            let text = read(&out, file);
            for secret in ["slug-aaaaaaaa", "slug-bbbbbbbb", ADDR_A, ADDR_B, "Alfa", "Beta", "alfa.example"] {
                assert!(!text.contains(secret), "{file}: {secret}");
            }
        }
    }

    #[test]
    fn site_never_contains_api_key() {
        std::env::set_var("NEXTDNS_API_KEY", "secret123");
        let (_dir, out) = built(&two());
        let mut stack = vec![out];
        let mut files = 0;
        while let Some(path) = stack.pop() {
            if path.is_dir() {
                stack.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            } else {
                files += 1;
                let bytes = fs::read(&path).unwrap();
                assert!(!String::from_utf8_lossy(&bytes).contains("secret123"), "{path:?}");
            }
        }
        assert!(files >= 9);
    }

    #[test]
    fn qr_svg_is_valid_svg() {
        let (_dir, out) = built(&two());
        let svg = read(&out, "slug-aaaaaaaa/qr.svg");
        assert!(svg.trim_start().starts_with("<?xml") || svg.trim_start().starts_with("<svg"));
        assert!(svg.contains("<svg") && svg.trim_end().ends_with("</svg>"));
        // The same image sits inside the page.
        let page = read(&out, "slug-aaaaaaaa/index.html");
        let body = &svg[svg.find("<svg").unwrap()..];
        assert!(page.contains(body.trim_end()));
        assert_ne!(svg, read(&out, "slug-bbbbbbbb/qr.svg"));
    }

    #[test]
    fn text_is_escaped_and_links_are_http_only() {
        let mut cfg = config(vec![client(
            "slug-aaaaaaaa",
            "<script>alert(1)</script> & \"x\" {{PRICE}}",
            ADDR_A,
            "alfa.example",
        )]);
        cfg.clients[0].links = vec![
            Link { title: "APK <b>".into(), url: "https://dl.example/a.apk?x=1&y=\"2".into() },
            Link { title: "bad".into(), url: "javascript:alert(1)".into() },
        ];
        let (_dir, out) = built(&cfg);
        let page = read(&out, "slug-aaaaaaaa/index.html");
        assert!(!page.contains("<script>alert"), "{page}");
        assert!(page.contains("&lt;script&gt;alert(1)&lt;/script&gt; &amp; &quot;x&quot; {{PRICE}}"));
        assert!(page.contains("href=\"https://dl.example/a.apk?x=1&amp;y=&quot;2\""));
        assert!(page.contains("APK &lt;b&gt;"));
        assert!(!page.contains("javascript:"));
    }
}
