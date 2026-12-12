//! HTTP: the status API and the static site, with the gate page on client domains.

use crate::config::Config;
use crate::ledger::Ledger;
use actix_cors::Cors;
use actix_files::NamedFile;
use actix_web::body::MessageBody;
use actix_web::dev::{ServiceFactory, ServiceRequest, ServiceResponse};
use actix_web::http::header::{CACHE_CONTROL, HOST};
use actix_web::http::StatusCode;
use actix_web::{web, App, Error, HttpRequest, HttpResponse, Responder};
use chrono::{SecondsFormat, Utc};
use serde_json::json;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

struct State {
    ledger: Arc<Ledger>,
    cfg: Arc<Config>,
}

/// The status API, `GET /api/client/{slug}` and the static site. A request whose `Host`
/// belongs to a client gets that client's page on any path and method.
pub fn app(
    ledger: Arc<Ledger>,
    cfg: Arc<Config>,
) -> App<
    impl ServiceFactory<
        ServiceRequest,
        Config = (),
        Response = ServiceResponse<impl MessageBody>,
        Error = Error,
        InitError = (),
    >,
> {
    let origins = cfg.clone();
    let cors = Cors::default()
        .allowed_methods(["GET"])
        // A foreign origin simply gets no CORS headers; it is not an error.
        .block_on_origin_mismatch(false)
        .allowed_origin_fn(move |origin, _| {
            origin
                .to_str()
                .is_ok_and(|origin| origin_allowed(&origins, origin))
        });
    App::new()
        .app_data(web::Data::new(State { ledger, cfg }))
        .wrap(cors)
        .route("/api/status/{slug}", web::get().to(status))
        .route("/api/client/{slug}", web::get().to(client_info))
        .default_service(web::to(site))
}

/// Configured origins, and `http(s)://` of a client domain or its subdomain.
fn origin_allowed(cfg: &Config, origin: &str) -> bool {
    if cfg
        .allowed_origins
        .iter()
        .any(|allowed| allowed.trim_end_matches('/') == origin)
    {
        return true;
    }
    origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .is_some_and(|host| !host.contains(['/', '@']) && cfg.client_for_host(host).is_some())
}

fn json_response(status: StatusCode, body: serde_json::Value) -> HttpResponse {
    HttpResponse::build(status)
        .insert_header((CACHE_CONTROL, "no-store"))
        .json(body)
}

async fn status(state: web::Data<State>, slug: web::Path<String>) -> HttpResponse {
    let slug = slug.into_inner();
    if !state.cfg.clients.iter().any(|c| c.slug == slug) {
        return HttpResponse::NotFound().finish();
    }
    match state.ledger.status(&slug, Utc::now()) {
        Ok(status) => json_response(
            StatusCode::OK,
            json!({
                "open": status.open,
                "open_until": status.open_until.map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true)),
                "applied": status.applied,
            }),
        ),
        Err(e) => {
            log::error!("status of {slug}: {e:#}");
            HttpResponse::InternalServerError().finish()
        }
    }
}

/// Only the client's own domains and page address, so the extension needs no other data.
async fn client_info(state: web::Data<State>, slug: web::Path<String>) -> HttpResponse {
    let slug = slug.into_inner();
    let Some(client) = state.cfg.clients.iter().find(|c| c.slug == slug) else {
        return HttpResponse::NotFound().finish();
    };
    json_response(
        StatusCode::OK,
        json!({"domains": client.domains, "page_url": state.cfg.page_url(&slug)}),
    )
}

