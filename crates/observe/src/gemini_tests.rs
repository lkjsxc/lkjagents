use super::*;
use chrono::Utc;
use std::os::unix::fs::symlink;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "crew-gemini-runs-{}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn run(&self, name: &str) -> PathBuf {
        let dir = self.0.join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read(&self) -> Value {
        Runs::new(self.0.clone()).read(None, PAGE_ROWS).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(dir: &Path, name: &str, data: Value) {
    fs::write(dir.join(name), data.to_string()).unwrap();
}

fn saved_turn(url: &str) -> Value {
    json!({
        "version": 1, "origin": WEB, "model": "neon", "url": url,
        "prompt_sha256": "d".repeat(64), "attempt": "b".repeat(32),
    })
}

fn running(dir: &Path) -> File {
    let lock = File::create(dir.join("00.running.lock")).unwrap();
    let probe = libc::flock {
        l_type: libc::F_WRLCK as _,
        l_whence: libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    // SAFETY: the fixture exclusively owns this descriptor and supplies an initialized flock.
    assert_eq!(
        unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_OFD_SETLK, &probe) },
        0
    );
    lock
}

#[test]
fn reads_web_answers_and_owned_links_without_forwarding_artifacts() {
    let fixture = Fixture::new();
    let web = fixture.run("ask-web");
    write(
        &web,
        "00.run.json",
        json!({
            "app": "web", "model": "neon", "stage": "response", "submitted": true,
            "at": "2026-11-25T23:00:00+09:00", "prompt": "Explain the full proof. api_key: fixture-password",
        }),
    );
    let _lock = running(&web);
    assert_eq!(fixture.read()["runs"][0]["status"], "working");
    write(
        &web,
        "01.result.json",
        json!({
            "app": "web", "model": "neon", "state": "readable", "meta": "internal-meta",
        }),
    );
    write(
        &web,
        "web-turn.json",
        saved_turn("https://gemini.google.com/app/owned_fixture"),
    );
    fs::write(
        web.join("01.raw.md"),
        "The answer. Contact fixture@example.invalid or https://private.invalid/",
    )
    .unwrap();
    fs::write(web.join("session.log"), "private log line").unwrap();
    let snapshot = fixture.read();
    let row = &snapshot["runs"][0];
    assert_eq!(row["app"], "gemini.google.com");
    assert_eq!(row["model"], "neon");
    assert_eq!(row["status"], "done");
    assert_eq!(row["stage"], "response");
    assert_eq!(row["submitted"], true);
    assert_eq!(row["at"], "2026-11-25T14:00:00.000Z");
    assert_eq!(row["prompt"], "Explain the full proof. [credential]");
    assert_eq!(row["excerpt"], "The answer. Contact [email] or [url]");
    assert_eq!(row["url"], "https://gemini.google.com/app/owned_fixture");
    let wire = snapshot.to_string();
    for private in [
        "ask-web",
        "internal-meta",
        "private log line",
        "prompt_sha256",
    ] {
        assert!(!wire.contains(private));
    }
    write(
        &web,
        "web-turn.json",
        saved_turn("https://gemini.google.com/app/owned_fixture?key=x"),
    );
    assert!(fixture.read()["runs"][0]["url"].is_null());
}

#[test]
fn studio_progress_uses_live_lock_and_terminal_results_override_it() {
    let fixture = Fixture::new();
    let studio = fixture.run("brief-studio");
    let run = json!({"app": "studio", "model": "argon", "prompt": "Summarize the fixture",
        "stage": "dispatch", "submitted": false});
    write(&studio, "00.run.json", run.clone());
    let lock = running(&studio);
    let snapshot = fixture.read();
    let row = &snapshot["runs"][0];
    assert_eq!(row["app"], "aistudio.google.com");
    assert_eq!(row["model"], "argon");
    assert_eq!(row["status"], "working");
    assert_eq!(row["stage"], "dispatch");
    assert_eq!(row["submitted"], false);
    assert_eq!(row["prompt"], "Summarize the fixture");
    drop(lock);
    assert_eq!(fixture.read()["runs"][0]["status"], "interrupted");

    write(
        &studio,
        "01.result.json",
        json!({
            "app": "studio", "model": "argon", "state": "provider_refused", "stage": "response",
            "reason": "Denied by fixture",
        }),
    );
    write(
        &studio,
        "02.evidence.json",
        json!({
            "app": "studio", "origin": "studio", "disposition": "provider_refused",
            "submission_confirmed": true, "excerpt": "Quota reached. token=fixture-value",
        }),
    );
    let snapshot = fixture.read();
    let row = &snapshot["runs"][0];
    assert_eq!(row["status"], "failed");
    assert_eq!(row["submitted"], true);
    assert_eq!(row["excerpt"], "Quota reached. [credential]");

    write(
        &studio,
        "02.evidence.json",
        json!({
            "app": "studio", "origin": "studio", "disposition": "provider_refused",
            "account_overlay": true, "excerpt": "private account control",
        }),
    );
    assert_eq!(
        fixture.read()["runs"][0]["excerpt"],
        "Gemini did not return an answer."
    );

    write(
        &studio,
        "01.result.json",
        json!({
            "app": "studio", "model": "argon", "state": "readable",
        }),
    );
    fs::write(studio.join("01.raw.md"), "A Studio answer.").unwrap();
    let snapshot = fixture.read();
    assert_eq!(snapshot["runs"][0]["status"], "done");
    assert_eq!(snapshot["runs"][0]["excerpt"], "A Studio answer.");
    assert!(snapshot["runs"][0]["url"].is_null());
}

