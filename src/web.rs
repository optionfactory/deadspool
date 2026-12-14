use crate::messages::MessageStore;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_core::Stream;
use oidc_login::Session;
use oidc_login::axum::{OidcAuth, matches_bearer_token};
use serde::Deserialize;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::sync::{broadcast, mpsc};

const INDEX_HTML: &str = include_str!("web/index.html");
const APP_JS: &str = include_str!("web/app.js");
const STYLE_CSS: &str = include_str!("web/style.css");
const FAVICON_SVG: &str = include_str!("web/favicon.svg");
const FAVICON_UNREAD_SVG: &str = include_str!("web/favicon-unread.svg");

const FONTS: [(&str, &[u8]); 3] = [
    (
        "/fonts/space-grotesk-latin.woff2",
        include_bytes!("web/fonts/space-grotesk-latin.woff2"),
    ),
    (
        "/fonts/inter-latin.woff2",
        include_bytes!("web/fonts/inter-latin.woff2"),
    ),
    (
        "/fonts/jetbrains-mono-latin.woff2",
        include_bytes!("web/fonts/jetbrains-mono-latin.woff2"),
    ),
];

const APP_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
     font-src 'self'; connect-src 'self'; frame-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

const EMAIL_HTML_CSP_BLOCKED: &str = "sandbox allow-popups allow-popups-to-escape-sandbox; default-src 'none'; \
     style-src 'unsafe-inline'; img-src data:; media-src data:; font-src data:; form-action 'none'; base-uri 'none'";

const EMAIL_HTML_CSP_REMOTE: &str = "sandbox allow-popups allow-popups-to-escape-sandbox; default-src 'none'; \
     style-src 'unsafe-inline' https: http:; img-src data: https: http:; media-src data: https: http:; \
     font-src data: https: http:; form-action 'none'; base-uri 'none'";

pub struct WebState {
    pub store: Arc<MessageStore>,
    pub auth_enabled: bool,
    pub smtp_address: String,
    pub max_messages: usize,
    pub dev: bool,
}

pub fn build_auth(login: Option<oidc_login::Config>, api_token: Option<String>) -> Result<OidcAuth, oidc_login::Error> {
    let mut auth = OidcAuth::new(login)?
        .cookie_prefix("deadspool")
        .api_prefix("/api/")
        .title("deadspool")
        .favicon("/favicon.svg");
    if let Some(token) = api_token {
        auth = auth
            .bypass(move |req| req.uri().path().starts_with("/api/") && matches_bearer_token(req.headers(), &token));
    }
    Ok(auth)
}

/// `api_token` guards `/api/*` on its own when login is off; with login on, [`build_auth`] lets it bypass the session.
pub fn create_router(state: Arc<WebState>, auth: &OidcAuth, api_token: Option<String>) -> Router {
    let mut behind_auth = Router::new()
        .route("/", get(index_handler))
        .route("/app.js", get(js_handler))
        .route("/style.css", get(css_handler))
        .route("/api/config", get(api_config))
        .route("/api/events", get(api_events))
        .route("/api/messages", get(api_list_messages).delete(api_clear_messages))
        .route("/api/messages/mark-all-read", post(api_mark_all_read))
        .route(
            "/api/messages/{id}",
            get(api_get_message).patch(api_patch_message).delete(api_delete_message),
        )
        .route("/api/messages/{id}/html", get(api_get_html))
        .route("/api/messages/{id}/raw", get(api_get_raw))
        .route("/api/messages/{id}/attachments/{index}", get(api_get_attachment));

    for (path, bytes) in FONTS {
        behind_auth = behind_auth.route(
            path,
            get(move || async move {
                (
                    [
                        (header::CONTENT_TYPE, "font/woff2"),
                        (header::CACHE_CONTROL, "max-age=604800"),
                    ],
                    bytes,
                )
            }),
        );
    }

    let behind_auth = match api_token {
        Some(token) if !auth.is_enabled() => {
            behind_auth.layer(middleware::from_fn(move |request: Request, next: Next| {
                let allowed =
                    !request.uri().path().starts_with("/api/") || matches_bearer_token(request.headers(), &token);
                async move {
                    if allowed {
                        next.run(request).await
                    } else {
                        (StatusCode::UNAUTHORIZED, "Missing or invalid API token").into_response()
                    }
                }
            }))
        }
        _ => auth.protect(behind_auth),
    };

    Router::new()
        .route("/favicon.svg", get(favicon_handler))
        .route("/favicon-unread.svg", get(favicon_unread_handler))
        .merge(auth.routes())
        .merge(behind_auth)
        .layer(middleware::from_fn(add_security_headers))
        .with_state(state)
}

