//! Variant C: a Tasker project that sends the phone to the gate page while a client's
//! gate is closed and one of the client's apps is opened. Only public URLs and package
//! names go into the XML; no key, no address, no other client.
//!
//! The XML is a schematic approximation of a Tasker project. It has not been checked
//! against a real Tasker export and may not import; the manual build in
//! deploy/tasker/README.md is the reliable path.

use crate::config::Config;
use crate::sitegen::escape;
use anyhow::{bail, Context, Result};

const PAYMENT_TEXT: &str = "Zaplať a odemkni";
/// Tasker's "Continue Task After Error" flag of an action (`se` = stop on error).
const CONTINUE_AFTER_ERROR: &str = "      <se>false</se>\n";
const CONDITION: &str = "%http_data !~ *\"open\":true*";

/// Tasker project XML: profile with an Application context for `apps`, and one task that
/// fetches `status_url`, and when the gate is not open, goes home and shows `page_url`.
/// Blank app entries are dropped; an empty list and control characters are errors.
pub fn project_xml(status_url: &str, page_url: &str, apps: &[String]) -> Result<String> {
    let apps: Vec<&str> = apps
        .iter()
        .map(|app| app.trim())
        .filter(|app| !app.is_empty())
        .collect();
    if apps.is_empty() {
        bail!("tasker: at least one app package is needed");
    }
    for value in apps.iter().copied().chain([status_url, page_url]) {
        ensure_printable(value)?;
    }

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n");
    xml.push_str("<!-- Paygate project. Not checked against a real Tasker export, see deploy/tasker/README.md. -->\n");
    xml.push_str("<TaskerData sr=\"\" dvi=\"1\" tv=\"6.2\">\n");
    xml.push_str("  <Profile sr=\"prof0\">\n");
    xml.push_str("    <id>1</id>\n    <nme>Paygate</nme>\n    <pri>0</pri>\n    <mid0>1</mid0>\n");
    xml.push_str("    <Context sr=\"con0\" name=\"Application\">\n");
    for app in &apps {
        xml.push_str(&format!("      <App>{}</App>\n", escape(app)));
    }
    xml.push_str("    </Context>\n  </Profile>\n");
    xml.push_str("  <Task sr=\"task1\">\n    <id>1</id>\n    <nme>Paygate</nme>\n    <pri>0</pri>\n");
    // Continue after error: an unreachable gate leaves `%http_data` empty, the condition
    // holds and the gate page is shown (fail closed). By default Tasker stops the task
    // on an error, and the app would stay usable.
    let mut request = action("act0", "HTTP Request", &["GET", status_url]);
    request.insert_str(request.len() - "    </Action>\n".len(), CONTINUE_AFTER_ERROR);
    xml.push_str(&request);
    xml.push_str(&action("act1", "If", &[CONDITION]));
    xml.push_str(&action("act2", "Go Home", &[]));
    xml.push_str(&action("act3", "Browse URL", &[page_url]));
    xml.push_str(&action("act4", "Flash", &[PAYMENT_TEXT]));
    xml.push_str(&action("act5", "End If", &[]));
    xml.push_str("  </Task>\n</TaskerData>\n");
    Ok(xml)
}

/// Status and page URLs of a client, built like `/api/client/{slug}` builds `page_url`.
/// An IPv6 gate address is bracketed, as a URL needs.
pub fn client_urls(config: &Config, slug: &str) -> Result<(String, String)> {
    // The error names neither the other clients nor their slugs.
    let client = config.client(slug).context("no client has this slug")?;
    Ok((config.status_url(&client.slug), config.page_url(&client.slug)))
}

/// The project for one client's slug and the given apps.
pub fn project_for_client(config: &Config, slug: &str, apps: &[String]) -> Result<String> {
    let (status_url, page_url) = client_urls(config, slug)?;
    project_xml(&status_url, &page_url, apps)
}

fn action(sr: &str, name: &str, args: &[&str]) -> String {
    let mut out = format!("    <Action sr=\"{sr}\" name=\"{}\">\n", escape(name));
    for (index, arg) in args.iter().enumerate() {
        out.push_str(&format!(
            "      <Str sr=\"arg{index}\">{}</Str>\n",
            escape(arg)
        ));
    }
    out.push_str("    </Action>\n");
    out
}

