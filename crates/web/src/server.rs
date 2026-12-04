use crate::{
    dto::{
        Config, Failure, InventoryPage, InventoryRead, LedgerFilter, LedgerOwners, LedgerRead,
        Source, View,
    },
    files::{Files, ListQuery, ReadQuery},
    hub::{MAX_VIEWS, Message, Queue, Want},
    ui_tabs::{Action, Cut, Registry},
};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::get,
};
use futures_util::stream;
use serde::Deserialize;
use serde_json::json;
use std::{convert::Infallible, sync::Arc, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[cfg(ui_assets)]
static ASSETS: include_dir::Dir<'static> =
    include_dir::include_dir!("$CARGO_MANIFEST_DIR/../../web/dist");
#[derive(Clone)]
struct App {
    source: Arc<dyn Source>,
    connections: Arc<Semaphore>,
    snapshot_work: Arc<Semaphore>,
    item_work: Arc<Semaphore>,
    screens: Arc<Semaphore>,
    posts: Option<Arc<crate::owner_post::Gate>>,
}
#[derive(Deserialize)]
struct Args {
    view: String,
    name: Option<String>,
    before: Option<String>,
    key: Option<String>,
    limit: Option<String>,
    after: Option<String>,
    rev: Option<String>,
    r#gen: Option<String>,
    status: Option<String>,
    owner: Option<String>,
    facet: Option<String>,
    q: Option<String>,
}
impl Args {
    fn view(&self) -> Result<View, Failure> {
        View::new(self.view.clone(), self.name.clone())
    }
    fn limit(&self, default: usize) -> Result<usize, Failure> {
        let limit = match &self.limit {
            None => default,
            Some(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                s.parse().map_err(|_| Failure::new(400, "invalid limit"))?
            }
            Some(_) => return Err(Failure::new(400, "invalid limit")),
        };
        if limit == 0 || limit > 200 {
            return Err(Failure::new(400, "limit must be between 1 and 200"));
        }
        Ok(limit)
    }
    fn cut(&self) -> Result<(String, u64), Failure> {
        let generation = self
            .r#gen
            .as_ref()
            .filter(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| Failure::new(400, "invalid Ledger generation"))?;
        let text = self
            .rev
            .as_ref()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| Failure::new(400, "invalid Ledger revision"))?;
        let rev = text
            .parse()
            .map_err(|_| Failure::new(400, "invalid Ledger revision"))?;
        Ok((generation.clone(), rev))
    }
    fn ledger(&self, page: bool) -> Result<LedgerRead, Failure> {
        if self.name.is_some() || self.before.is_some() || self.facet.is_some() || self.q.is_some()
        {
            return Err(Failure::new(400, "invalid Ledger query"));
        }
        let position = if page {
            let (generation, rev) = self.cut()?;
            let after = self
                .after
                .clone()
                .ok_or_else(|| Failure::new(400, "after is required"))?;
            Some(InventoryPage {
                after,
                rev,
                generation,
            })
        } else {
            if self.after.is_some() || self.rev.is_some() || self.r#gen.is_some() {
                return Err(Failure::new(400, "head does not accept a Ledger cursor"));
            }
            None
        };
        Ok(LedgerRead {
            filter: LedgerFilter {
                status: self.status.clone(),
                owner: self.owner.clone(),
            },
            page: position,
            limit: self.limit(200)?,
        })
    }
    fn inventory(&self, page: bool) -> Result<InventoryRead, Failure> {
        if self.status.is_some() || self.owner.is_some() || self.key.is_some() {
            return Err(Failure::new(400, "invalid inventory query"));
        }
        let query = self.ledger(page)?;
        Ok(InventoryRead {
            page: query.page,
            limit: query.limit,
        })
    }
    fn owners(&self) -> Result<LedgerOwners, Failure> {
        if self.name.is_some()
            || self.before.is_some()
            || self.q.as_ref().is_some_and(|q| q.len() > 128)
        {
            return Err(Failure::new(400, "invalid owner page query"));
        }
        let (generation, rev) = self.cut()?;
        Ok(LedgerOwners {
            generation,
            rev,
            query: self.q.clone(),
            after: self.after.clone(),
            limit: self.limit(100)?,
        })
    }
}
impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let mut body = serde_json::Map::from_iter(self.fields);
        body.insert("error".into(), self.message.into());
        (
            StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(body),
        )
            .into_response()
    }
}
/// Both production and the isolated synthetic fixture use these exact assets, reads and SSE implementation.
/// The caller must apply its admission middleware before serving this router.
pub(crate) fn router(source: Arc<dyn Source>) -> Router {
    routes(source, None)
}
fn routes(source: Arc<dyn Source>, posts: Option<Arc<crate::owner_post::Gate>>) -> Router {
    let state = App {
        source,
        connections: Arc::new(Semaphore::new(32)),
        snapshot_work: Arc::new(Semaphore::new(8)),
        item_work: Arc::new(Semaphore::new(1)),
        screens: Arc::new(Semaphore::new(8)),
        posts,
    };
    Router::new()
        .route("/", get(index))
        .route("/assets/{*path}", get(asset))
        .route("/api/snapshot", get(snapshot))
        .route("/api/page", get(page))
        .route("/api/item", get(item))
        .route("/api/health", get(health))
        .route("/api/capabilities", get(capabilities))
        .route("/api/events", get(events))
        .fallback(|| async { Failure::new(404, "not found") })
        .with_state(state)
}
pub async fn serve(config: &Config, source: Arc<dyn Source>) -> Result<(), (i32, String)> {
    let listener = crate::bind(config.listen).await?;
    let tabs = config
        .tabs_dir()
        .map(|root| {
            let registry = Arc::new(Registry::open(root, source.hub(), Files::new(config))?);
            let local = registry.listen()?;
            Ok::<_, std::io::Error>((registry, local))
        })
        .transpose()
        .map_err(|error| (2, format!("cannot start Files and Tabs: {error}")))?;
    let posts = config
        .owner_post
        .as_ref()
        .map(|option| Arc::new(crate::owner_post::Gate::new(config, option)));
    let mut app = routes(source, posts.clone());
    if let Some(gate) = posts.clone() {
        app = app.merge(crate::owner_post::routes(gate));
    }
    if let Some((registry, _)) = &tabs {
        app = app.merge(
            Router::new()
                .route("/api/files", get(list_files))
                .route("/api/files/read", get(read_file))
                .route("/api/files/raw", get(read_image))
                .route("/api/ui/tabs", get(get_tabs).post(act_tabs))
                .layer(DefaultBodyLimit::max(crate::ui_tabs::MAX_REQUEST))
                .with_state(registry.clone()),
        );
    }
    let has_tabs = tabs.is_some();
    let policy = Arc::new(config.policy());
    let app = app.layer(middleware::from_fn(move |request, next| {
        let policy = policy.clone();
        let posts = posts.clone();
        async move { crate::guard::admit(&policy, posts.as_deref(), has_tabs, request, next).await }
    }));
    let http = axum::serve(listener, app);
    let result = if let Some((registry, local)) = tabs {
        tokio::select! {
            result = http => result,
            result = registry.serve_local(local) => result,
        }
    } else {
        http.await
    };
    result.map_err(|e| (1, e.to_string()))
}

