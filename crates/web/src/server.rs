//! The local web server: one loopback listener, shared state and request guards.

pub mod auth;
mod sessions;
mod stream;
mod used;

use crate::view;
use auth::{Auth, Sources};
use axum::{
    Form, Router,
    extract::{Path as UrlPath, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use conyard_engine::{
    overview, publish,
    queue::{Queue, State as TaskState},
    settings::Settings,
    story, waits,
};
use std::{
    collections::HashSet,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// The first look comes soon after start; later looks are a minute apart.
const FIRST_LOOK: Duration = Duration::from_secs(5);
const LOOK_EVERY: Duration = Duration::from_secs(60);

/// Live connections never end while a page is open, so they may not hold the program longer.
const LAST_WORDS: Duration = Duration::from_secs(2);

/// Built into the program, so nothing on disk can change them.
const CSS: [(&str, &str); 10] = [
    ("tokens.css", include_str!("../assets/tokens.css")),
    ("parts.css", include_str!("../assets/parts.css")),
    ("layout.css", include_str!("../assets/layout.css")),
    ("strip.css", include_str!("../assets/strip.css")),
    ("board.css", include_str!("../assets/board.css")),
    ("panel.css", include_str!("../assets/panel.css")),
    ("archive.css", include_str!("../assets/archive.css")),
    (
        "archive-page.css",
        include_str!("../assets/archive-page.css"),
    ),
    ("usage.css", include_str!("../assets/usage.css")),
    ("usage-page.css", include_str!("../assets/usage-page.css")),
];
const FAVICON: &[u8] = include_bytes!("../../../assets/brand/favicon.ico");
const BOARD_JS: &str = include_str!("../assets/board.js");
const PANEL_JS: &str = include_str!("../assets/panel.js");
const PAGE_JS: &str = include_str!("../assets/page.js");
const CSP: &str = "default-src 'none'; style-src 'self'; script-src 'self'; img-src 'self' data:; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

/// Shared state for the router. Never derive Debug: it holds the login token.
#[derive(Clone)]
pub struct AppState {
    pub port: u16,
    /// Where Conyard keeps its tasks. The web part only reads there.
    pub home: PathBuf,
    pub auth: Auth,
    /// The one further host from the settings. Over it the board only shows.
    further: Option<String>,
    used: used::Kept,
}

impl AppState {
    pub fn new(home: &Path, port: u16, token: String, sources: Sources) -> Self {
        Self {
            port,
            home: home.into(),
            used: used::Kept::new(sources.clock.clone()),
            auth: Auth::new(token, sources, home),
            further: None,
        }
    }

    /// Lets the board be opened over one more host, which the settings have checked.
    pub fn with_further(mut self, host: Option<String>) -> Self {
        self.further = host;
        self
    }
}

/// Where a request comes from, by the address it was sent to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    ThisComputer,
    Further,
}

/// The only address the server ever binds.
pub fn address(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// Loads or creates `<conyard home>/web-token`, without printing it.
pub fn token(home: &Path) -> Result<String, String> {
    auth::token(home, &Sources::real())
}

/// Serves the local web app until somebody asks it to end.
pub async fn start(home: &Path, port: u16) -> Result<(), String> {
    // First of all: an end that comes while the board still starts is a wanted one too.
    let stop = asked_to_end()?;
    let sources = Sources::real();
    let token = auth::token(home, &sources)?;
    let further = Settings::look(home).board.further_host()?;
    let state = AppState::new(home, port, token, sources).with_further(further);
    let addr = address(port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("cannot listen on {addr}: {e}"))?;
    tokio::spawn(watch_pull_requests(home.into()));
    serve(listener, state, stop).await
}

/// Waits for Ctrl-C, for `kill` or for a closed terminal: each is an end somebody wants.
fn asked_to_end() -> Result<impl Future<Output = ()> + Send + 'static, String> {
    use tokio::signal::unix::{SignalKind, signal};
    let listen = |kind| signal(kind).map_err(|e| format!("cannot listen for signals: {e}"));
    let mut pressed = listen(SignalKind::interrupt())?;
    let mut ended = listen(SignalKind::terminate())?;
    let mut closed = listen(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = pressed.recv() => {}
            _ = ended.recv() => {}
            _ = closed.recv() => {}
        }
    })
}