async fn add_security_headers(request: Request, next: Next) -> Response {
    let is_api = request.uri().path().starts_with("/api/");
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if is_api && !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    let is_html = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"));
    if is_html && !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
        headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(APP_CSP));
    }
    response
}

async fn serve_asset(dev: bool, filename: &str, embedded: &'static str, content_type: &'static str) -> Response {
    if dev {
        let path = std::path::Path::new("src/web").join(filename);
        match tokio::fs::read_to_string(&path).await {
            Ok(body) => ([(header::CONTENT_TYPE, content_type)], body).into_response(),
            Err(_) => (StatusCode::NOT_FOUND, "Asset not found").into_response(),
        }
    } else {
        ([(header::CONTENT_TYPE, content_type)], embedded).into_response()
    }
}

async fn index_handler(State(state): State<Arc<WebState>>) -> Response {
    serve_asset(state.dev, "index.html", INDEX_HTML, "text/html; charset=utf-8").await
}

async fn js_handler(State(state): State<Arc<WebState>>) -> Response {
    serve_asset(state.dev, "app.js", APP_JS, "text/javascript; charset=utf-8").await
}

async fn css_handler(State(state): State<Arc<WebState>>) -> Response {
    serve_asset(state.dev, "style.css", STYLE_CSS, "text/css; charset=utf-8").await
}

async fn favicon_handler(State(state): State<Arc<WebState>>) -> Response {
    serve_asset(state.dev, "favicon.svg", FAVICON_SVG, "image/svg+xml").await
}

async fn favicon_unread_handler(State(state): State<Arc<WebState>>) -> Response {
    serve_asset(state.dev, "favicon-unread.svg", FAVICON_UNREAD_SVG, "image/svg+xml").await
}

async fn api_config(State(state): State<Arc<WebState>>, session: Option<Session>) -> impl IntoResponse {
    let (total, unread) = state.store.counts().await;
    Json(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "user": session.map(|s| s.user),
        "auth_enabled": state.auth_enabled,
        "smtp_address": state.smtp_address,
        "max_messages": state.max_messages,
        "total": total,
        "unread": unread,
    }))
}

#[derive(Deserialize)]
struct ListQuery {
    q: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

async fn api_list_messages(State(state): State<Arc<WebState>>, Query(query): Query<ListQuery>) -> impl IntoResponse {
    let offset = query.offset.unwrap_or(0);
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let page = state.store.search(query.q.as_deref(), offset, limit).await;
    ([("x-total-count", page.total.to_string())], Json(page))
}

async fn api_get_message(State(state): State<Arc<WebState>>, Path(id): Path<String>) -> Response {
    match state.store.get_detail(&id).await {
        Ok(Some(detail)) => Json(detail).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "Message not found").into_response(),
        Err(e) => {
            eprintln!("[HTTP] Failed to read message '{id}': {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read message").into_response()
        }
    }
}

#[derive(Deserialize)]
struct HtmlQuery {
    remote: Option<u8>,
}