async fn site(req: HttpRequest, state: web::Data<State>) -> HttpResponse {
    let root = &state.cfg.site_dir;
    // HTTP/2 sends `:authority` instead of `Host`; the URI carries it then.
    let host = req
        .headers()
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()));
    if let Some(client) = host.and_then(|host| state.cfg.client_for_host(host)) {
        // Never cached, never conditional: after payment the same address must show the
        // real site, so no ETag, Last-Modified or Range is honoured or issued.
        let page = root.join(&client.slug).join("index.html");
        return match tokio::fs::read(&page).await {
            Ok(bytes) => HttpResponse::Ok()
                .content_type("text/html; charset=utf-8")
                .insert_header((CACHE_CONTROL, "no-store"))
                .body(bytes),
            Err(_) => HttpResponse::ServiceUnavailable().body("site not generated"),
        };
    }
    if let Some(path) = safe_path(root, req.uri().path()) {
        if let Some(response) = serve(&req, &path, None).await {
            return response;
        }
    }
    serve(&req, &root.join("404.html"), Some(StatusCode::NOT_FOUND))
        .await
        .unwrap_or_else(|| HttpResponse::NotFound().body("not found"))
}

/// `root` joined with the request path; `None` for anything leaving `root`.
fn safe_path(root: &Path, request_path: &str) -> Option<PathBuf> {
    // Percent escapes are never needed by the generated site, and `%2e%2e` must not pass.
    if request_path.contains(['%', '\\', '\0']) {
        return None;
    }
    let mut path = root.to_path_buf();
    for component in Path::new(request_path.trim_start_matches('/')).components() {
        match component {
            Component::Normal(part) => path.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if path.is_dir() {
        path.push("index.html");
    }
    // Key material and the ledger are never served, wherever they were placed.
    let secret = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ["key", "db", "pem"].iter().any(|s| e.eq_ignore_ascii_case(s)));
    if secret {
        return None;
    }
    Some(path)
}

/// The file as `NamedFile` answers it (ETag, ranges, 304), with the status only changed
/// where the file itself is served as an error page.
async fn serve(req: &HttpRequest, path: &Path, status: Option<StatusCode>) -> Option<HttpResponse> {
    let file = NamedFile::open_async(path).await.ok()?;
    Some(match status {
        Some(status) => file.customize().with_status(status).respond_to(req).map_into_boxed_body(),
        None => file.into_response(req),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ChainConfig, Client, Mode, NextDnsConfig};
    use crate::onchain::Incoming;
    use actix_web::http::header;
    use actix_web::test::{call_service, init_service, read_body, TestRequest};
    use chrono::{Duration, Utc};
    use tempfile::TempDir;

    const ADDR_A: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const ADDR_B: &str = "bc1qnjg0jd8228aq7egyzacy8cys3knf9xvrerkf9g";

    struct Rig {
        dir: TempDir,
        ledger: Arc<Ledger>,
        cfg: Arc<Config>,
    }

    fn client(slug: &str, address: &str, domain: &str) -> Client {
        Client {
            slug: slug.into(),
            label: "Test".into(),
            address: address.into(),
            domains: vec![domain.into()],
            mode: Mode::RewriteToGate,
            price_sats_per_hour: 1000,
            min_sats: 500,
            links: Vec::new(),
            webhook: None,
        }
    }

    fn rig_with(edit: impl FnOnce(&mut Config)) -> Rig {
        let dir = TempDir::new().unwrap();
        let site = dir.path().join("site");
        for (slug, page) in [("slug-aaaaaaaa", "PAGE-A"), ("slug-bbbbbbbb", "PAGE-B")] {
            std::fs::create_dir_all(site.join(slug)).unwrap();
            std::fs::write(site.join(slug).join("index.html"), page).unwrap();
        }
        std::fs::write(site.join("index.html"), "INDEX").unwrap();
        std::fs::write(site.join("404.html"), "NOT-FOUND").unwrap();
        std::fs::write(site.join("style.css"), "CSS").unwrap();
        let mut cfg = Config {
            listen: "127.0.0.1:0".into(),
            site_dir: site,
            db_path: dir.path().join("paygate.db"),
            tls_dir: "ca".into(),
            public_status_url: None,
            public_page_url: None,
            allowed_origins: vec!["https://gate.example".into()],
            chain: ChainConfig::default(),
            nextdns: NextDnsConfig {
                profile: "abc123".into(),
                dry_run: false,
                gate_ip: "192.168.1.10".parse().unwrap(),
            },
            clients: vec![
                client("slug-aaaaaaaa", ADDR_A, "alfa.example"),
                client("slug-bbbbbbbb", ADDR_B, "beta.example"),
            ],
        };
        edit(&mut cfg);
        let ledger = Arc::new(Ledger::open(&cfg.db_path).unwrap());
        Rig {
            dir,
            ledger,
            cfg: Arc::new(cfg),
        }
    }

    fn rig() -> Rig {
        rig_with(|_| {})
    }

    fn get(host: &str, path: &str) -> TestRequest {
        TestRequest::get()
            .uri(path)
            .insert_header((header::HOST, host))
    }

    async fn body_of(
        response: ServiceResponse<impl MessageBody>,
    ) -> (actix_web::http::StatusCode, actix_web::http::header::HeaderMap, String) {
        let status = response.status();
        let headers = response.headers().clone();
        let body = read_body(response).await;
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    macro_rules! fetch {
        ($rig:expr, $request:expr) => {{
            let app = init_service(app($rig.ledger.clone(), $rig.cfg.clone())).await;
            body_of(call_service(&app, $request.to_request()).await).await
        }};
    }

    #[actix_web::test]
    async fn gated_host_any_path_shows_client_page() {
        let rig = rig();
        for path in ["/", "/watch?v=1", "/a/b/c.js", "/style.css", "/api/other", "/slug-bbbbbbbb/"] {
            let (status, _, body) = fetch!(rig, get("alfa.example", path));
            assert_eq!(status, 200, "{path}");
            assert_eq!(body, "PAGE-A", "{path}");
        }
        // Subdomain of the client's domain.
        let (status, _, body) = fetch!(rig, get("www.Beta.example.", "/x"));
        assert_eq!((status.as_u16(), body.as_str()), (200, "PAGE-B"));
        // Other methods as well: the browser may POST to the blocked site.
        let (status, _, body) = fetch!(rig, TestRequest::post().uri("/x").insert_header((header::HOST, "alfa.example")));
        assert_eq!((status.as_u16(), body.as_str()), (200, "PAGE-A"));
    }

    #[actix_web::test]
    async fn h2_request_without_host_routes_by_authority() {
        let rig = rig();
        let (status, _, body) = fetch!(
            rig,
            TestRequest::default()
                .version(actix_web::http::Version::HTTP_2)
                .uri("https://alfa.example/x")
        );
        assert_eq!((status.as_u16(), body.as_str()), (200, "PAGE-A"));
    }

    #[actix_web::test]
    async fn host_with_port_routes_to_client() {
        let rig = rig();
        let (status, _, body) = fetch!(rig, get("alfa.example:8080", "/anything"));
        assert_eq!((status.as_u16(), body.as_str()), (200, "PAGE-A"));
        let (_, _, body) = fetch!(rig, get("notalfa.example:80", "/"));
        assert_eq!(body, "INDEX");
    }

    #[actix_web::test]
    async fn gated_page_is_no_store() {
        let rig = rig();
        let (_, headers, _) = fetch!(rig, get("alfa.example", "/"));
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert!(headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html"));
    }

    #[actix_web::test]
    async fn serves_client_page() {
        let rig = rig();
        let (status, _, body) = fetch!(rig, get("gate.example", "/slug-aaaaaaaa/"));
        assert_eq!((status.as_u16(), body.as_str()), (200, "PAGE-A"));
        let (_, _, body) = fetch!(rig, get("gate.example", "/slug-bbbbbbbb/index.html"));
        assert_eq!(body, "PAGE-B");
        let (_, _, body) = fetch!(rig, get("gate.example", "/"));
        assert_eq!(body, "INDEX");
        let (_, _, body) = fetch!(rig, get("gate.example", "/style.css"));
        assert_eq!(body, "CSS");
        let (status, _, body) = fetch!(rig, get("gate.example", "/nope"));
        assert_eq!((status.as_u16(), body.as_str()), (404, "NOT-FOUND"));
        // No way out of the site directory.
        std::fs::write(rig.dir.path().join("secret.txt"), "SECRET").unwrap();
        for path in ["/../secret.txt", "/%2e%2e/secret.txt", "/slug-aaaaaaaa/../../secret.txt", "//etc/passwd"] {
            let (status, _, body) = fetch!(rig, get("gate.example", path));
            assert_ne!(body, "SECRET", "{path}");
            assert_eq!(status, 404, "{path}");
        }
    }

    #[actix_web::test]
    async fn safe_path_refuses_key_and_db() {
        let rig = rig();
        let site = rig.cfg.site_dir.clone();
        for name in ["int.key", "paygate.db", "ca.pem", "X.KEY"] {
            std::fs::write(site.join(name), "SECRET").unwrap();
            let (status, _, body) = fetch!(rig, get("gate.example", &format!("/{name}")));
            assert_eq!((status.as_u16(), body.as_str()), (404, "NOT-FOUND"), "{name}");
        }
        assert!(safe_path(&site, "/a/int.key").is_none());
        assert!(safe_path(&site, "/style.css").is_some());
    }

    #[actix_web::test]
    async fn status_open_and_closed() {
        let rig = rig();
        let (status, _, body) = fetch!(rig, get("gate.example", "/api/status/slug-aaaaaaaa"));
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json, serde_json::json!({"open": false, "open_until": null, "applied": false}));

        let now = Utc::now();
        let payment = Incoming { txid: "t1".into(), sats: 1000, confirmations: 0, spends: vec![] };
        let until = rig.ledger.record_payment("slug-aaaaaaaa", &payment, 60, now).unwrap().unwrap();
        let (_, headers, body) = fetch!(rig, get("gate.example", "/api/status/slug-aaaaaaaa"));
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["open"], true);
        // Paid, but NextDNS is not changed yet.
        assert_eq!(json["applied"], false);
        rig.ledger.set_applied("slug-aaaaaaaa", true).unwrap();
        let (_, _, body) = fetch!(rig, get("gate.example", "/api/status/slug-aaaaaaaa"));
        let applied: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(applied["applied"], true);
        let stated = chrono::DateTime::parse_from_rfc3339(json["open_until"].as_str().unwrap()).unwrap();
        assert_eq!(stated.timestamp(), until.timestamp());
        assert!(until > now + Duration::minutes(59));
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        // The other client is untouched.
        let (_, _, body) = fetch!(rig, get("gate.example", "/api/status/slug-bbbbbbbb"));
        assert!(body.contains("false"), "{body}");
        // The API also answers on a gated host.
        let (_, _, body) = fetch!(rig, get("alfa.example", "/api/status/slug-aaaaaaaa"));
        assert!(body.contains("\"open\":true"), "{body}");
    }

    #[actix_web::test]
    async fn status_unknown_slug_404() {
        let rig = rig();
        let (status, _, body) = fetch!(rig, get("gate.example", "/api/status/slug-unknown00"));
        assert_eq!(status, 404);
        assert!(!body.contains("open"), "{body}");
    }

    #[actix_web::test]
    async fn client_endpoint_returns_domains_only_own() {
        let rig = rig_with(|cfg| {
            cfg.clients[0].domains.push("alfa2.example".into());
            cfg.public_status_url = Some("https://gate.example/".into());
        });
        let (status, _, body) = fetch!(rig, get("gate.example", "/api/client/slug-aaaaaaaa"));
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "domains": ["alfa.example", "alfa2.example"],
                "page_url": "https://gate.example/slug-aaaaaaaa/"
            })
        );
        assert!(!body.contains("beta.example") && !body.contains("slug-bbbbbbbb"), "{body}");

        let rig = self::rig();
        let (_, _, body) = fetch!(rig, get("gate.example", "/api/client/slug-bbbbbbbb"));
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["page_url"], "http://192.168.1.10/slug-bbbbbbbb/");
        assert_eq!(json["domains"], serde_json::json!(["beta.example"]));
        let (status, _, _) = fetch!(rig, get("gate.example", "/api/client/slug-unknown00"));
        assert_eq!(status, 404);
    }

    #[actix_web::test]
    async fn client_endpoint_uses_public_page_url() {
        let rig = rig_with(|cfg| {
            cfg.public_status_url = Some("https://gate.example".into());
            cfg.public_page_url = Some("https://pages.example/paygate/".into());
        });
        let (_, _, body) = fetch!(rig, get("gate.example", "/api/client/slug-aaaaaaaa"));
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["page_url"], "https://pages.example/paygate/slug-aaaaaaaa/");
    }

    #[actix_web::test]
    async fn client_endpoint_brackets_an_ipv6_gate_address() {
        let rig = rig_with(|cfg| cfg.nextdns.gate_ip = "fd00::1".parse().unwrap());
        let (_, _, body) = fetch!(rig, get("gate.example", "/api/client/slug-aaaaaaaa"));
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["page_url"], "http://[fd00::1]/slug-aaaaaaaa/");
    }

    #[actix_web::test]
    async fn conditional_requests_never_yield_200_with_empty_body() {
        let rig = rig();
        // Static file and 404 page: the ETag they issue must not produce "200 + nothing".
        for (host, path) in [("gate.example", "/style.css"), ("gate.example", "/nope")] {
            let (_, headers, _) = fetch!(rig, get(host, path));
            if let Some(etag) = headers.get(header::ETAG) {
                let etag = etag.to_str().unwrap().to_string();
                let (status, _, body) =
                    fetch!(rig, get(host, path).insert_header((header::IF_NONE_MATCH, etag)));
                assert!(
                    !(status == 200 && body.is_empty()),
                    "{path}: {status} with empty body"
                );
            }
        }
        // Gated host: validators from the client are ignored, the page always comes.
        let future = "Wed, 01 Jan 2200 00:00:00 GMT";
        let (status, headers, body) = fetch!(
            rig,
            get("alfa.example", "/").insert_header((header::IF_MODIFIED_SINCE, future))
        );
        assert_eq!((status.as_u16(), body.as_str()), (200, "PAGE-A"));
        assert!(headers.get(header::ETAG).is_none() && headers.get(header::LAST_MODIFIED).is_none());
        for etag in ["*", "\"anything\"", "W/\"1-2\""] {
            let (status, _, body) = fetch!(
                rig,
                get("alfa.example", "/x").insert_header((header::IF_NONE_MATCH, etag))
            );
            assert_eq!((status.as_u16(), body.as_str()), (200, "PAGE-A"), "{etag}");
        }
    }

    #[actix_web::test]
    async fn gated_host_ignores_range() {
        let rig = rig();
        let (status, headers, body) = fetch!(
            rig,
            get("alfa.example", "/").insert_header((header::RANGE, "bytes=0-1"))
        );
        assert_eq!((status.as_u16(), body.as_str()), (200, "PAGE-A"));
        assert!(headers.get(header::CONTENT_RANGE).is_none());
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    }

    #[actix_web::test]
    async fn cors_allows_configured_origin_only() {
        let rig = rig();
        let origin = |value: &'static str| {
            get("gate.example", "/api/status/slug-aaaaaaaa").insert_header((header::ORIGIN, value))
        };
        for allowed in [
            "https://gate.example",
            "https://alfa.example",
            "http://alfa.example",
            "https://www.beta.example",
        ] {
            let (status, headers, _) = fetch!(rig, origin(allowed));
            assert_eq!(status, 200, "{allowed}");
            assert_eq!(
                headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
                allowed,
                "{allowed}"
            );
        }
        for denied in ["https://evil.example", "https://notalfa.example", "https://alfa.example.evil.test", "null"] {
            let (status, headers, _) = fetch!(rig, origin(denied));
            assert_eq!(status, 200, "{denied}");
            assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "{denied}");
        }
        // No Origin header at all: a plain navigation still works.
        let (status, headers, _) = fetch!(rig, get("gate.example", "/api/status/slug-aaaaaaaa"));
        assert_eq!(status, 200);
        assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
    }
}