async fn run_file_work<T: Send + 'static>(
    registry: Arc<Registry>,
    work: impl FnOnce(&Registry) -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    let permit = registry
        .work
        .clone()
        .try_acquire_owned()
        .map_err(|_| Failure::new(503, "Files and Tabs are busy"))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work(&registry)
    })
    .await
    .map_err(|_| Failure::new(500, "Files and Tabs request failed"))?
}

async fn list_files(
    State(registry): State<Arc<Registry>>,
    Query(query): Query<ListQuery>,
) -> Result<impl IntoResponse, Failure> {
    run_file_work(registry, move |registry| registry.files.list(query))
        .await
        .map(Json)
}

async fn read_file(
    State(registry): State<Arc<Registry>>,
    Query(query): Query<ReadQuery>,
) -> Result<impl IntoResponse, Failure> {
    run_file_work(registry, move |registry| {
        registry.files.read(query.root, &query.path)
    })
    .await
    .map(Json)
}

async fn read_image(
    State(registry): State<Arc<Registry>>,
    Query(query): Query<ReadQuery>,
) -> Result<impl IntoResponse, Failure> {
    let (mime, bytes) = run_file_work(registry, move |registry| {
        registry.files.read_image(query.root, &query.path)
    })
    .await?;
    Ok(([(header::CONTENT_TYPE, mime)], bytes))
}