/// Serves until `stop`, then lets running answers finish, but never waits for an open page.
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: AppState,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    let told = Arc::new(AtomicBool::new(false));
    let late = told.clone();
    let server = axum::serve(listener, router(state)).with_graceful_shutdown(async move {
        stop.await;
        told.store(true, Ordering::Relaxed);
    });
    let too_late = async move {
        while !late.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(LAST_WORDS).await;
    };
    tokio::select! {
        done = server.into_future() => done.map_err(|e| format!("the web server failed: {e}")),
        () = too_late => Ok(()),
    }
}

/// Watches GitHub for merged pull requests without ever stopping the server.
async fn watch_pull_requests(home: PathBuf) {
    tokio::time::sleep(FIRST_LOOK).await;
    let mut seen = HashSet::new();
    loop {
        let here = home.clone();
        let done = tokio::task::spawn_blocking(move || ask_about_pull_requests(&here)).await;
        match done {
            Ok(Ok(())) => {}
            Ok(Err(why)) => print_once(&mut seen, &why),
            Err(why) => print_once(&mut seen, &format!("the pull request check failed: {why}")),
        }
        tokio::time::sleep(LOOK_EVERY).await;
    }
}

/// Opens the queue and asks GitHub only when a task in review has a pull request, or a
/// queued task waits for an issue that a person may have closed.
fn ask_about_pull_requests(home: &Path) -> Result<(), String> {
    let cards = overview::read(home)?.cards;
    let waiting: Vec<_> = cards
        .iter()
        .map(|c| (c.state, c.pull_request.is_some()))
        .collect();
    let awaited = cards.iter().any(|c| waits_for_an_issue(c.waits.as_ref()));
    if !awaited && !anything_to_ask(&waiting) {
        return Ok(());
    }
    publish::sync(&mut Queue::open(home)?, home)
}

/// The decision to ask GitHub, pure so it needs neither a queue nor a network.
fn anything_to_ask(waiting: &[(TaskState, bool)]) -> bool {
    waiting
        .iter()
        .any(|(state, has_pr)| *state == TaskState::Review && *has_pr)
}

/// Only a wait for an issue can end on GitHub; the others end in the queue itself.
fn waits_for_an_issue(waits: Option<&waits::Reason>) -> bool {
    matches!(waits, Some(waits::Reason::After(_)))
}

/// The stable part of an error, before the details that change between tries.
fn error_kind(why: &str) -> &str {
    why.split(':').next().unwrap_or(why).trim()
}

