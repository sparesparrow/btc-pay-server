//! HTTP front: client page on any path of a gated host, status API, static site.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use actix_cors::Cors;
use actix_files::NamedFile;
use actix_web::body::MessageBody;
use actix_web::dev::{ServiceFactory, ServiceRequest, ServiceResponse};
use actix_web::http::header::{CacheControl, CacheDirective, ContentType};
use actix_web::http::Method;
use actix_web::{web, App, HttpRequest, HttpResponse, Responder};
use chrono::{SecondsFormat, Utc};

use crate::config::Config;
use crate::ledger::Ledger;

#[derive(Clone)]
struct State {
    ledger: Arc<Ledger>,
    cfg: Arc<Config>,
}

async fn status(state: web::Data<State>, slug: web::Path<String>) -> HttpResponse {
    if !state.cfg.clients.iter().any(|c| c.slug == *slug) {
        return HttpResponse::NotFound().finish();
    }
    match state.ledger.status(&slug, Utc::now()) {
        Ok(s) => HttpResponse::Ok()
            .insert_header(CacheControl(vec![CacheDirective::NoStore]))
            .json(serde_json::json!({
                "open": s.open,
                "open_until": s.open_until.map(|d| d.to_rfc3339_opts(SecondsFormat::Secs, true)),
            })),
        Err(e) => {
            log::error!("status {}: {e:#}", slug);
            HttpResponse::InternalServerError().finish()
        }
    }
}

/// Base URL of the gate by IP, so the target is never a gated host.
pub fn gate_base(cfg: &Config) -> String {
    match cfg.nextdns.primary_gate_ip() {
        std::net::IpAddr::V4(ip) => format!("http://{ip}"),
        std::net::IpAddr::V6(ip) => format!("http://[{ip}]"),
    }
}

/// Client page URL (the gate serves it on any path).
pub fn page_url(cfg: &Config, slug: &str) -> String {
    format!("{}/{slug}/", gate_base(cfg))
}

/// Status endpoint URL for a client.
pub fn status_url(cfg: &Config, slug: &str) -> String {
    format!("{}/api/status/{slug}", gate_base(cfg))
}

/// Options prefill for the browser extension: only this client's own data.
async fn client_info(state: web::Data<State>, slug: web::Path<String>) -> HttpResponse {
    let Some(c) = state.cfg.clients.iter().find(|c| c.slug == *slug) else {
        return HttpResponse::NotFound().finish();
    };
    let page_url = page_url(&state.cfg, &c.slug);
    HttpResponse::Ok()
        .insert_header(CacheControl(vec![CacheDirective::NoStore]))
        .json(serde_json::json!({ "domains": c.domains, "page_url": page_url }))
}