fn tab_response(cut: Cut, generation: &str) -> Response {
    let mut response = Json(cut.tabs).into_response();
    let headers = response.headers_mut();
    headers.insert("x-crew-generation", generation.parse().unwrap());
    headers.insert("x-crew-sequence", cut.seq.into());
    response
}

async fn get_tabs(State(registry): State<Arc<Registry>>) -> Result<Response, Failure> {
    run_file_work(registry, |registry| {
        Ok(tab_response(registry.get(), &registry.hub.generation))
    })
    .await
}

async fn act_tabs(
    State(registry): State<Arc<Registry>>,
    Json(action): Json<Action>,
) -> Result<Response, Failure> {
    run_file_work(registry, |registry| {
        Ok(tab_response(
            registry.act(action)?,
            &registry.hub.generation,
        ))
    })
    .await
}
async fn run_source_work(
    slots: Arc<Semaphore>,
    work: impl FnOnce() -> Response + Send + 'static,
) -> Response {
    let Ok(Ok(permit)) = tokio::time::timeout(Duration::from_secs(10), slots.acquire_owned()).await
    else {
        return Failure::new(503, "observer busy").into_response();
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .unwrap_or_else(|_| Failure::new(500, "observer read failed").into_response())
}

async fn snapshot(State(app): State<App>, Query(args): Query<Args>) -> Response {
    run_source_work(app.snapshot_work.clone(), move || {
        snapshot_response(app, args)
    })
    .await
}

fn snapshot_response(app: App, args: Args) -> Response {
    match args.view().and_then(|view| {
        if view.kind == "ledger" {
            app.source.ledger(&args.ledger(false)?)
        } else if matches!(view.kind.as_str(), "queues" | "timers") {
            app.source.inventory(&view, &args.inventory(false)?)
        } else {
            app.source.snapshot(&view)
        }
    }) {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}
async fn page(State(app): State<App>, Query(args): Query<Args>) -> Response {
    run_source_work(app.snapshot_work.clone(), move || page_response(app, args)).await
}

fn page_response(app: App, args: Args) -> Response {
    if matches!(args.view.as_str(), "queues" | "timers") {
        return match args
            .view()
            .and_then(|view| app.source.inventory(&view, &args.inventory(true)?))
        {
            Ok(value) => Json(value).into_response(),
            Err(error) => error.into_response(),
        };
    }
    if args.view == "ledger" {
        if let Some(facet) = args.facet.as_deref() {
            if facet != "owner" {
                return Failure::new(400, "invalid Ledger facet").into_response();
            }
            return match args
                .owners()
                .and_then(|query| app.source.ledger_owners(&query))
            {
                Ok(value) => Json(value).into_response(),
                Err(error) => error.into_response(),
            };
        }
        return match args
            .ledger(true)
            .and_then(|query| app.source.ledger(&query))
        {
            Ok(value) => Json(value).into_response(),
            Err(error) => error.into_response(),
        };
    }
    let result = args.view().and_then(|view| {
        let before = args
            .before
            .as_deref()
            .ok_or_else(|| Failure::new(400, "before is required"))?;
        let limit = args.limit(100)?;
        app.source.page(&view, before, limit)
    });
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}
async fn item(State(app): State<App>, Query(args): Query<Args>) -> Response {
    run_source_work(app.item_work.clone(), move || item_response(app, args)).await
}

fn item_response(app: App, args: Args) -> Response {
    let result = args.view().and_then(|view| {
        app.source.item(
            &view,
            args.key
                .as_deref()
                .ok_or_else(|| Failure::new(400, "key is required"))?,
        )
    });
    match result {
        Ok(value) => {
            let bytes = value.to_string().len();
            if bytes > 8 * 1024 * 1024 {
                Failure::new(413, format!("item is {} MB", bytes.div_ceil(1024 * 1024)))
                    .into_response()
            } else {
                Json(value).into_response()
            }
        }
        Err(error) => error.into_response(),
    }
}
async fn capabilities(State(app): State<App>) -> Response {
    Json(
        app.posts
            .as_ref()
            .map_or_else(|| app.source.capabilities(), |gate| gate.capabilities()),
    )
    .into_response()
}
async fn health(State(app): State<App>) -> Response {
    Json(app.source.health()).into_response()
}
#[derive(Deserialize)]
struct EventArgs {
    views: Option<String>,
    r#gen: Option<String>,
}
/// `kind[:name]~seq,...`: the page's live views, each with the sequence its client already holds.
fn wants(list: &str) -> Result<Vec<Want>, Failure> {
    let mut out: Vec<Want> = Vec::new();
    for entry in list.split(',') {
        let (key, after) = entry
            .rsplit_once('~')
            .and_then(|(k, s)| s.parse::<u64>().ok().map(|s| (k, s)))
            .ok_or_else(|| Failure::new(400, "views must be KEY~SEQ,..."))?;
        let view = View::from_key(key)?;
        if out.iter().any(|w| w.view == view) {
            return Err(Failure::new(400, "a view is listed twice"));
        }
        out.push(Want { view, after });
    }
    if out.len() > MAX_VIEWS {
        return Err(Failure::new(
            400,
            format!("at most {MAX_VIEWS} views per stream"),
        ));
    }
    Ok(out)
}
struct Connection {
    queue: Arc<Queue>,
    generation: String,
    _connection: OwnedSemaphorePermit,
    _screens: Option<OwnedSemaphorePermit>,
    initial: bool,
    closed: bool,
    next_ping: tokio::time::Instant,
}
/// One stream per page. `Last-Event-ID` (the browser's own reconnect) overrides the query generation, and every view
/// already holds at least its sequence: the connection delivered all of their patches up to it, in order.
async fn events(
    State(app): State<App>,
    headers: HeaderMap,
    Query(args): Query<EventArgs>,
) -> Response {
    let mut wants = match args.views.as_deref().filter(|v| !v.is_empty()).map(wants) {
        Some(Ok(w)) => w,
        Some(Err(error)) => return error.into_response(),
        None => return Failure::new(400, "views is required").into_response(),
    };
    let resumed = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|c| c.split_once(':'))
        .and_then(|(g, s)| s.parse::<u64>().ok().map(|s| (g.to_owned(), s)));
    let generation = match (&resumed, args.r#gen) {
        (Some((g, seq)), _) => {
            for w in &mut wants {
                w.after = w.after.max(*seq);
            }
            g.clone()
        }
        (None, Some(g)) => g,
        (None, None) => return Failure::new(400, "gen is required").into_response(),
    };
    let connection = match app.connections.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => return Failure::new(503, "SSE connection limit reached").into_response(),
    };
    let screens = wants.iter().filter(|w| w.view.kind == "screen").count() as u32;
    let screens = if screens > 0 {
        match app.screens.clone().try_acquire_many_owned(screens) {
            Ok(p) => Some(p),
            Err(_) => return Failure::new(503, "screen subscriber limit reached").into_response(),
        }
    } else {
        None
    };
    let hub = app.source.hub();
    let queue = hub.subscribe(&wants, &generation);
    let connection = Connection {
        queue,
        generation: hub.generation.clone(),
        _connection: connection,
        _screens: screens,
        initial: true,
        closed: false,
        next_ping: tokio::time::Instant::now() + Duration::from_secs(15),
    };
    let stream = stream::unfold(connection, |mut state| async move {
        if state.closed {
            return None;
        }
        let event = if state.initial {
            state.initial = false;
            Event::default().comment(" ".repeat(2048))
        } else {
            match tokio::time::timeout_at(state.next_ping, state.queue.next()).await {
                Err(_) => {
                    state.next_ping = tokio::time::Instant::now() + Duration::from_secs(15);
                    match state.queue.idle_seq() {
                        // Nothing queued: every view holds everything through `seq`, so the ping is a cursor too.
                        Some(seq) => Event::default()
                            .event("ping")
                            .id(format!("{}:{seq}", state.generation))
                            .data(json!({"seq":seq}).to_string()),
                        None => Event::default().comment(""),
                    }
                }
                Ok(None) => return None,
                Ok(Some(Message::Gap(view, reason))) => {
                    state.closed = view.is_none();
                    let data = match view {
                        Some(view) => json!({"reason":reason,"view":view}),
                        None => json!({"reason":reason}),
                    };
                    Event::default().event("gap").data(data.to_string())
                }
                Ok(Some(Message::Screen(frame))) => {
                    Event::default().event("screen").data(frame.to_string())
                }
                Ok(Some(Message::Patch(patch, _))) if patch.source == "ui_tabs" => Event::default()
                    .event("ui_tabs")
                    .id(format!("{}:{}", state.generation, patch.seq))
                    .data(patch.value.to_string()),
                Ok(Some(Message::Patch(patch, to))) => Event::default()
                    .event("patch")
                    .id(format!("{}:{}", state.generation, patch.seq))
                    .data(json!({"to":to,"patch":patch.as_ref()}).to_string()),
            }
        };
        Some((Ok::<Event, Infallible>(event), state))
    });
    let mut response = Sse::new(stream).into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}