/// Prints each kind of error once, so a long outage does not flood the log.
fn print_once(seen: &mut HashSet<String>, why: &str) {
    let kind = error_kind(why);
    if !kind.is_empty() && seen.insert(kind.to_string()) {
        eprintln!("{why}");
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(board))
        .route("/login", get(auth::login_page).post(auth::login))
        .route("/logout", post(auth::logout))
        .route("/archive", get(archive))
        .route("/usage", get(usage))
        .route("/events", get(stream::events))
        .route("/tasks/{id}", get(task))
        .route("/tasks/{id}/events", get(stream::task_events))
        .route("/tasks/{id}/retry", post(retry))
        .route("/tasks/{id}/cancel", post(cancel))
        .route("/favicon.ico", get(favicon))
        .route("/assets/{name}", get(asset))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

/// Checks Host, POST Origin and the session, then stamps every response.
async fn guard(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let from = came_from(&request, &state);
    if let Some(from) = from {
        request.extensions_mut().insert(from);
    }
    let path = request.uri().path();
    let mut response = if from.is_none() {
        (StatusCode::FORBIDDEN, "Forbidden.").into_response()
    } else if !is_public(request.method(), path)
        && state
            .auth
            .session(request.headers().get(header::COOKIE))
            .is_none()
    {
        if is_page(request.method(), path) {
            (StatusCode::SEE_OTHER, [(header::LOCATION, "/login")]).into_response()
        } else {
            (StatusCode::UNAUTHORIZED, "Sign in first.").into_response()
        }
    } else {
        if let Some(id) = state.auth.session(request.headers().get(header::COOKIE)) {
            request.extensions_mut().insert(id);
        }
        next.run(request).await
    };
    set_security_headers(response.headers_mut());
    response
}

fn allowed_hosts(port: u16) -> [String; 2] {
    [format!("127.0.0.1:{port}"), format!("localhost:{port}")]
}

/// What a proxy adds when it passes a request on.
const PASSED_ON: [&str; 6] = [
    "forwarded",
    "via",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
];

/// None when the request may not come in at all. A page of this computer may do everything,
/// the further address only shows: everything not named here is refused there.
fn came_from(request: &Request, state: &AppState) -> Option<Way> {
    let headers = request.headers();
    let mut hosts = headers.get_all(header::HOST).iter();
    let host = hosts.next()?.to_str().ok()?;
    if hosts.next().is_some() {
        return None;
    }
    let sends = request.method() == Method::POST;
    if allowed_hosts(state.port).iter().any(|ours| ours == host) {
        // A browser on this computer comes straight here. Whatever was passed on comes from
        // somewhere else, so it is refused. These headers can be made up, but they
        // only ever refuse.
        let passed_on = PASSED_ON.iter().any(|name| headers.contains_key(*name));
        let fine = !passed_on && (!sends || origin_ok(request, state.port));
        return fine.then_some(Way::ThisComputer);
    }
    if state.further.as_deref() != Some(host) {
        return None;
    }
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let fine = match *request.method() {
        Method::GET | Method::HEAD => true,
        Method::POST => {
            ["/login", "/logout"].contains(&request.uri().path())
                && origin.and_then(|o| o.strip_prefix("https://")) == Some(host)
        }
        _ => false,
    };
    fine.then_some(Way::Further)
}

/// DNS rebinding needs a browser to send a foreign Origin on every POST.
fn origin_ok(request: &Request, port: u16) -> bool {
    let Some(origin) = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    origin
        .strip_prefix("http://")
        .is_some_and(|host| allowed_hosts(port).iter().any(|allowed| allowed == host))
}

fn is_public(method: &Method, path: &str) -> bool {
    if method == Method::GET {
        path == "/login" || path == "/favicon.ico" || path.starts_with("/assets/")
    } else {
        method == Method::POST && path == "/login"
    }
}

/// Pages redirect to /login; other requests answer 401 without a session.
fn is_page(method: &Method, path: &str) -> bool {
    if method != Method::GET || path.starts_with("/assets/") {
        return false;
    }
    path == "/"
        || [
            "/board",
            "/archive",
            "/usage",
            "/tasks",
            "/insights",
            "/components",
            "/issues",
            "/automation",
        ]
        .iter()
        .any(|screen| path == *screen || path.starts_with(&format!("{screen}/")))
}

/// The referrer policy must not be `no-referrer`: browsers then send `Origin: null` with our
/// own forms, and the login would refuse everyone.
fn set_security_headers(headers: &mut HeaderMap) {
    headers.insert("content-security-policy", HeaderValue::from_static(CSP));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("same-origin"));
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
}

/// The board as it is now. Reading files must not hold up other requests.
async fn board(State(state): State<AppState>) -> Response {
    let made =
        tokio::task::spawn_blocking(move || view::board::page(&overview::read(&state.home)?));
    match made.await {
        Ok(Ok(html)) => Html(html).into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "The board cannot be read.",
        )
            .into_response(),
    }
}

/// What each worker used. The logs are read at most once a minute, for all open pages.
async fn usage(State(state): State<AppState>) -> Response {
    match tokio::task::spawn_blocking(move || state.used.page(&state.home)).await {
        Ok(Ok(html)) => Html(html).into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "The usage cannot be read.",
        )
            .into_response(),
    }
}

/// What the archive is asked for. Text, so a wrong page number is not an error.
#[derive(serde::Deserialize)]
struct Asked {
    #[serde(default)]
    q: String,
    #[serde(default)]
    page: String,
}

/// All finished tasks. For a GET, `Form` reads the query of the address.
async fn archive(State(state): State<AppState>, Form(asked): Form<Asked>) -> Response {
    let made = tokio::task::spawn_blocking(move || {
        let page = asked.page.parse().unwrap_or(1);
        view::archive_page::page(overview::read(&state.home)?, &asked.q, page)
    });
    match made.await {
        Ok(Ok(html)) => Html(html).into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "The archive cannot be read.",
        )
            .into_response(),
    }
}