fn ensure_printable(value: &str) -> Result<()> {
    if value.chars().any(char::is_control) {
        bail!("tasker: a value contains a control character");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quick_xml::events::Event;
    use quick_xml::Reader;

    const EXAMPLE: &str = include_str!("../paygate.example.toml");
    const SLUG: &str = "k7f3q9d2m4x8a1b6";
    const STATUS: &str = "https://gate.example/api/status/k7f3q9d2m4x8a1b6";
    const PAGE: &str = "https://gate.example/k7f3q9d2m4x8a1b6/";
    const YOUTUBE: &str = "com.google.android.youtube";
    const OTHER_SLUG: &str = "otherslug12345";
    const OTHER_CLIENT: &str = "[[clients]]\nslug = \"otherslug12345\"\nlabel = \"Other\"\n\
        address = \"bc1qnjg0jd8228aq7egyzacy8cys3knf9xvrerkf9g\"\n\
        domains = [\"other-test.example\"]\nprice_sats_per_hour = 1000\nmin_sats = 500\n";

    fn load(text: &str) -> Config {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, text.as_bytes()).unwrap();
        Config::load(file.path()).unwrap()
    }

    fn apps(list: &[&str]) -> Vec<String> {
        list.iter().map(|app| app.to_string()).collect()
    }

    fn replaced(text: &str, from: &str, to: &str) -> String {
        assert!(text.contains(from), "{from} is not in the example config");
        text.replace(from, to)
    }

    /// What the checker reads from a project: element names, and the unescaped text of
    /// each element that holds text, with the innermost element name.
    struct Parsed {
        elements: Vec<String>,
        texts: Vec<(String, String)>,
    }

    impl Parsed {
        fn values(&self) -> impl Iterator<Item = &str> {
            self.texts.iter().map(|(_, value)| value.as_str())
        }

        fn app_values(&self) -> Vec<String> {
            self.texts
                .iter()
                .filter(|(name, _)| name == "App")
                .map(|(_, value)| value.clone())
                .collect()
        }

        fn count(&self, name: &str) -> usize {
            self.elements.iter().filter(|e| e == &name).count()
        }
    }

    /// Unescapes the pending text and records it under the innermost open element.
    fn flush(raw: &mut String, stack: &[String], parsed: &mut Parsed) {
        if raw.is_empty() {
            return;
        }
        let value = quick_xml::escape::unescape(raw.as_str())
            .unwrap_or_else(|e| panic!("bad entity in text {raw:?}: {e}"))
            .into_owned();
        raw.clear();
        if value.trim().is_empty() {
            return;
        }
        let inner = stack.last().expect("text outside the root element").clone();
        parsed.texts.push((inner, value));
    }

    /// Fails on anything that is not well-formed: a bad end tag, unclosed elements, text
    /// outside the single root, or an entity that does not unescape (a raw `&`).
    fn parse(xml: &str) -> Parsed {
        let mut reader = Reader::from_str(xml);
        let mut stack: Vec<String> = Vec::new();
        let mut roots = 0;
        let mut raw = String::new();
        let mut parsed = Parsed { elements: Vec::new(), texts: Vec::new() };
        loop {
            let event = reader.read_event().expect("not well-formed");
            // Text and entity references arrive as separate events; join them first.
            if let Event::Text(text) = &event {
                raw.push_str(&text.xml10_content().expect("text is not UTF-8"));
                continue;
            }
            if let Event::GeneralRef(entity) = &event {
                raw.push('&');
                raw.push_str(&entity.decode().expect("entity name is not UTF-8"));
                raw.push(';');
                continue;
            }
            flush(&mut raw, &stack, &mut parsed);
            match event {
                Event::Start(start) => {
                    if stack.is_empty() {
                        roots += 1;
                    }
                    let name = String::from_utf8_lossy(start.name().as_ref()).into_owned();
                    parsed.elements.push(name.clone());
                    stack.push(name);
                }
                Event::Empty(start) => {
                    if stack.is_empty() {
                        roots += 1;
                    }
                    parsed
                        .elements
                        .push(String::from_utf8_lossy(start.name().as_ref()).into_owned());
                }
                Event::End(_) => {
                    stack.pop().expect("end tag without a start tag");
                }
                Event::Eof => break,
                _ => {}
            }
        }
        assert!(stack.is_empty(), "unclosed element: {stack:?}");
        assert_eq!(roots, 1, "expected exactly one root element");
        parsed
    }

    #[test]
    fn checker_rejects_mismatched_tags() {
        let result = std::panic::catch_unwind(|| parse("<a><b></a>"));
        assert!(result.is_err());
    }

    #[test]
    fn checker_rejects_raw_ampersand() {
        let result = std::panic::catch_unwind(|| parse("<a>x & y</a>"));
        assert!(result.is_err());
    }

    #[test]
    fn tasker_xml_is_well_formed() {
        let xml = project_xml(STATUS, PAGE, &apps(&[YOUTUBE])).unwrap();
        let parsed = parse(&xml);
        assert!(parsed.elements.iter().any(|e| e == "TaskerData"));
        assert!(parsed.elements.iter().any(|e| e == "Action"));
    }

    #[test]
    fn tasker_xml_contains_status_and_page_url() {
        let xml = project_xml(STATUS, PAGE, &apps(&[YOUTUBE])).unwrap();
        let parsed = parse(&xml);
        assert!(parsed.values().any(|v| v == STATUS), "status URL missing");
        assert!(parsed.values().any(|v| v == PAGE), "page URL missing");
        assert!(parsed.values().any(|v| v == CONDITION), "condition missing");
        for name in ["HTTP Request", "If", "Go Home", "Browse URL", "Flash", "End If"] {
            assert!(xml.contains(&format!("name=\"{name}\"")), "action {name} missing");
        }
        assert!(parsed.values().any(|v| v == PAYMENT_TEXT), "flash text missing");
    }

    #[test]
    fn tasker_xml_lists_apps() {
        let list = apps(&[
            "com.google.android.youtube",
            "com.google.android.apps.youtube.music",
            "com.example.third",
        ]);
        let xml = project_xml(STATUS, PAGE, &list).unwrap();
        let parsed = parse(&xml);
        assert_eq!(parsed.app_values(), list);
        assert_eq!(parsed.count("App"), list.len());
    }

    #[test]
    fn tasker_xml_escapes_values() {
        let tricky_app = "com.example.app&<b>\"'x";
        let tricky_page = "https://gate.example/page?a=1&b=2";
        let xml = project_xml(STATUS, tricky_page, &apps(&[tricky_app])).unwrap();
        let parsed = parse(&xml);
        assert_eq!(parsed.app_values(), vec![tricky_app.to_string()]);
        assert!(parsed.values().any(|v| v == tricky_page), "page URL changed by escaping");
    }

    #[test]
    fn tasker_no_secrets_in_xml() {
        let cfg = load(EXAMPLE);
        let xml = project_for_client(&cfg, SLUG, &apps(&[YOUTUBE])).unwrap();
        for secret in [
            "NEXTDNS",
            "X-Api-Key",
            "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu",
            "PRIVATE",
            "xprv",
        ] {
            assert!(!xml.contains(secret), "{secret} found in the XML");
        }
        let long_hex = xml.as_bytes().windows(32).any(|w| w.iter().all(u8::is_ascii_hexdigit));
        assert!(!long_hex, "a key-sized hex string is in the XML");
    }

    #[test]
    fn tasker_rejects_empty_app_list() {
        assert!(project_xml(STATUS, PAGE, &apps(&[YOUTUBE])).is_ok());
        assert!(project_xml(STATUS, PAGE, &[]).is_err());
        assert!(project_xml(STATUS, PAGE, &apps(&["  "])).is_err());
        // `--apps ","` splits into two blank entries.
        assert!(project_xml(STATUS, PAGE, &apps(&["", ""])).is_err());
    }

    #[test]
    fn tasker_rejects_control_characters() {
        assert!(project_xml(STATUS, PAGE, &apps(&[YOUTUBE])).is_ok());
        assert!(project_xml(STATUS, PAGE, &apps(&["com.example\u{1}"])).is_err());
        assert!(project_xml(STATUS, "https://gate.example/\n/", &apps(&[YOUTUBE])).is_err());
    }

    #[test]
    fn tasker_urls_follow_public_base_or_gate_ip() {
        let public = replaced(
            EXAMPLE,
            "# public_status_url = \"https://gate.example\"",
            "public_status_url = \"https://gate.example/\"",
        );
        assert_eq!(
            client_urls(&load(&public), SLUG).unwrap(),
            (STATUS.to_string(), PAGE.to_string())
        );
        assert_eq!(
            client_urls(&load(EXAMPLE), SLUG).unwrap(),
            (
                format!("http://192.168.1.10/api/status/{SLUG}"),
                format!("http://192.168.1.10/{SLUG}/"),
            )
        );
        let v6 = replaced(EXAMPLE, "gate_ips = [\"192.168.1.10\"]", "gate_ips = [\"2001:db8::1\", \"192.168.1.10\"]");
        assert_eq!(
            client_urls(&load(&v6), SLUG).unwrap().0,
            format!("http://[2001:db8::1]/api/status/{SLUG}")
        );
    }

    #[test]
    fn tasker_page_url_follows_public_page_url() {
        let text = replaced(
            EXAMPLE,
            "# public_status_url = \"https://gate.example\"",
            "public_status_url = \"https://gate.example\"\npublic_page_url = \"https://pages.example/x\"",
        );
        let (status, page) = client_urls(&load(&text), SLUG).unwrap();
        assert_eq!(status, STATUS);
        assert_eq!(page, format!("https://pages.example/x/{SLUG}/"));
    }

    #[test]
    fn tasker_unknown_slug_lists_nothing() {
        let cfg = load(&format!("{EXAMPLE}\n{OTHER_CLIENT}"));
        assert!(project_for_client(&cfg, SLUG, &apps(&[YOUTUBE])).is_ok());
        let error = project_for_client(&cfg, "slug-unknown00", &apps(&[YOUTUBE]))
            .unwrap_err()
            .to_string();
        assert!(!error.contains(SLUG) && !error.contains(OTHER_SLUG), "{error}");
    }

    #[test]
    fn status_request_continues_after_error() {
        let xml = project_xml(STATUS, PAGE, &apps(&[YOUTUBE])).unwrap();
        let request = xml
            .split("<Action ")
            .find(|a| a.contains("name=\"HTTP Request\""))
            .unwrap();
        assert!(request.contains("<se>false</se>"), "{request}");
        // Only the request: every other action keeps Tasker's default.
        assert_eq!(xml.matches("<se>").count(), 1);
    }
}
