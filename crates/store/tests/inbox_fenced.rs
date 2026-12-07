use crew_store::{
    Store,
    inbox::Inbox,
    mail::{self, Kind},
};
use serde_json::Value;
use std::{
    fs,
    io::{self, Read, Write},
    os::fd::FromRawFd,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const NAME: &str = "chatgpt:fenced-fixture";
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = Self(
            std::env::temp_dir().join(format!("crew-inbox-fenced-{}-{nonce}", std::process::id())),
        );
        fs::create_dir(&dir.0).unwrap();
        dir.store()
            .connection
            .execute(
                "INSERT INTO principals VALUES(?,'stream','working')",
                [NAME],
            )
            .unwrap();
        dir
    }
    fn store(&self) -> Store {
        Store::open(&self.0).unwrap()
    }
    fn inbox(&self) -> Inbox {
        Inbox::open(&self.0, NAME).unwrap()
    }
    fn admit(&self, id: &str, body: &str, kind: Kind) {
        mail::admit_options(&self.0, id, NAME, "fixture", body, None, 1000, kind, None).unwrap();
    }
    fn block(&self, id: &str) -> String {
        let row: String = self
            .store()
            .connection
            .query_row("SELECT row FROM mail WHERE id=?", [id], |r| r.get(0))
            .unwrap();
        let row: Value = serde_json::from_str(&row).unwrap();
        format!(
            "--- #{} {} from fixture\n{}\n",
            id,
            row["admitted_at"].as_str().unwrap(),
            row["text"].as_str().unwrap()
        )
    }
    fn status(&self, id: &str) -> (bool, Option<Value>) {
        let (read, claim): (bool, Option<String>) = self.store().connection.query_row(
            "SELECT read_at IS NOT NULL,(SELECT value FROM meta WHERE key='mail-output:'||m.id) FROM mail m WHERE id=?",
            [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        (read, claim.map(|s| serde_json::from_str(&s).unwrap()))
    }
    fn fence(&self, id: &str) {
        let mut output = FailedFlush(Vec::new());
        assert_eq!(
            self.inbox()
                .print(&mut output, Duration::ZERO)
                .unwrap_err()
                .reason,
            "output_write"
        );
        assert_eq!(output.0, self.block(id).as_bytes());
        let (read, claim) = self.status(id);
        assert!(!read);
        assert_eq!(claim.unwrap()["state"], "claimed");
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
struct FailedFlush(Vec<u8>);
impl Write for FailedFlush {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Err(io::ErrorKind::BrokenPipe.into())
    }
}

#[test]
fn fenced_rows_print_whole_once_then_clear_without_touching_unread() {
    let f = Fixture::new();
    f.admit("01-fenced", &"郵".repeat(4000), Kind::Question);
    f.fence("01-fenced");
    f.admit("02-fenced", "Passive fenced", Kind::Fyi);
    f.fence("02-fenced");

    let mut ordinary = Vec::new();
    let summary = f.inbox().print(&mut ordinary, Duration::ZERO).unwrap();
    assert_eq!((summary.printed, summary.unconfirmed), (0, 2));
    let footer = String::from_utf8(ordinary).unwrap();
    assert!(footer.contains(&format!("crew inbox {NAME} --fenced")));
    assert!(!footer.contains("Passive fenced"));
    let mut history = Vec::new();
    f.inbox().history(&mut history).unwrap();
    assert!(history.is_empty());

    f.admit("03-unread", "Ordinary unread", Kind::Question);
    let mut output = Vec::new();
    let summary = f.inbox().print_fenced(&mut output).unwrap();
    assert_eq!(
        (summary.printed, summary.remaining, summary.unconfirmed),
        (2, 1, 0)
    );
    assert_eq!(
        String::from_utf8(output).unwrap(),
        format!(
            "{}{}(1 more unread; run crew inbox again)\n",
            f.block("01-fenced"),
            f.block("02-fenced")
        )
    );
    for id in ["01-fenced", "02-fenced"] {
        let (read, claim) = f.status(id);
        assert!(read);
        assert_eq!(claim.unwrap()["state"], "printed");
    }
    assert_eq!(f.status("03-unread"), (false, None));

    let mut again = Vec::new();
    assert_eq!(f.inbox().print_fenced(&mut again).unwrap().printed, 0);
    assert!(
        !String::from_utf8(again)
            .unwrap()
            .contains("Ordinary unread")
    );
    assert_eq!(f.status("03-unread"), (false, None));
    let mut ordinary = Vec::new();
    assert_eq!(
        f.inbox()
            .print(&mut ordinary, Duration::ZERO)
            .unwrap()
            .printed,
        1
    );
    assert_eq!(ordinary, f.block("03-unread").as_bytes());
}

#[test]
fn fenced_output_failure_preserves_claim_and_does_not_mark_read() {
    let f = Fixture::new();
    f.admit("01-fenced", &"x".repeat(1024 * 1024), Kind::Question);
    f.fence("01-fenced");
    f.admit("02-unread", "Untouched", Kind::Question);

    // Use a real kernel pipe, close its reader after receiving a prefix.
    let mut descriptors = [0; 2];
    assert_eq!(
        unsafe { libc::pipe2(descriptors.as_mut_ptr(), libc::O_CLOEXEC) },
        0
    );
    let mut reader = unsafe { fs::File::from_raw_fd(descriptors[0]) };
    let mut writer = unsafe { fs::File::from_raw_fd(descriptors[1]) };
    let consumer = std::thread::spawn(move || {
        let mut prefix = [0; 1024];
        reader.read_exact(&mut prefix).unwrap();
        prefix
    });
    let old = f.status("01-fenced").1.unwrap();
    assert_eq!(
        f.inbox().print_fenced(&mut writer).unwrap_err().reason,
        "output_write"
    );
    drop(writer);
    assert_eq!(
        consumer.join().unwrap().as_slice(),
        &f.block("01-fenced").as_bytes()[..1024]
    );
    let (read, claim) = f.status("01-fenced");
    assert!(!read);
    let claim = claim.unwrap();
    assert_eq!(claim["state"], "claimed");
    assert_ne!(claim["token"], old["token"]);
    assert_eq!(claim["claimed_at"], old["claimed_at"]);
    assert_eq!(f.status("02-unread"), (false, None));

    // Full body write without successful flush still cannot mark the mail read.
    let mut output = FailedFlush(Vec::new());
    assert_eq!(
        f.inbox().print_fenced(&mut output).unwrap_err().reason,
        "output_write"
    );
    assert_eq!(output.0, f.block("01-fenced").as_bytes());
    assert!(!f.status("01-fenced").0);
    assert_eq!(f.status("02-unread"), (false, None));

    let mut recovered = Vec::new();
    assert_eq!(f.inbox().print_fenced(&mut recovered).unwrap().printed, 1);
    assert!(f.status("01-fenced").0);
    assert_eq!(f.status("02-unread"), (false, None));
}

#[test]
fn fenced_recovery_preserves_browser_prompt_claims() {
    let f = Fixture::new();
    f.admit("browser", "Provider owns this", Kind::Question);
    let c = f.store();
    c.connection.execute("INSERT INTO meta(key,value) SELECT 'mail-output:'||id,json_object('state','claimed','route','chatgpt_prompt','action_id','fixture','mail_id',id,'recipient',recipient,'body_hash',body_hash) FROM mail WHERE id='browser'", []).unwrap();
    let before = f.status("browser");
    let mut output = Vec::new();
    let summary = f.inbox().print_fenced(&mut output).unwrap();
    assert_eq!((summary.printed, summary.unconfirmed), (0, 1));
    assert!(
        !String::from_utf8(output)
            .unwrap()
            .contains("Provider owns this")
    );
    assert_eq!(f.status("browser"), before);
}

struct ConcurrentProbe<'a> {
    fixture: &'a Fixture,
    id: &'a str,
    bytes: Vec<u8>,
}
impl Write for ConcurrentProbe<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let before = self.fixture.status(self.id);
        assert!(!before.0);
        assert_eq!(before.1.as_ref().unwrap()["state"], "claimed");
        let mut competing = Vec::new();
        assert_eq!(
            self.fixture
                .inbox()
                .print_fenced(&mut competing)
                .unwrap_err()
                .reason,
            "output_busy"
        );
        assert!(competing.is_empty());
        assert_eq!(self.fixture.status(self.id), before);
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
#[test]
fn fenced_recovery_cannot_steal_an_active_local_claim() {
    let f = Fixture::new();
    f.admit("active", "Active claim", Kind::Question);
    let mut probe = ConcurrentProbe {
        fixture: &f,
        id: "active",
        bytes: Vec::new(),
    };
    assert_eq!(
        f.inbox().print(&mut probe, Duration::ZERO).unwrap().printed,
        1
    );
    assert!(f.status("active").0);
    f.admit("retry", "Active recovery", Kind::Question);
    f.fence("retry");
    let mut probe = ConcurrentProbe {
        fixture: &f,
        id: "retry",
        bytes: Vec::new(),
    };
    assert_eq!(f.inbox().print_fenced(&mut probe).unwrap().printed, 1);
    assert!(f.status("retry").0);
}
