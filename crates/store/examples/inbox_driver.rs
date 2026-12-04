//! Fixture-only output faults; no installation or operational fault switches.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    path::PathBuf,
    time::Duration,
};
struct Output {
    phase: String,
    left: usize,
    first: bool,
}
fn pause(point: &str) {
    eprintln!("fixture_pause:{point}");
    loop {
        std::thread::park();
    }
}
impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.first && self.phase == "before" {
            pause("before");
        }
        self.first = false;
        if self.left == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        }
        let n = bytes.len().min(self.left);
        std::io::stdout().write_all(&bytes[..n])?;
        self.left -= n;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stdout().flush()?;
        if self.phase == "flushed" {
            pause("flushed");
        }
        Ok(())
    }
}
fn main() {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text).unwrap();
    let q: Value = serde_json::from_str(&text).unwrap();
    let path = PathBuf::from(std::env::var_os("CREW_STATE").expect("explicit fixture state"));
    let result = crew_store::inbox::Inbox::open(&path, q["recipient"].as_str().unwrap()).and_then(
        |mut inbox| {
            inbox.print(
                &mut Output {
                    phase: q["phase"].as_str().unwrap_or("").into(),
                    left: q["write_bytes"]
                        .as_u64()
                        .map(|n| n as usize)
                        .unwrap_or(usize::MAX),
                    first: true,
                },
                Duration::from_millis(q["wait_ms"].as_u64().unwrap_or(0)),
            )
        },
    );
    match result {
        Ok(summary) => eprintln!("{}", json!({"outcome":"printed","summary":summary})),
        Err(error) => {
            eprintln!("{}", json!({"outcome":"refused","reason":error.reason}));
            std::process::exit(2)
        }
    }
}