/// One task's panel. Unknown or non-numeric ids get a 404 page.
async fn task(State(state): State<AppState>, UrlPath(id): UrlPath<String>) -> Response {
    let Ok(id) = id.parse::<i64>() else {
        return not_found();
    };
    let home = state.home;
    let made = tokio::task::spawn_blocking(move || -> Result<Option<String>, String> {
        if !story::exists(&home, id).unwrap_or(false) {
            return Ok(None);
        }
        view::panel::page(&story::read(&home, id)?).map(Some)
    });
    match made.await {
        Ok(Ok(Some(html))) => Html(html).into_response(),
        Ok(Ok(None)) => not_found(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "The task cannot be read.",
        )
            .into_response(),
    }
}

async fn retry(State(state): State<AppState>, UrlPath(id): UrlPath<String>) -> Response {
    decide(state.home, &id, TaskState::Queued).await
}

async fn cancel(State(state): State<AppState>, UrlPath(id): UrlPath<String>) -> Response {
    decide(state.home, &id, TaskState::Cancelled).await
}

/// Asks the queue for one step in the name of the user. The guard checked login and origin,
/// and the queue alone knows which steps are allowed.
async fn decide(home: PathBuf, id: &str, to: TaskState) -> Response {
    let Ok(id) = id.parse::<i64>() else {
        return not_found();
    };
    let done = tokio::task::spawn_blocking(move || {
        if !story::exists(&home, id).unwrap_or(false) {
            return Ok(None);
        }
        Queue::open(&home)
            .and_then(|mut queue| queue.decide(id, to, None))
            .map(Some)
    });
    match done.await {
        Ok(Ok(Some(()))) => {
            let page = format!("/tasks/{id}");
            (StatusCode::SEE_OTHER, [(header::LOCATION, page)]).into_response()
        }
        Ok(Ok(None)) => not_found(),
        Ok(Err(why)) => match view::panel::refused(id, &why) {
            Ok(html) => (StatusCode::CONFLICT, Html(html)).into_response(),
            Err(_) => (StatusCode::CONFLICT, "That is not possible now.").into_response(),
        },
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Nothing was changed.").into_response(),
    }
}

fn not_found() -> Response {
    match view::panel::not_found() {
        Ok(html) => (StatusCode::NOT_FOUND, Html(html)).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "Not found.").into_response(),
    }
}

async fn favicon() -> Response {
    ([(header::CONTENT_TYPE, "image/x-icon")], FAVICON).into_response()
}

async fn asset(UrlPath(name): UrlPath<String>) -> Response {
    let (kind, body) = if name == "board.js" {
        ("text/javascript; charset=utf-8", BOARD_JS)
    } else if name == "panel.js" {
        ("text/javascript; charset=utf-8", PANEL_JS)
    } else if name == "page.js" {
        ("text/javascript; charset=utf-8", PAGE_JS)
    } else if let Some((_, css)) = CSS.iter().find(|(n, _)| *n == name) {
        ("text/css; charset=utf-8", *css)
    } else {
        return (StatusCode::NOT_FOUND, "Not found.").into_response();
    };
    ([(header::CONTENT_TYPE, kind)], body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_github_only_for_review_tasks_with_a_pull_request() {
        assert!(!anything_to_ask(&[]));
        assert!(!anything_to_ask(&[
            (TaskState::Review, false),
            (TaskState::Running, true),
            (TaskState::Merged, true),
        ]));
        assert!(anything_to_ask(&[
            (TaskState::Running, true),
            (TaskState::Review, true)
        ]));
    }

    #[test]
    fn only_a_wait_for_an_issue_is_a_reason_to_ask_github() {
        assert!(waits_for_an_issue(Some(&waits::Reason::After(12))));
        for other in [
            waits::Reason::Until(100),
            waits::Reason::Held(7, "src/a.rs".into()),
            waits::Reason::FreeWorker,
        ] {
            assert!(!waits_for_an_issue(Some(&other)), "{other:?}");
        }
        assert!(!waits_for_an_issue(None));
    }

    #[test]
    fn each_kind_of_error_is_remembered_once() {
        assert_eq!(
            error_kind("gh pr view failed: network down"),
            "gh pr view failed"
        );
        let mut seen = HashSet::new();
        print_once(&mut seen, "gh pr view failed: network down");
        print_once(&mut seen, "gh pr view failed: timed out");
        print_once(&mut seen, "cannot open the task database: locked");
        assert_eq!(seen.len(), 2);
    }
}
