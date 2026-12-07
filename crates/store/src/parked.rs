//! Read-only, bounded evidence from the native holder's two journals.
use serde_json::Value;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

fn latest(path: &Path, kind: Option<&str>) -> Option<Value> {
    let mut f = File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    let start = size.saturating_sub(1024 * 1024);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.take(1024 * 1024).read_to_end(&mut buf).ok()?;
    let end = buf.iter().rposition(|b| *b == b'\n')?;
    let mut lines = buf[..end].rsplit(|b| *b == b'\n').peekable();
    while let Some(line) = lines.next() {
        if start != 0 && lines.peek().is_none() {
            break;
        }
        let v: Value = serde_json::from_slice(line).ok()?;
        if kind.is_none_or(|kind| v["kind"] == kind) {
            return Some(v);
        }
    }
    None
}

/// A park is the latest seat event tied to the native's latest turn, which
/// must have completed in the same runtime instance as the handoff.
pub fn evidence(control: &Path, native: &str) -> Option<Value> {
    let handoff = latest(&control.join("seat-events.jsonl"), None)?;
    let turn = latest(&control.join("events.jsonl"), Some("turn"))?;
    if handoff["kind"] != "seat_handoff"
        || handoff["native_id"] != native
        || turn["native_id"] != native
        || handoff["boundary"].as_str().is_none_or(str::is_empty)
        || handoff["boundary"] != turn["turn_id"]
        || handoff["runtime_instance"]
            .as_str()
            .is_none_or(str::is_empty)
        || handoff["runtime_instance"] != turn["runtime_instance"]
        || turn["status"] != "completed"
        || handoff["marker_stamp"].as_str().is_none_or(str::is_empty)
        || handoff["at_ms"].as_i64()? < turn["at_ms"].as_i64()?
    {
        return None;
    }
    Some(handoff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    #[test]
    fn only_latest_completed_boundary_is_parked() {
        let root = std::env::temp_dir().join(format!("crew-parked-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let handoff = json!({"kind":"seat_handoff","native_id":"n","boundary":"t","runtime_instance":"r","marker_stamp":"s","at_ms":20});
        let turn = json!({"kind":"turn","native_id":"n","turn_id":"t","runtime_instance":"r","status":"completed","at_ms":19});
        std::fs::write(root.join("seat-events.jsonl"), format!("{handoff}\n")).unwrap();
        std::fs::write(root.join("events.jsonl"), format!("{turn}\n")).unwrap();
        assert!(evidence(&root, "n").is_some());
        assert!(evidence(&root, "other").is_none());
        let advisory = json!({"kind":"quota_limit","native_id":"n","runtime_instance":"replacement",
            "boundary":"t","at_ms":21});
        std::fs::write(
            root.join("seat-events.jsonl"),
            format!("{handoff}\n{advisory}\n"),
        )
        .unwrap();
        assert!(evidence(&root, "n").is_none());
        std::fs::write(root.join("seat-events.jsonl"), format!("{handoff}\n")).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(root.join("events.jsonl"))
            .unwrap();
        writeln!(f,"{}",json!({"kind":"turn","native_id":"n","turn_id":"next","runtime_instance":"replacement","status":"failed","at_ms":21})).unwrap();
        assert!(evidence(&root, "n").is_none());
        std::fs::remove_dir_all(root).unwrap();
    }
}
