use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::Response,
};
use std::sync::Arc;

pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

#[derive(Clone, Debug)]
pub struct Policy {
    pub hosts: Vec<String>,
    pub origins: Vec<String>,
    pub learn_hosts: bool,
    pub audit: bool,
}
impl Policy {
    pub fn validate(&self) -> Result<(), String> {
        if self.learn_hosts {
            return Ok(());
        }
        if self.hosts.is_empty() {
            return Err("allowed_hosts is empty (set it from the G4 result)".into());
        }
        if self.origins.is_empty() {
            return Err("allowed_origins is empty (set it from the G4 result)".into());
        }
        Ok(())
    }
}

fn value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

pub(crate) fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let all = headers.get_all(name);
    let mut values = all.iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

pub fn rejection(
    policy: &Policy,
    method: &Method,
    path: &str,
    h: &HeaderMap,
) -> Option<StatusCode> {
    let host = value(h, "host").unwrap_or("");
    if !policy.learn_hosts && !policy.hosts.iter().any(|x| x.eq_ignore_ascii_case(host)) {
        return Some(StatusCode::MISDIRECTED_REQUEST);
    }
    if method != Method::GET && method != Method::HEAD {
        return Some(StatusCode::METHOD_NOT_ALLOWED);
    }
    if h.contains_key(header::UPGRADE) {
        return Some(StatusCode::BAD_REQUEST);
    }
    if !policy.learn_hosts
        && h.contains_key(header::ORIGIN)
        && !policy
            .origins
            .iter()
            .any(|x| Some(x.as_str()) == value(h, "origin"))
    {
        return Some(StatusCode::FORBIDDEN);
    }
    let navigation = path == "/"
        && value(h, "sec-fetch-mode") == Some("navigate")
        && value(h, "sec-fetch-dest") == Some("document");
    if !navigation
        && h.contains_key("sec-fetch-site")
        && !matches!(value(h, "sec-fetch-site"), Some("same-origin" | "none"))
    {
        return Some(StatusCode::FORBIDDEN);
    }
    None
}

pub fn security_headers(h: &mut HeaderMap) {
    for (name, val) in [
        ("content-security-policy", CSP),
        ("x-frame-options", "DENY"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-resource-policy", "same-origin"),
        ("cross-origin-opener-policy", "same-origin"),
    ] {
        h.insert(name, HeaderValue::from_static(val));
    }
}

pub async fn guard(State(policy): State<Arc<Policy>>, request: Request, next: Next) -> Response {
    admit(&policy, None, false, request, next).await
}

pub(crate) async fn admit(
    policy: &Policy,
    posts: Option<&crate::owner_post::Gate>,
    tabs: bool,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    let audit = policy.audit.then(|| {
        let h = request.headers();
        serde_json::json!({
            "ts": chrono::Utc::now().to_rfc3339(),
            "method": request.method().as_str(),"path":path,
            "host":value(h,"host"),"x_forwarded_host":value(h,"x-forwarded-host"),
            "x_forwarded_proto":value(h,"x-forwarded-proto"),"origin":value(h,"origin"),
            "sec_fetch_site":value(h,"sec-fetch-site"),"sec_fetch_mode":value(h,"sec-fetch-mode"),
            "sec_fetch_dest":value(h,"sec-fetch-dest"),"upgrade":value(h,"upgrade")
        })
    });
    let headers = request.headers();
    let refused = match (request.method(), path.as_str()) {
        (&Method::POST, "/api/posts") if posts.is_some() => {
            rejection(policy, &Method::GET, &path, headers)
                .or_else(|| posts.and_then(|gate| gate.rejection(headers)))
        }
        (&Method::POST, "/api/ui/tabs") if tabs => rejection(policy, &Method::GET, &path, headers)
            .or_else(|| {
                (single_header(headers, "host").is_none()
                    || single_header(headers, "sec-fetch-site") != Some("same-origin")
                    || !single_header(headers, "origin").is_some_and(|origin| {
                        policy.origins.iter().any(|allowed| allowed == origin)
                    }))
                .then_some(StatusCode::FORBIDDEN)
            }),
        _ => rejection(policy, request.method(), &path, headers),
    };
    let mut response = if let Some(code) = refused {
        let mut r = Response::new(Body::empty());
        *r.status_mut() = code;
        if code == StatusCode::MISDIRECTED_REQUEST {
            r.headers_mut()
                .insert(header::CONNECTION, HeaderValue::from_static("close"));
        }
        if code == StatusCode::METHOD_NOT_ALLOWED {
            r.headers_mut().insert(
                header::ALLOW,
                HeaderValue::from_static(if tabs && path == "/api/ui/tabs" {
                    "GET, HEAD, POST"
                } else {
                    "GET, HEAD"
                }),
            );
        }
        r
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    security_headers(headers);
    if path.starts_with("/api/") {
        let cache_control = match path.as_str() {
            "/api/events" => "no-store, no-cache, no-transform",
            "/api/files/raw" if tabs => {
                headers.insert(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static("default-src 'none'; sandbox"),
                );
                "private, no-store"
            }
            _ => "no-store",
        };
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control),
        );
    }
    if let Some(mut audit) = audit {
        audit["status"] = serde_json::json!(response.status().as_u16());
        eprintln!("{audit}");
    }
    response
}
