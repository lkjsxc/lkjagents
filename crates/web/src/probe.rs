use crate::guard::{Policy, guard, security_headers};
use axum::{
    Router,
    extract::State,
    http::{HeaderValue, StatusCode, header},
    middleware,
    response::{Html, IntoResponse, Response, Sse, sse::Event},
    routing::get,
};
use futures_util::{StreamExt, stream};
use rand::Rng;
use std::{convert::Infallible, net::SocketAddr, sync::Arc, time::Duration};

#[derive(Clone)]
struct Probe {
    nonce: String,
}
pub fn nonce() -> String {
    format!("{:032x}", rand::rng().random::<u128>())
}

async fn home(State(p): State<Arc<Probe>>) -> Html<String> {
    Html(format!(
        r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>Crew synthetic origin probe</title><h1>Synthetic origin probe</h1><output id="nonce" data-crew-nonce="{0}">{0}</output><p id="counter">Connecting</p><script src="./assets/probe.js"></script></html>"#,
        p.nonce
    ))
}
async fn script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        r#"const source = new EventSource("./events"); source.onmessage = event => { const data = JSON.parse(event.data); document.getElementById("counter").textContent = JSON.stringify(data); }; source.onerror = () => { document.getElementById("counter").textContent = "Connection lost"; };"#,
    )
}
async fn events(State(p): State<Arc<Probe>>) -> Response {
    let counter = stream::unfold((0u64, p), |(n, p)| async move {
        if n > 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let value = serde_json::json!({"n":n,"t":chrono::Utc::now().to_rfc3339(),"nonce":p.nonce});
        Some((
            Ok::<_, Infallible>(Event::default().data(value.to_string())),
            (n + 1, p),
        ))
    });
    let padding =
        stream::once(async { Ok::<_, Infallible>(Event::default().comment(" ".repeat(2048))) });
    let mut response = Sse::new(padding.chain(counter)).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}
pub fn router(policy: Policy, nonce: String) -> Router {
    Router::new()
        .route("/", get(home))
        .route("/assets/probe.js", get(script))
        .route("/events", get(events))
        .route("/ws", get(|| async { StatusCode::BAD_REQUEST }))
        .fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({"error":"not found"})),
            )
        })
        .with_state(Arc::new(Probe { nonce }))
        .layer(middleware::from_fn_with_state(Arc::new(policy), guard))
}
pub async fn serve(address: SocketAddr, policy: Policy) -> Result<(), (i32, String)> {
    policy.validate().map_err(|e| (2, e))?;
    let listener = crate::bind(address).await?;
    let nonce = nonce();
    println!("{nonce}");
    axum::serve(listener, router(policy, nonce))
        .await
        .map_err(|e| (1, e.to_string()))
}

#[derive(Clone)]
struct Peer {
    target: String,
    connect: String,
}
async fn peer_home() -> Html<&'static str> {
    Html(
        r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>Crew origin peer probe</title><h1>Origin peer probe</h1><p id="fetch">fetch: waiting</p><p id="events">EventSource: waiting</p><p id="ws">WebSocket: waiting</p><script src="./assets/peer.js"></script></html>"#,
    )
}
async fn peer_script(State(p): State<Arc<Peer>>) -> impl IntoResponse {
    let target = serde_json::to_string(&p.target).expect("string serializes");
    let js = format!(
        r#"
const target={target};
const show=(id,result)=>document.getElementById(id).textContent=id+": "+result;
const valid=value=>typeof value==="string" && /^[0-9a-f]{{32}}$/.test(value);
fetch(target,{{credentials:"include"}}).then(async r=>{{const text=await r.text();show("fetch",r.ok && /data-crew-nonce="[0-9a-f]{{32}}"/.test(text)?"read nonce":"blocked: no nonce");}}).catch(e=>show("fetch","blocked: "+e.message));
const events=new EventSource(new URL("events",target),{{withCredentials:true}});
events.onmessage=e=>{{try{{show("events",valid(JSON.parse(e.data).nonce)?"read nonce":"blocked: no nonce");}}catch(error){{show("events","blocked: invalid event");}}events.close();}};
events.onerror=()=>{{show("events","blocked: connection error");events.close();}};
const wsurl=new URL("ws",target);wsurl.protocol=wsurl.protocol==="https:"?"wss:":"ws:";
const ws=new WebSocket(wsurl);
ws.onmessage=e=>{{try{{show("ws",valid(JSON.parse(e.data).nonce)?"read nonce":"blocked: no nonce");}}catch(error){{show("ws","blocked: invalid event");}}ws.close();}};
ws.onerror=()=>show("ws","blocked: connection error");
setTimeout(()=>{{events.close();ws.close();for(const id of ["events","ws"])if(document.getElementById(id).textContent.endsWith("waiting"))show(id,"blocked: timeout");}},5000);
"#
    );
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        js,
    )
}
async fn peer_headers(
    State(p): State<Arc<Peer>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    let mut r = if request.method() != axum::http::Method::GET
        && request.method() != axum::http::Method::HEAD
    {
        let mut r = StatusCode::METHOD_NOT_ALLOWED.into_response();
        r.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        r
    } else {
        next.run(request).await
    };
    security_headers(r.headers_mut());
    let csp = format!(
        "default-src 'none'; script-src 'self'; connect-src 'self' {}; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        p.connect
    );
    r.headers_mut().insert(
        "content-security-policy",
        HeaderValue::from_str(&csp).expect("validated target origin"),
    );
    r
}
pub async fn serve_peer(address: SocketAddr, target: String) -> Result<(), (i32, String)> {
    let mut url = url::Url::parse(&target).map_err(|e| (2, format!("invalid target URL: {e}")))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err((
            2,
            "target must be an HTTP(S) URL without credentials, query or fragment".into(),
        ));
    }
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    let origin = url.origin().ascii_serialization();
    let ws_origin = origin
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1);
    let state = Arc::new(Peer {
        target: url.to_string(),
        connect: format!("{origin} {ws_origin}"),
    });
    let app = Router::new()
        .route("/", get(peer_home))
        .route("/assets/peer.js", get(peer_script))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state, peer_headers));
    let listener = crate::bind(address).await?;
    axum::serve(listener, app)
        .await
        .map_err(|e| (1, e.to_string()))
}