fn safe_join(root: &Path, url_path: &str) -> Option<PathBuf> {
    let mut p = root.to_path_buf();
    for part in Path::new(url_path.trim_start_matches('/')).components() {
        match part {
            Component::Normal(s) => p.push(s),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(p)
}

async fn not_found(root: &Path, req: &HttpRequest) -> HttpResponse {
    match NamedFile::open_async(root.join("404.html")).await {
        Ok(f) => f
            .customize()
            .with_status(actix_web::http::StatusCode::NOT_FOUND)
            .respond_to(req)
            .map_into_boxed_body(),
        Err(_) => HttpResponse::NotFound().finish(),
    }
}

async fn fallback(req: HttpRequest, state: web::Data<State>) -> HttpResponse {
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return HttpResponse::MethodNotAllowed().finish();
    }
    let root = &state.cfg.site_dir;
    let host = req
        .headers()
        .get("host")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    if let Some(c) = state.cfg.client_for_host(host) {
        // Read per request so a regenerated page shows up; never cache (window state changes).
        return match std::fs::read_to_string(root.join(&c.slug).join("index.html")) {
            Ok(html) => HttpResponse::Ok()
                .insert_header(CacheControl(vec![CacheDirective::NoStore]))
                .content_type(ContentType::html())
                .body(html),
            Err(e) => {
                log::error!("client page for {}: {e}", c.slug);
                HttpResponse::InternalServerError().finish()
            }
        };
    }
    let Some(mut p) = safe_join(root, req.path()) else {
        return not_found(root, &req).await;
    };
    if p.is_dir() {
        p.push("index.html");
    }
    match NamedFile::open_async(&p).await {
        Ok(f) => f.into_response(&req),
        Err(_) => not_found(root, &req).await,
    }
}

pub fn app(
    ledger: Arc<Ledger>,
    cfg: Arc<Config>,
) -> App<
    impl ServiceFactory<
        ServiceRequest,
        Config = (),
        Response = ServiceResponse<impl MessageBody>,
        Error = actix_web::Error,
        InitError = (),
    >,
> {
    let mut cors = Cors::default().allowed_methods(["GET"]);
    for o in &cfg.allowed_origins {
        cors = cors.allowed_origin(o);
    }
    App::new()
        .wrap(cors)
        .app_data(web::Data::new(State { ledger, cfg }))
        .route("/api/status/{slug}", web::get().to(status))
        .route("/api/client/{slug}", web::get().to(client_info))
        .default_service(web::to(fallback))
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{http::StatusCode, test};
    use chrono::Duration;

    use crate::onchain::Incoming;

    const ADDR: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const SLUG: &str = "slugaaaaaaaa1";

    struct Env {
        _dir: tempfile::TempDir,
        ledger: Arc<Ledger>,
        cfg: Arc<Config>,
    }

    fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path().join("site");
        std::fs::create_dir_all(site.join(SLUG)).unwrap();
        std::fs::write(site.join(SLUG).join("index.html"), "CLIENT-PAGE").unwrap();
        std::fs::write(site.join("index.html"), "INDEX").unwrap();
        std::fs::write(site.join("404.html"), "NOTFOUND").unwrap();
        let text = format!(
            r#"
site_dir = "{}"
allowed_origins = ["https://ok.example"]
[chain]
network = "bitcoin"
[nextdns]
gate_ip = "192.168.1.10"

[[clients]]
slug = "{SLUG}"
label = "Alfa"
address = "{ADDR}"
domains = ["a.example"]
price_sats_per_hour = 1000
min_sats = 500
"#,
            site.display()
        );
        let p = dir.path().join("c.toml");
        std::fs::write(&p, text).unwrap();
        let cfg = Arc::new(Config::load(&p).unwrap());
        let ledger = Arc::new(Ledger::open(&dir.path().join("l.db")).unwrap());
        Env {
            _dir: dir,
            ledger,
            cfg,
        }
    }

    #[actix_web::test]
    async fn gated_host_any_path_shows_client_page() {
        let e = env();
        let app = test::init_service(app(e.ledger, e.cfg)).await;
        for path in ["/", "/watch?v=1", "/a/b/c.js"] {
            let req = test::TestRequest::get()
                .uri(path)
                .insert_header(("host", "A.example"))
                .to_request();
            let res = test::call_service(&app, req).await;
            assert_eq!(res.status(), StatusCode::OK, "{path}");
            assert_eq!(test::read_body(res).await, "CLIENT-PAGE");
        }
    }

    #[actix_web::test]
    async fn host_with_port_routes_to_client() {
        let e = env();
        let app = test::init_service(app(e.ledger, e.cfg)).await;
        let req = test::TestRequest::get()
            .uri("/x")
            .insert_header(("host", "a.example:80"))
            .to_request();
        let res = test::call_service(&app, req).await;
        assert_eq!(test::read_body(res).await, "CLIENT-PAGE");
    }

    #[actix_web::test]
    async fn gated_page_is_no_store() {
        let e = env();
        let app = test::init_service(app(e.ledger, e.cfg)).await;
        let req = test::TestRequest::get()
            .uri("/")
            .insert_header(("host", "a.example"))
            .to_request();
        let res = test::call_service(&app, req).await;
        assert_eq!(res.headers().get("cache-control").unwrap(), "no-store");
    }

    #[actix_web::test]
    async fn status_open_and_closed() {
        let e = env();
        let ledger = e.ledger.clone();
        let app = test::init_service(app(e.ledger, e.cfg)).await;
        let get = || {
            test::TestRequest::get()
                .uri(&format!("/api/status/{SLUG}"))
                .to_request()
        };
        let v: serde_json::Value = test::call_and_read_body_json(&app, get()).await;
        assert_eq!(v["open"], false);
        assert!(v["open_until"].is_null());
        let inc = Incoming {
            txid: "t1".into(),
            sats: 1000,
            confirmations: 1,
        };
        ledger.record_payment(SLUG, &inc, 60, Utc::now()).unwrap();
        let v: serde_json::Value = test::call_and_read_body_json(&app, get()).await;
        assert_eq!(v["open"], true);
        let until =
            chrono::DateTime::parse_from_rfc3339(v["open_until"].as_str().unwrap()).unwrap();
        assert!(until > Utc::now() + Duration::minutes(55));
    }

    #[actix_web::test]
    async fn status_unknown_slug_404() {
        let e = env();
        let app = test::init_service(app(e.ledger, e.cfg)).await;
        let req = test::TestRequest::get()
            .uri("/api/status/nope")
            .to_request();
        assert_eq!(
            test::call_service(&app, req).await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[actix_web::test]
    async fn cors_allows_configured_origin_only() {
        let e = env();
        let app = test::init_service(app(e.ledger, e.cfg)).await;
        let uri = format!("/api/status/{SLUG}");
        let req = test::TestRequest::get()
            .uri(&uri)
            .insert_header(("origin", "https://ok.example"))
            .to_request();
        let res = test::call_service(&app, req).await;
        assert_eq!(
            res.headers().get("access-control-allow-origin").unwrap(),
            "https://ok.example"
        );
        let req = test::TestRequest::get()
            .uri(&uri)
            .insert_header(("origin", "https://evil.example"))
            .to_request();
        // Err means the CORS middleware rejected it, which is also fine.
        if let Ok(res) = test::try_call_service(&app, req).await {
            assert!(res.headers().get("access-control-allow-origin").is_none());
        }
    }

    #[actix_web::test]
    async fn serves_client_page() {
        let e = env();
        let app = test::init_service(app(e.ledger, e.cfg)).await;
        let req = test::TestRequest::get()
            .uri(&format!("/{SLUG}/"))
            .insert_header(("host", "gate.lan"))
            .to_request();
        let res = test::call_service(&app, req).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(test::read_body(res).await, "CLIENT-PAGE");
        let req = test::TestRequest::get()
            .uri("/missing")
            .insert_header(("host", "gate.lan"))
            .to_request();
        let res = test::call_service(&app, req).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(test::read_body(res).await, "NOTFOUND");
        let req = test::TestRequest::get()
            .uri("/../secret")
            .insert_header(("host", "gate.lan"))
            .to_request();
        assert_eq!(
            test::call_service(&app, req).await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[actix_web::test]
    async fn client_endpoint_returns_domains_only_own() {
        let e = env();
        let mut cfg = (*e.cfg).clone();
        let mut other = cfg.clients[0].clone();
        other.slug = "slugbbbbbbbb2".into();
        other.domains = vec!["secret-other.example".into()];
        cfg.clients.push(other);
        let app = test::init_service(app(e.ledger, Arc::new(cfg))).await;
        let req = test::TestRequest::get()
            .uri(&format!("/api/client/{SLUG}"))
            .to_request();
        let res = test::call_service(&app, req).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = test::read_body(res).await;
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!text.contains("secret-other"), "{text}");
        assert!(!text.contains("slugbbbb"), "{text}");
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["domains"], serde_json::json!(["a.example"]));
        assert_eq!(v["page_url"], format!("http://192.168.1.10/{SLUG}/"));
        let req = test::TestRequest::get()
            .uri("/api/client/nope")
            .to_request();
        assert_eq!(
            test::call_service(&app, req).await.status(),
            StatusCode::NOT_FOUND
        );
    }
}