async fn api_get_html(
    State(state): State<Arc<WebState>>,
    Path(id): Path<String>,
    Query(query): Query<HtmlQuery>,
) -> Response {
    let csp = if query.remote == Some(1) {
        EMAIL_HTML_CSP_REMOTE
    } else {
        EMAIL_HTML_CSP_BLOCKED
    };
    match state.store.get_prepared_html(&id).await {
        Ok(Some(prepared)) => (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CONTENT_SECURITY_POLICY, csp),
            ],
            prepared.html,
        )
            .into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "Message HTML not found").into_response(),
        Err(e) => {
            eprintln!("[HTTP] Failed to render message '{id}': {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to render message").into_response()
        }
    }
}

#[derive(Deserialize)]
struct RawQuery {
    download: Option<u8>,
}

async fn api_get_raw(
    State(state): State<Arc<WebState>>,
    Path(id): Path<String>,
    Query(query): Query<RawQuery>,
) -> Response {
    match state.store.get_raw(&id).await {
        Ok(Some(raw)) => {
            if query.download == Some(1) {
                let disp = format!("attachment; filename=\"{id}.eml\"");
                (
                    [
                        (header::CONTENT_TYPE, HeaderValue::from_static("message/rfc822")),
                        (
                            header::CONTENT_DISPOSITION,
                            HeaderValue::from_str(&disp)
                                .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"message.eml\"")),
                        ),
                    ],
                    raw,
                )
                    .into_response()
            } else {
                ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], raw).into_response()
            }
        }
        Ok(None) => (StatusCode::NOT_FOUND, "Message not found").into_response(),
        Err(e) => {
            eprintln!("[HTTP] Failed to read raw message '{id}': {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read message").into_response()
        }
    }
}

async fn api_get_attachment(State(state): State<Arc<WebState>>, Path((id, index)): Path<(String, usize)>) -> Response {
    match state.store.get_attachment(&id, index).await {
        Ok(Some(att)) => {
            let content_type = HeaderValue::from_str(&att.content_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
            let disp = content_disposition_attachment(&att.filename);
            let content_disp = HeaderValue::from_str(&disp)
                .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"attachment\""));
            (
                [
                    (header::CONTENT_TYPE, content_type),
                    (header::CONTENT_DISPOSITION, content_disp),
                ],
                att.data,
            )
                .into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "Attachment not found").into_response(),
        Err(e) => {
            eprintln!("[HTTP] Failed to read attachment {index} of '{id}': {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read attachment").into_response()
        }
    }
}

fn content_disposition_attachment(filename: &str) -> String {
    let ascii: String = filename
        .chars()
        .map(|c| if c.is_ascii_graphic() || c == ' ' { c } else { '_' })
        .collect();
    if filename.is_ascii() {
        format!("attachment; filename=\"{ascii}\"")
    } else {
        let encoded: String = filename
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect();
        format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
    }
}

#[derive(Deserialize)]
struct PatchMessage {
    read: bool,
}

async fn api_patch_message(
    State(state): State<Arc<WebState>>,
    Path(id): Path<String>,
    Json(body): Json<PatchMessage>,
) -> Response {
    match state.store.set_read(&id, body.read).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "Message not found").into_response(),
        Err(e) => {
            eprintln!("[HTTP] Failed to update message '{id}': {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to update message").into_response()
        }
    }
}

async fn api_mark_all_read(State(state): State<Arc<WebState>>) -> Response {
    match state.store.mark_all_read().await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            eprintln!("[HTTP] Failed to mark all read: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to mark all read").into_response()
        }
    }
}

async fn api_delete_message(State(state): State<Arc<WebState>>, Path(id): Path<String>) -> Response {
    match state.store.delete(&id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "Message not found").into_response(),
        Err(e) => {
            eprintln!("[HTTP] Failed to delete message '{id}': {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to delete message").into_response()
        }
    }
}

async fn api_clear_messages(State(state): State<Arc<WebState>>) -> Response {
    match state.store.clear().await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            eprintln!("[HTTP] Failed to clear messages: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to clear messages").into_response()
        }
    }
}