async fn index(headers: HeaderMap) -> Response {
    static_file("index.html", &headers)
}
async fn asset(Path(path): Path<String>, headers: HeaderMap) -> Response {
    static_file(&format!("assets/{path}"), &headers)
}
#[cfg(ui_assets)]
fn static_file(path: &str, headers: &HeaderMap) -> Response {
    use sha2::{Digest, Sha256};
    let Some(file) = ASSETS.get_file(path) else {
        return Failure::new(404, "not found").into_response();
    };
    let etag = format!("\"{:x}\"", Sha256::digest(file.contents()));
    let mut response = if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        == Some(&etag)
    {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let mime = if path.ends_with(".html") {
            "text/html; charset=utf-8"
        } else if path.ends_with(".js") {
            "text/javascript; charset=utf-8"
        } else if path.ends_with(".css") {
            "text/css; charset=utf-8"
        } else if path.ends_with(".svg") {
            "image/svg+xml"
        } else if path.ends_with(".woff2") {
            "font/woff2"
        } else {
            "application/octet-stream"
        };
        let mut response = Response::new(Body::from(file.contents()));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
        response
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(&etag).expect("static etag"),
    );
    response
}
#[cfg(not(ui_assets))]
fn static_file(path: &str, _headers: &HeaderMap) -> Response {
    let _ = Body::empty();
    let _ = header::CONTENT_TYPE;
    if path == "index.html" {
        Failure::new(
            503,
            "web assets are not built; build web/dist and rebuild crew",
        )
        .into_response()
    } else {
        Failure::new(404, "not found").into_response()
    }
}