#[test]
fn only_prompt_bound_web_readback_settles_a_deadline() {
    let fixture = Fixture::new();
    let web = fixture.run("pack-summary-web");
    let recovered = fixture.run("pack-summary-web/readback");
    write(
        &web,
        "01.result.json",
        json!({
            "app": "web", "model": "hydrogen", "state": "deadline", "stage": "response",
        }),
    );
    write(
        &web,
        "web-turn.json",
        saved_turn("https://gemini.google.com/app/owned"),
    );
    write(
        &recovered,
        "01.result.json",
        json!({"app": "web", "model": "hydrogen", "state": "readable"}),
    );
    fs::write(recovered.join("01.raw.md"), "Saved result.").unwrap();

    write(
        &recovered,
        "02.evidence.json",
        json!({"origin": "web", "stage": "readback", "attempt": "c".repeat(32)}),
    );
    assert_eq!(fixture.read()["runs"][0]["status"], "deadline");
    write(
        &recovered,
        "02.evidence.json",
        json!({"origin": "web", "stage": "readback", "attempt": "b".repeat(32)}),
    );
    let snapshot = fixture.read();
    let row = &snapshot["runs"][0];
    assert_eq!(row["status"], "done");
    assert_eq!(row["stage"], "readback");
    assert_eq!(row["excerpt"], "Saved result.");
    assert!(row["prompt"].is_null());
}

#[test]
fn discovers_daily_gemini_runs_but_skips_other_nested_directories() {
    let fixture = Fixture::new();
    let result =
        json!({"app": "web", "model": "neon", "state": "provider_refused", "stage": "consent"});
    for name in [
        "example_language-daily/2026-11-25",
        "example_language-daily/tmp",
        "attempts/2026-11-25",
    ] {
        write(&fixture.run(name), "01.result.json", result.clone());
    }
    let snapshot = fixture.read();
    assert_eq!(snapshot["runs"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["runs"][0]["status"], "failed");
    assert_eq!(
        snapshot["runs"][0]["excerpt"],
        "Google requires a consent decision."
    );
}

#[test]
fn pages_every_run_with_bounded_fields_and_confined_artifacts() {
    let fixture = Fixture::new();
    let outside = Fixture::new();
    fs::write(
        outside.0.join("01.result.json"),
        r#"{"state":"readable","app":"web"}"#,
    )
    .unwrap();
    fs::write(
        outside.0.join("outside"),
        "This must stay outside the observer",
    )
    .unwrap();
    let escaped = fixture.run("ask-link");
    symlink(
        outside.0.join("01.result.json"),
        escaped.join("01.result.json"),
    )
    .unwrap();
    symlink(&outside.0, fixture.0.join("ask-linked-directory")).unwrap();
    let count = PAGE_ROWS * 2 + 1;
    for n in 0..count {
        let dir = fixture.run(&format!("brief-page-{n}"));
        write(
            &dir,
            "00.run.json",
            json!({
                "app": "studio", "model": "neon", "stage": "response", "prompt": "\"字".repeat(2000),
            }),
        );
        write(
            &dir,
            "01.result.json",
            json!({"app": "studio", "model": "neon", "state": "readable"}),
        );
        if n == 0 {
            symlink(outside.0.join("outside"), dir.join("01.raw.md")).unwrap();
        } else {
            fs::write(dir.join("01.raw.md"), "漢字 \" ".repeat(3000)).unwrap();
        }
    }
    let source = Runs::new(fixture.0.clone());
    let expected = source.read(None, count).unwrap();
    let mut actual = Vec::new();
    let mut page = source.read(None, PAGE_ROWS).unwrap();
    loop {
        let wire = page.to_string();
        assert!(wire.len() < 31_000);
        assert!(!wire.contains("must stay outside") && !wire.contains("brief-page"));
        let rows = page["runs"].as_array().unwrap();
        assert!(!rows.is_empty() && rows.len() <= PAGE_ROWS);
        for row in rows {
            assert!(row.to_string().len() <= 2500);
            assert!(row["prompt"].to_string().len() <= EXCERPT_BYTES);
            assert!(row["excerpt"].to_string().len() <= EXCERPT_BYTES);
        }
        actual.extend(rows.iter().cloned());
        let Some(before) = page["before"].as_str() else {
            break;
        };
        page = source.page(before, 200).unwrap();
    }
    assert_eq!(actual.len(), count);
    assert_eq!(actual, *expected["runs"].as_array().unwrap());
    assert_eq!(source.page("brief-page-0", 1).unwrap_err().status, 400);
}
