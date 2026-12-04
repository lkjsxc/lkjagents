use super::*;
use axum::{
    body::{Body, Bytes},
    middleware,
};
use crew_store::Store;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::Path,
};
use tower::ServiceExt;

const HOST: &str = "fixture.example";
const ORIGIN: &str = "https://fixture.example";
const KEY: &str = "attachment-fixture";
const TEXT: &str = "  合成入力\n";
const BOUNDARY: &str = "crew-disposable-multipart-witness";

struct Fixture {
    root: PathBuf,
    gate: Arc<Gate>,
    app: Router,
}

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("crew-post-upload-{:032x}", rand::random::<u128>()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        Store::open(&root).unwrap();
        let config = crate::dto::Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            state_dir: root.clone(),
            allowed_hosts: vec![HOST.into()],
            allowed_origins: vec![ORIGIN.into()],
            owner_post: Some(Config {
                owner: "fixture-owner".into(),
                origin: ORIGIN.into(),
            }),
            reports_dir: None,
            ui_tabs_dir: None,
        };
        let policy = config.policy();
        let gate = Arc::new(Gate::new(&config, config.owner_post.as_ref().unwrap()));
        let app = routes(gate.clone()).layer(middleware::from_fn({
            let gate = gate.clone();
            move |request, next| {
                let gate = gate.clone();
                let policy = policy.clone();
                async move { crate::guard::admit(&policy, Some(&gate), false, request, next).await }
            }
        }));
        Self { root, gate, app }
    }

    fn request(&self, body: Body) -> Request {
        Request::builder()
            .method("POST")
            .uri("/api/posts")
            .header("host", HOST)
            .header("origin", ORIGIN)
            .header("sec-fetch-site", "same-origin")
            .header("x-crew-page-token", &self.gate.token)
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(body)
            .unwrap()
    }

    async fn status(&self, body: Vec<u8>) -> u16 {
        self.app
            .clone()
            .oneshot(self.request(Body::from(body)))
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    fn count(&self, table: &str) -> i64 {
        Store::read(&self.root)
            .unwrap()
            .connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn manifest(name: &str, bytes: &[u8]) -> Attachment {
    Attachment {
        name: name.into(),
        mime: "image/png".into(),
        size: bytes.len(),
        sha256: format!("{:x}", Sha256::digest(bytes)),
    }
}

fn upload(declared: &[Attachment], parts: &[&[u8]]) -> Vec<u8> {
    let meta = json!({"key":KEY,"text":TEXT,"attachments":declared});
    let mut body =
        format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"meta\"\r\n\r\n{meta}\r\n")
            .into_bytes();
    for bytes in parts {
        body.extend_from_slice(format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"ignored\"\r\n\r\n"
        ).as_bytes());
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

async fn settle(root: &Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let mut db = Store::open(root).unwrap().connection;
        let tx = db.transaction().unwrap();
        let row = tx.query_row("SELECT id,body FROM commands", [], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        });
        if let Ok((id, body)) = row {
            let at = "2026-11-27T00:00:00Z";
            let result =
                owner_posts::apply(&tx, root, &id, &serde_json::from_str(&body).unwrap(), at)
                    .unwrap();
            tx.execute(
                "UPDATE commands SET result=? WHERE id=?",
                [result.to_string(), id],
            )
            .unwrap();
            tx.commit().unwrap();
            return;
        }
        drop(tx);
        assert!(
            tokio::time::Instant::now() < deadline,
            "Post was never admitted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn concurrent_exact_upload_has_one_receipt_and_changed_bytes_conflict() {
    let fixture = Fixture::new();
    let png = b"\x89PNG\r\n\x1a\nsynthetic attachment";
    let second = b"a different extension";
    let first_manifest = manifest("見本.png", png);
    let second_manifest = manifest("next.png", second);
    let wire = upload(&[first_manifest.clone(), second_manifest], &[png, second]);
    let first = fixture
        .app
        .clone()
        .oneshot(fixture.request(Body::from(wire.clone())));
    let second = fixture
        .app
        .clone()
        .oneshot(fixture.request(Body::from(wire)));
    let (one, two, ()) = tokio::join!(first, second, settle(&fixture.root));
    let receipt = async |response: axum::response::Response| {
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_slice::<Value>(&response.into_body().collect().await.unwrap().to_bytes())
            .unwrap()
    };
    let expected = json!({"id":1,"at":"2026-11-27T00:00:00Z"});
    assert_eq!(receipt(one.unwrap()).await, expected);
    assert_eq!(receipt(two.unwrap()).await, expected);

    let different = b"changed";
    assert_eq!(
        fixture
            .status(upload(&[manifest("見本.png", different)], &[different]))
            .await,
        409
    );
    let same_bytes_other_name = manifest("renamed.png", png);
    assert_eq!(
        fixture
            .status(upload(
                &[
                    same_bytes_other_name,
                    manifest("next.png", b"a different extension")
                ],
                &[png, b"a different extension"]
            ))
            .await,
        409
    );
    assert_eq!(fixture.count("commands"), 1);
    assert_eq!(fixture.count("mail"), 1);

    let (command, mail, hash): (String, String, String) = Store::read(&fixture.root)
        .unwrap()
        .connection
        .query_row(
            "SELECT body,json_extract(row,'$.text'),body_hash FROM commands,mail",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let command: Value = serde_json::from_str(&command).unwrap();
    let identity = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&["fixture-owner", KEY]).unwrap())
    );
    let path = fixture
        .root
        .join("attachments")
        .join(identity)
        .join(format!("00-{}.png", first_manifest.sha256));
    assert_eq!(command["text"], TEXT);
    assert_eq!(command["attachments"][0]["path"], json!(path));
    assert_eq!(fs::read(&path).unwrap(), png);
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
        0o700
    );
    assert!(mail.starts_with(&format!("{TEXT}\n\nAttachments (2):\n- name: \"見本.png\"")));
    assert!(mail.contains(path.to_str().unwrap()));
    assert_eq!(hash, format!("{:x}", Sha256::digest(mail)));
    assert_eq!(
        fs::read_dir(fixture.root.join("attachments/.staging"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn validates_guards_limits_and_storage_before_admission() {
    let fixture = Fixture::new();
    for (header, value, expected) in [
        ("host", "other.example", 421),
        ("origin", "https://other.example", 403),
        ("sec-fetch-site", "cross-site", 403),
        ("x-crew-page-token", "wrong", 403),
    ] {
        let stream = futures_util::stream::poll_fn(
            |_| -> std::task::Poll<Option<Result<Bytes, std::io::Error>>> {
                panic!("unauthorized request body was polled");
            },
        );
        let mut request = fixture.request(Body::from_stream(stream));
        request.headers_mut().insert(header, value.parse().unwrap());
        assert_eq!(
            fixture
                .app
                .clone()
                .oneshot(request)
                .await
                .unwrap()
                .status()
                .as_u16(),
            expected
        );
    }
    assert!(!fixture.root.join("attachments").exists());
    let bytes = b"fixture";
    let valid = manifest("sample.png", bytes);
    assert_eq!(
        fixture
            .status(upload(&[manifest("../bad", bytes)], &[bytes]))
            .await,
        400
    );
    assert_eq!(
        fixture
            .status(upload(std::slice::from_ref(&valid), &[b"changed"]))
            .await,
        400
    );
    assert_eq!(
        fixture
            .status(upload(std::slice::from_ref(&valid), &[]))
            .await,
        400
    );
    assert_eq!(
        fixture.status(upload(&vec![valid.clone(); 5], &[])).await,
        413
    );
    let mut big = valid.clone();
    big.size = owner_posts::MAX_ATTACHMENT_BYTES + 1;
    let response = fixture
        .app
        .clone()
        .oneshot(fixture.request(Body::from(upload(&[big.clone()], &[]))))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("Attachments must total 1 GiB or less.")
    );
    big.size = usize::MAX;
    assert_eq!(
        fixture
            .status(upload(&[big.clone(), big.clone()], &[]))
            .await,
        413
    );
    big.size = owner_posts::MAX_ATTACHMENT_BYTES / 2;
    assert_eq!(fixture.status(upload(&vec![big; 3], &[])).await, 413);
    let oversized = vec![0; 64 * 1024];
    assert_eq!(
        fixture
            .status(upload(std::slice::from_ref(&valid), &[&oversized]))
            .await,
        400
    );

    let small = upload(std::slice::from_ref(&valid), &[bytes]);
    let epilogue_len = attachments::BODY_LIMIT + 1 - small.len();
    let chunk = Bytes::from(vec![0; 64 * 1024]);
    let stream = futures_util::stream::iter(
        std::iter::once(Ok::<Bytes, std::io::Error>(small.into()))
            .chain(
                (0..epilogue_len.div_ceil(chunk.len()))
                    .map(|i| Ok(chunk.slice(..(epilogue_len - i * chunk.len()).min(chunk.len())))),
            )
            .collect::<Vec<_>>(),
    );
    let request = fixture.request(Body::from_stream(stream));
    assert_eq!(
        fixture.app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        fs::read_dir(fixture.root.join("attachments/.staging"))
            .unwrap()
            .count(),
        0
    );

    let capacity = fixture.root.join("attachments").join("fixture-capacity");
    fs::DirBuilder::new().mode(0o700).create(&capacity).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(capacity.join("occupancy"))
        .unwrap()
        .set_len(2 * 1024 * 1024 * 1024)
        .unwrap();
    assert_eq!(
        fixture
            .status(upload(std::slice::from_ref(&valid), &[bytes]))
            .await,
        503
    );
    fs::remove_dir_all(capacity).unwrap();
    let target = owner_posts::directory(
        &fixture.root,
        &owner_posts::identity("fixture-owner", KEY, TEXT, true).unwrap(),
    );
    std::os::unix::fs::symlink(&fixture.root, &target).unwrap();
    assert_eq!(fixture.status(upload(&[valid], &[bytes])).await, 503);
    assert_eq!(fixture.count("commands"), 0);
    assert_eq!(fixture.count("mail"), 0);
}

#[tokio::test]
async fn refuses_unterminated_multipart_framing_without_reading_whole_body() {
    let fixture = Fixture::new();
    let chunk = Bytes::from(vec![b'a'; 16 * 1024]);
    for prefix in [
        Vec::new(),
        format!("--{BOUNDARY}\r\nContent-Disposition: ").into_bytes(),
    ] {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = count.clone();
        let chunk = chunk.clone();
        let stream = futures_util::stream::iter(std::iter::once(Ok::<_, std::io::Error>(
            Bytes::from(prefix),
        )))
        .chain(futures_util::stream::repeat_with(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(chunk.clone())
        }));
        let response = fixture
            .app
            .clone()
            .oneshot(fixture.request(Body::from_stream(stream)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(count.load(std::sync::atomic::Ordering::Relaxed) <= 6);
    }
}
