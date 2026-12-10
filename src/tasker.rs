//! Tasker project for app-level gating on Android (variant C).
//! The XML holds only the public status/page URLs and package names, no secrets.

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn str_arg(n: usize, v: &str) -> String {
    format!("<Str sr=\"arg{n}\" ve=\"3\">{}</Str>", esc(v))
}

fn int_arg(n: usize, v: i32) -> String {
    format!("<Int sr=\"arg{n}\" val=\"{v}\"/>")
}

/// Tasker project: profile "Paygate" (context: Application) runs a task that checks
/// the status URL and, unless the window is open, sends the user home to the pay page.
pub fn project_xml(status_url: &str, page_url: &str, apps: &[String]) -> String {
    let mut ctx = String::new();
    for (i, a) in apps.iter().enumerate() {
        ctx.push_str(&format!("<pkg{i}>{}</pkg{i}>", esc(a)));
    }
    let cond = "<ConditionList sr=\"if\"><Condition sr=\"c0\" ve=\"3\"><lhs>%http_data</lhs><op>3</op><rhs>*\"open\":true*</rhs></Condition></ConditionList>";
    // HTTP Request (339): method GET, URL, no headers/body, 15 s timeout.
    let http = format!(
        "<Action sr=\"act0\" ve=\"7\"><code>339</code>{}{}{}{}{}{}{}</Action>",
        int_arg(0, 0),
        str_arg(1, status_url),
        str_arg(2, ""),
        str_arg(3, ""),
        str_arg(4, ""),
        int_arg(5, 15),
        int_arg(6, 0),
    );
    let home = format!(
        "<Action sr=\"act1\" ve=\"7\"><code>3</code>{}{}</Action>",
        int_arg(0, 0),
        cond
    );
    let browse = format!(
        "<Action sr=\"act2\" ve=\"7\"><code>104</code>{}{}</Action>",
        str_arg(0, page_url),
        cond
    );
    let flash = format!(
        "<Action sr=\"act3\" ve=\"7\"><code>548</code>{}{}{}</Action>",
        str_arg(0, "Zaplať a odemkni"),
        int_arg(1, 0),
        cond
    );
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<TaskerData sr=\"\" dvi=\"1\" tv=\"6.3.13\">\n\
<Project sr=\"proj0\" ve=\"2\"><name>Paygate</name><pids>10</pids><tids>20</tids></Project>\n\
<Profile sr=\"prof10\" ve=\"2\"><id>10</id><mid0>20</mid0><nme>Paygate</nme><App sr=\"con0\">{ctx}</App></Profile>\n\
<Task sr=\"task20\"><id>20</id><nme>Paygate check</nme>{http}{home}{browse}{flash}</Task>\n\
</TaskerData>\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apps() -> Vec<String> {
        vec![
            "com.google.android.youtube".into(),
            "com.example.other".into(),
        ]
    }
    const S: &str = "http://192.168.1.10/api/status/abc123";
    const P: &str = "http://192.168.1.10/abc123/";

    #[test]
    fn tasker_xml_is_well_formed() {
        let xml = project_xml(S, P, &apps());
        let mut r = quick_xml::Reader::from_str(&xml);
        let mut n = 0;
        loop {
            match r.read_event().expect("well-formed xml") {
                quick_xml::events::Event::Eof => break,
                _ => n += 1,
            }
        }
        assert!(n > 0);
    }

    #[test]
    fn tasker_xml_contains_status_and_page_url() {
        let xml = project_xml(S, P, &apps());
        assert!(xml.contains(S));
        assert!(xml.contains(P));
        assert!(xml.contains("Zaplať a odemkni"));
    }

    #[test]
    fn tasker_xml_lists_apps() {
        let xml = project_xml(S, P, &apps());
        assert!(xml.contains("com.google.android.youtube"));
        assert!(xml.contains("com.example.other"));
    }

    #[test]
    fn tasker_xml_escapes_input() {
        let xml = project_xml("http://x/?a=1&b=2", P, &["a<b".into()]);
        assert!(xml.contains("a=1&amp;b=2"));
        assert!(xml.contains("a&lt;b"));
    }
}
