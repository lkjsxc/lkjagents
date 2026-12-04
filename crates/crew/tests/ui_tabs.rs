use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CREW: &str = env!("CARGO_BIN_EXE_crew");
const WAIT: Duration = Duration::from_secs(5);

struct Fixture {
    dir: PathBuf,
    addr: SocketAddr,
}

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("crew-ui-{}-{nonce}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        for entry in ["reports", "tabs"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(dir.join(entry))
                .unwrap();
        }
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        drop(crew_store::Store::open(&dir).unwrap());
        let fixture = Self { dir, addr };
        fixture.config();
        fixture
    }

    fn config(&self) {
        fs::write(self.dir.join("web.toml"), format!(
            "listen = {:?}\nstate_dir = {:?}\nallowed_hosts = [{:?}]\nallowed_origins = [{:?}]\nreports_dir = {:?}\nui_tabs_dir = {:?}\n",
            self.addr.to_string(), self.dir, self.addr.to_string(), self.origin(),
            self.dir.join("reports"), self.dir.join("tabs"),
        )).unwrap();
    }

    fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn server(&self) -> Running {
        let child = Command::new(CREW)
            .args(["ui", "--config"])
            .arg(self.dir.join("web.toml"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut running = Running(child);
        let started = Instant::now();
        loop {
            if let Some(status) = running.0.try_wait().unwrap() {
                panic!("crew ui exited at startup with {status}");
            }
            if TcpStream::connect_timeout(&self.addr, Duration::from_millis(50)).is_ok() {
                return running;
            }
            assert!(started.elapsed() < WAIT, "crew ui did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn cli(&self, args: &[&str]) -> Value {
        let output = Command::new(CREW)
            .args(["ui", "--config"])
            .arg(self.dir.join("web.toml"))
            .args(args)
            .env("CREW_NAME", "fixture-agent")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "crew ui {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Reply {
        let mut stream = TcpStream::connect_timeout(&self.addr, WAIT).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
            self.addr
        )
        .unwrap();
        for (key, value) in headers {
            write!(stream, "{key}: {value}\r\n").unwrap();
        }
        let body = body.map(Value::to_string);
        if let Some(body) = &body {
            write!(
                stream,
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            )
            .unwrap();
        }
        write!(stream, "\r\n{}", body.unwrap_or_default()).unwrap();
        Reply::new(stream)
    }

    fn read(&self, path: &str) -> (u32, Value) {
        let response = self.request("GET", path, &[], None);
        (response.status, response.json())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Reply {
    status: u32,
    headers: BTreeMap<String, String>,
    reader: BufReader<TcpStream>,
    sse_buffer: Vec<u8>,
}

impl Reply {
    fn new(socket: TcpStream) -> Self {
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
        let mut headers = BTreeMap::new();
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().into());
        }
        Self {
            status,
            headers,
            reader,
            sse_buffer: Vec::new(),
        }
    }

    fn body(mut self) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.reader.read_to_end(&mut bytes).unwrap();
        bytes
    }

    fn json(self) -> Value {
        serde_json::from_slice(&self.body()).unwrap()
    }

    fn chunk(&mut self) {
        assert_eq!(self.headers["transfer-encoding"], "chunked");
        let mut line = String::new();
        assert!(self.reader.read_line(&mut line).unwrap() > 0);
        let count = usize::from_str_radix(line.trim(), 16).unwrap();
        assert!(count > 0 && count <= 1024 * 1024, "invalid SSE chunk");
        let start = self.sse_buffer.len();
        self.sse_buffer.resize(start + count, 0);
        self.reader
            .read_exact(&mut self.sse_buffer[start..])
            .unwrap();
        let mut crlf = [0, 0];
        self.reader.read_exact(&mut crlf).unwrap();
        assert_eq!(&crlf, b"\r\n");
    }

    fn event(&mut self) -> String {
        loop {
            if let Some(end) = self
                .sse_buffer
                .windows(2)
                .position(|bytes| bytes == b"\n\n")
            {
                return String::from_utf8(self.sse_buffer.drain(..end + 2).collect()).unwrap();
            }
            self.chunk();
        }
    }

    fn until(&mut self, matches: impl Fn(&str) -> bool) -> String {
        for _ in 0..20 {
            let event = self.event();
            if matches(&event) {
                return event;
            }
        }
        panic!("expected SSE event did not arrive");
    }
}

fn event_data(event: &str) -> Value {
    let data = event
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap();
    serde_json::from_str(data).unwrap()
}

#[test]
fn owner_post_config_enables_tabs_and_the_default_cli_endpoint() {
    let fixture = Fixture::new();
    let origin = format!("https://{}", fixture.addr);
    fs::write(
        fixture.dir.join("web.toml"),
        format!(
            "listen = {:?}\nstate_dir = {:?}\nallowed_hosts = [{:?}]\nallowed_origins = [{:?}]\n\n[owner_post]\nowner = \"fixture-owner\"\norigin = {:?}\n",
            fixture.addr.to_string(), fixture.dir, fixture.addr.to_string(),
            origin, origin,
        ),
    ).unwrap();
    let _server = fixture.server();
    let output = Command::new(CREW)
        .args(["ui", "open", "--tab", "timeline"])
        .env("CREW_STATE", &fixture.dir)
        .env("CREW_NAME", "fixture-agent")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let cli: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(cli["tabs"][0]["target"], "timeline");
    assert_eq!(cli["tabs"][0]["openedBy"], "fixture-agent");
    assert_eq!(fixture.read("/api/ui/tabs"), (200, cli));
}

#[test]
fn files_reject_unsafe_paths_and_serve_only_complete_text() {
    let fixture = Fixture::new();
    let reports = fixture.dir.join("reports");
    fs::write(fixture.dir.join("outside.md"), "synthetic outside").unwrap();
    fs::write(reports.join("report #1.md"), "test\n次").unwrap();
    fs::write(reports.join("report2.json"), "{}").unwrap();
    fs::write(reports.join("forbiddenToken.md"), "synthetic blocked").unwrap();
    fs::write(reports.join(".env"), "synthetic blocked").unwrap();
    fs::write(reports.join("binary.log"), [0, 0xff]).unwrap();
    fs::write(reports.join("large.log"), vec![b'a'; 512 * 1024 + 1]).unwrap();
    symlink("../outside.md", reports.join("escape.md")).unwrap();
    let _server = fixture.server();

    let (code, result) = fixture.read("/api/files?root=reports&limit=1");
    assert_eq!(code, 200);
    assert_eq!(result["files"][0]["path"], "report #1.md");
    assert_eq!(result["nextCursor"], "reports/report #1.md");
    let (code, result) =
        fixture.read("/api/files?root=reports&limit=1&after=reports%2Freport%20%231.md");
    assert_eq!(code, 200);
    assert_eq!(result["files"][0]["path"], "report2.json");
    assert!(result["nextCursor"].is_null());

    let (code, result) = fixture.read("/api/files/read?root=reports&path=report%20%231.md");
    assert_eq!(code, 200);
    assert_eq!(result["text"], "test\n次");
    assert_eq!(result["sizeBytes"], 8);
    for (path, code) in [
        ("%2e%2e%2Foutside.md", 404),
        ("escape.md", 404),
        ("forbiddenToken.md", 404),
        (".env", 404),
        ("binary.log", 415),
        ("large.log", 413),
    ] {
        assert_eq!(
            fixture
                .read(&format!("/api/files/read?root=reports&path={path}"))
                .0,
            code
        );
        let action = json!({"action":"open","target":format!("file:reports/{}", if path == "%2e%2e%2Foutside.md" { "../outside.md" } else { path })});
        assert_eq!(
            fixture
                .request(
                    "POST",
                    "/api/ui/tabs",
                    &[
                        ("Origin", &fixture.origin()),
                        ("Sec-Fetch-Site", "same-origin")
                    ],
                    Some(&action)
                )
                .status,
            code
        );
    }
    assert_eq!(fixture.cli(&["tabs"])["rev"], 0);
}

#[test]
fn guarded_files_api_lists_rasters_and_serves_verified_bytes() {
    // Generated 1x1 grayscale PNG with IHDR, IDAT and IEND chunks and their CRCs.
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\0\0\0\0\x3a\x7e\x9b\x55\0\0\0\x0aIDAT\x78\x9c\x63\x68\0\0\0\x82\0\x81\x77\xcd\x72\xb6\0\0\0\0IEND\xae\x42\x60\x82";
    let fixture = Fixture::new();
    let reports = fixture.dir.join("reports");
    fs::write(fixture.dir.join("outside.png"), PNG).unwrap();
    fs::write(reports.join("chart #1.png"), PNG).unwrap();
    fs::write(reports.join("report.md"), "synthetic text").unwrap();
    let image_witnesses = [
        ("draw.gif", &b"GIF89a"[..], "image/gif"),
        ("photo.jpeg", &b"\xff\xd8\xff\xe0"[..], "image/jpeg"),
        ("photo.jpg", &b"\xff\xd8\xff\xe1"[..], "image/jpeg"),
        ("sample.webp", &b"RIFF\0\0\0\0WEBP"[..], "image/webp"),
    ];
    for (path, signature, _) in image_witnesses {
        fs::write(reports.join(path), signature).unwrap();
    }
    for (path, bytes) in [
        ("forbiddenToken.png", PNG),
        ("drawing.svg", &b"<svg/>"[..]),
        ("page.html", &b"<!doctype html>"[..]),
        ("spoof.png", &b"<!doctype html>"[..]),
        ("swapped.gif", PNG),
    ] {
        fs::write(reports.join(path), bytes).unwrap();
    }
    let mut large = fs::File::create(reports.join("large.png")).unwrap();
    large.write_all(PNG).unwrap();
    large.set_len(10 * 1024 * 1024 + 1).unwrap();
    symlink("../outside.png", reports.join("escape.png")).unwrap();
    symlink("chart #1.png", reports.join("alias.png")).unwrap();
    symlink("..", reports.join("escape-dir")).unwrap();
    let _server = fixture.server();

    let (status, first) = fixture.read("/api/files?root=reports&limit=1");
    assert_eq!(status, 200);
    assert_eq!(first["files"][0]["path"], "chart #1.png");
    assert_eq!(first["files"][0]["kind"], "image");
    assert_eq!(first["files"][0]["sizeBytes"], PNG.len());
    assert_eq!(first["nextCursor"], "reports/chart #1.png");
    let (status, rest) = fixture.read("/api/files?root=reports&after=reports%2Fchart%20%231.png");
    assert_eq!(status, 200);
    let rows: Vec<_> = rest["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row["path"].as_str().unwrap(), row["kind"].as_str().unwrap()))
        .collect();
    assert_eq!(
        rows,
        [
            ("draw.gif", "image"),
            ("photo.jpeg", "image"),
            ("photo.jpg", "image"),
            ("report.md", "text"),
            ("sample.webp", "image"),
        ]
    );
    assert!(rest["nextCursor"].is_null());

    let tabs = fixture.cli(&["open", "--file", "reports/chart #1.png"]);
    assert_eq!(tabs["tabs"][0]["target"], "file:reports/chart #1.png");
    let origin = fixture.origin();
    let headers = [
        ("Origin", origin.as_str()),
        ("Sec-Fetch-Site", "same-origin"),
    ];
    for (path, expected, mime) in [("chart%20%231.png", PNG, "image/png")]
        .into_iter()
        .chain(image_witnesses)
    {
        let response = fixture.request(
            "GET",
            &format!("/api/files/raw?root=reports&path={path}"),
            &headers,
            None,
        );
        assert_eq!(response.status, 200, "{path}");
        assert_eq!(response.headers["content-type"], mime);
        assert_eq!(response.headers["x-content-type-options"], "nosniff");
        assert_eq!(
            response.headers["content-security-policy"],
            "default-src 'none'; sandbox"
        );
        assert_eq!(response.headers["cache-control"], "private, no-store");
        assert_eq!(response.body(), expected, "{path}");
    }
    assert_eq!(
        fixture.read("/api/files/read?root=reports&path=chart%20%231.png"),
        (415, json!({"error":"Not a text file"}))
    );
    for (path, status) in [
        ("spoof.png", 415),
        ("swapped.gif", 415),
        ("report.md", 415),
        ("large.png", 413),
        ("escape.png", 404),
        ("alias.png", 404),
        ("escape-dir%2Foutside.png", 404),
        ("%2e%2e%2foutside.png", 404),
        ("%2foutside.png", 404),
        ("forbiddenToken.png", 404),
        ("drawing.svg", 404),
        ("page.html", 404),
    ] {
        assert_eq!(
            fixture
                .read(&format!("/api/files/raw?root=reports&path={path}"))
                .0,
            status,
            "{path}"
        );
    }
    let raw = "/api/files/raw?root=reports&path=chart%20%231.png";
    assert_eq!(
        fixture
            .request("GET", raw, &[("Sec-Fetch-Site", "cross-site")], None)
            .status,
        403
    );
    assert_eq!(fixture.request("POST", raw, &headers, None).status, 405);
}

#[test]
fn cli_and_owner_browser_share_durable_tabs_on_one_event_stream() {
    let fixture = Fixture::new();
    let store = crew_store::Store::open(&fixture.dir).unwrap();
    let append_feed = |marker| {
        store
            .connection
            .execute(
                "INSERT INTO events(at,kind,metadata) VALUES(?1,'fixture',?2)",
                [
                    chrono::Utc::now().to_rfc3339(),
                    json!({"text": marker}).to_string(),
                ],
            )
            .unwrap();
    };
    append_feed("generated initial feed marker");
    fs::write(fixture.dir.join("reports/run.md"), "generated report").unwrap();
    let server = fixture.server();
    let head = fixture.request("GET", "/api/ui/tabs", &[], None);
    let generation = head.headers["x-crew-generation"].clone();
    let seq = head.headers["x-crew-sequence"].clone();
    assert_eq!(head.json(), json!({"tabs":[],"activeTabId":null,"rev":0}));
    let events_path = format!("/api/events?views=feed~{seq},ui_tabs~{seq}&gen={generation}");
    let mut events = fixture.request("GET", &events_path, &[], None);
    assert_eq!(events.status, 200);
    assert!(events.event().starts_with(':'));

    let open = json!({"action":"open","target":"files","actor":"browser-fixture"});
    assert_eq!(
        fixture
            .request("POST", "/api/ui/tabs", &[], Some(&open))
            .status,
        403
    );
    assert_eq!(
        fixture
            .request(
                "POST",
                "/api/ui/tabs",
                &[
                    ("Origin", "http://example.test"),
                    ("Sec-Fetch-Site", "cross-site")
                ],
                Some(&open)
            )
            .status,
        403
    );
    let origin = fixture.origin();
    assert_eq!(
        fixture
            .request(
                "POST",
                "/api/ui/tabs",
                &[("Origin", &origin), ("Sec-Fetch-Site", "none")],
                Some(&open)
            )
            .status,
        403
    );
    let browser = fixture.request(
        "POST",
        "/api/ui/tabs",
        &[("Origin", &origin), ("Sec-Fetch-Site", "same-origin")],
        Some(&open),
    );
    assert_eq!(browser.status, 200);
    let browser = browser.json();
    let browser_id = browser["activeTabId"].as_str().unwrap();
    assert_eq!(browser["rev"], 1);
    let browser_event = events.until(|event| event.contains("event: ui_tabs"));
    assert!(browser_event.contains(&format!("id: {generation}:")));
    assert_eq!(event_data(&browser_event), browser);

    let cli = fixture.cli(&[
        "open",
        "--file",
        "reports/run.md",
        "--title",
        "Generated report",
        "--no-focus",
    ]);
    assert_eq!(cli["rev"], 2);
    assert_eq!(cli["activeTabId"], browser_id);
    assert_eq!(cli["tabs"][1]["openedBy"], "fixture-agent");
    assert_eq!(cli["tabs"][1]["title"], "Generated report");
    assert_eq!(cli["tabs"][1]["target"], "file:reports/run.md");
    let report_id = cli["tabs"][1]["id"].as_str().unwrap();
    assert_eq!(
        event_data(&events.until(|event| event.contains("event: ui_tabs"))),
        cli
    );

    append_feed("generated follow-up feed marker");
    let feed_event = events.until(|event| event.contains("generated follow-up feed marker"));
    assert!(feed_event.contains("event: patch"));
    let feed = event_data(&feed_event);
    assert_eq!(feed["to"], json!(["feed"]));
    assert_eq!(feed["patch"]["source"], "feed");

    assert_eq!(
        fixture.cli(&["open", "--file", "reports/run.md", "--no-focus"]),
        cli
    );
    let focused = fixture.cli(&["focus", report_id]);
    assert_eq!(focused["activeTabId"], report_id);
    assert_eq!(focused["rev"], 3);
    assert_eq!(fixture.cli(&["focus", report_id]), focused);
    let stream = fixture.cli(&["open", "--stream", "fixture-agent", "--no-focus"]);
    assert_eq!(stream["tabs"][2]["target"], "stream:fixture-agent");
    let post = fixture.cli(&["open", "--tab", "post", "--no-focus"]);
    assert_eq!(post["tabs"][3]["target"], "post");
    assert_eq!(fixture.cli(&["close", browser_id])["rev"], 6);
    let closed = fixture.cli(&["close", report_id]);
    assert_eq!(closed["activeTabId"], post["tabs"][3]["id"]);
    assert_eq!(fixture.cli(&["close", report_id]), closed);
    assert_eq!(fixture.cli(&["tabs"]), closed);
    assert_eq!(
        fs::symlink_metadata(fixture.dir.join("tabs/ui-tabs.sock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(fixture.dir.join("tabs/ui-tabs.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let mut replay = fixture.request("GET", &events_path, &[], None);
    assert_eq!(
        event_data(&replay.until(|event| event.contains("event: ui_tabs"))),
        browser
    );
    drop(replay);
    drop(events);
    drop(server);

    let _replacement = fixture.server();
    let restored = fixture.request("GET", "/api/ui/tabs", &[], None);
    assert_ne!(restored.headers["x-crew-generation"], generation);
    assert_eq!(restored.json(), closed);
    assert_eq!(fixture.cli(&["tabs"]), closed);
}