struct EventStream(mpsc::Receiver<Result<Event, Infallible>>);

impl Stream for EventStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

async fn api_events(State(state): State<Arc<WebState>>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let mut rx = state.store.subscribe();
    let (tx, mpsc_rx) = mpsc::channel(32);

    tokio::spawn(async move {
        loop {
            let payload = match rx.recv().await {
                Ok(event) => match serde_json::to_string(&event) {
                    Ok(json) => json,
                    Err(_) => continue,
                },
                Err(broadcast::error::RecvError::Lagged(_)) => r#"{"type":"resync"}"#.to_string(),
                Err(broadcast::error::RecvError::Closed) => break,
            };
            if tx.send(Ok(Event::default().data(payload))).await.is_err() {
                break;
            }
        }
    });

    Sse::new(EventStream(mpsc_rx)).keep_alive(KeepAlive::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::Envelope;

    async fn serve_router(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router).into_future());
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn api_serves_sandboxed_html_and_enforces_oidc_session_and_api_token() {
        let store = Arc::new(MessageStore::open(None, 10).unwrap());
        let msg = store
            .insert(
                Envelope {
                    mail_from: "a@example.com".into(),
                    rcpt_to: vec!["b@example.com".into()],
                    ..Default::default()
                },
                concat!(
                    "From: a@example.com\r\n",
                    "To: b@example.com\r\n",
                    "Subject: Test\r\n",
                    "Content-Type: text/html; charset=utf-8\r\n\r\n",
                    "<p>Hello</p><script>alert(1)</script>"
                )
                .as_bytes()
                .to_vec(),
            )
            .await
            .unwrap();

        let login: oidc_login::Config = serde_json::from_value(serde_json::json!({
            "issuer": "https://idp.example.com",
            "client_id": "cid",
            "client_secret": "sec",
            "public_url": "https://mail.example.com",
            "allow": "true",
        }))
        .unwrap();

        let auth = build_auth(Some(login), Some("ci-secret".into())).unwrap();
        let cookie_name = auth.session_cookie_name().unwrap();
        assert_eq!(cookie_name, "__Host-deadspool_session");
        let signed = auth
            .client()
            .unwrap()
            .seal_session(&Session {
                user: "ada@example.com".into(),
                expires: jiff::Timestamp::now().as_second() + 300,
                claims: Default::default(),
            })
            .unwrap();
        let session_cookie = format!("{cookie_name}={signed}");

        let router = create_router(
            Arc::new(WebState {
                store,
                auth_enabled: auth.is_enabled(),
                smtp_address: "127.0.0.1:1025".into(),
                max_messages: 10,
                dev: false,
            }),
            &auth,
            Some("ci-secret".into()),
        );
        let base = serve_router(router).await;
        let msg_id = msg.id.clone();

        tokio::task::spawn_blocking(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();

            // Unauthenticated API request is refused; favicon stays public.
            assert_eq!(agent.get(&format!("{base}/api/messages")).call().unwrap().status(), 401);
            assert_eq!(agent.get(&format!("{base}/favicon.svg")).call().unwrap().status(), 200);

            // Signed session cookie reads /api/config and gets CSRF-checked on DELETE.
            let mut cfg_resp = agent
                .get(&format!("{base}/api/config"))
                .header("Cookie", &session_cookie)
                .call()
                .unwrap();
            assert_eq!(cfg_resp.status(), 200);
            let cfg_json: serde_json::Value =
                serde_json::from_str(&cfg_resp.body_mut().read_to_string().unwrap()).unwrap();
            assert_eq!(cfg_json["user"], "ada@example.com");
            assert_eq!(
                agent
                    .delete(&format!("{base}/api/messages/{msg_id}"))
                    .header("Cookie", &session_cookie)
                    .header("Sec-Fetch-Site", "cross-site")
                    .call()
                    .unwrap()
                    .status(),
                403
            );

            // Static bearer token accesses API, fetches sandboxed HTML, and deletes without CSRF headers.
            let mut html_resp = agent
                .get(&format!("{base}/api/messages/{msg_id}/html"))
                .header("Authorization", "Bearer ci-secret")
                .call()
                .unwrap();
            assert_eq!(html_resp.status(), 200);
            let csp = html_resp
                .headers()
                .get("content-security-policy")
                .unwrap()
                .to_str()
                .unwrap();
            assert!(csp.contains("sandbox allow-popups allow-popups-to-escape-sandbox"));
            assert!(csp.contains("img-src data:;"));
            assert!(html_resp.body_mut().read_to_string().unwrap().contains("<p>Hello</p>"));

            let remote_resp = agent
                .get(&format!("{base}/api/messages/{msg_id}/html?remote=1"))
                .header("Authorization", "Bearer ci-secret")
                .call()
                .unwrap();
            let remote_csp = remote_resp
                .headers()
                .get("content-security-policy")
                .unwrap()
                .to_str()
                .unwrap();
            assert!(remote_csp.contains("img-src data: https: http:;"));

            let del = agent
                .delete(&format!("{base}/api/messages/{msg_id}"))
                .header("Authorization", "Bearer ci-secret")
                .call()
                .unwrap();
            assert_eq!(del.status(), 204);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_ui_loads_under_a_path_prefix() {
        let auth = build_auth(None, None).unwrap();
        let router = create_router(
            Arc::new(WebState {
                store: Arc::new(MessageStore::open(None, 10).unwrap()),
                auth_enabled: false,
                smtp_address: "127.0.0.1:1025".into(),
                max_messages: 10,
                dev: false,
            }),
            &auth,
            None,
        );
        // `nest_service` strips the prefix, as a reverse proxy publishing the UI under /mail/ does.
        let base = serve_router(Router::new().nest_service("/mail", router)).await;

        tokio::task::spawn_blocking(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            let get = |path: &str| {
                let mut resp = agent.get(&format!("{base}/mail/{path}")).call().unwrap();
                assert_eq!(resp.status(), 200, "{path}");
                resp.body_mut().read_to_string().unwrap_or_default()
            };
            let references = |text: &str, opener: &str| -> Vec<String> {
                text.split(opener)
                    .skip(1)
                    .map(|rest| rest.split('"').next().unwrap().to_string())
                    .collect()
            };

            let index = get("");
            let mut loaded = references(&index, "href=\"");
            loaded.extend(references(&index, "src=\""));
            loaded.retain(|path| path != "logout");
            assert!(loaded.iter().any(|path| path == "app.js"), "{loaded:?}");
            for path in &loaded {
                get(path);
            }
            for font in references(&get("style.css"), "url(\"fonts/") {
                get(&format!("fonts/{font}"));
            }
            assert!(get("api/config").contains("\"version\""));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn without_login_the_api_token_alone_guards_the_api() {
        let auth = build_auth(None, Some("ci-secret".into())).unwrap();
        let router = create_router(
            Arc::new(WebState {
                store: Arc::new(MessageStore::open(None, 10).unwrap()),
                auth_enabled: auth.is_enabled(),
                smtp_address: "127.0.0.1:1025".into(),
                max_messages: 10,
                dev: false,
            }),
            &auth,
            Some("ci-secret".into()),
        );
        let base = serve_router(router).await;

        tokio::task::spawn_blocking(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            let messages = |authorization: Option<&str>| {
                let request = agent.delete(&format!("{base}/api/messages"));
                match authorization {
                    Some(value) => request.header("Authorization", value),
                    None => request,
                }
                .call()
                .unwrap()
                .status()
            };

            assert_eq!(messages(None), 401);
            assert_eq!(messages(Some("Bearer wrong")), 401);
            assert_eq!(messages(Some("Bearer ci-secret")), 204);
            assert_eq!(agent.get(&format!("{base}/")).call().unwrap().status(), 200);
        })
        .await
        .unwrap();
    }
}
