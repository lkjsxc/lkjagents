//! Optional local E2/E7 evidence gate. It prints counts, never record contents.
use crew_records::{Parser, Vendor};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};
fn files(root: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            files(&entry.path(), out);
        } else if kind.is_file() && entry.path().extension().is_some_and(|s| s == "jsonl") {
            out.push(entry.path());
        }
    }
}
#[test]
fn local_generated_e2_e7_records_are_lossless() {
    let Ok(root) = std::env::var("CREW_WEB_EVIDENCE") else {
        return;
    };
    let root = Path::new(&root);
    let mut total = 0;
    for (vendor, directory) in [
        (Vendor::Codex, "codex-home/sessions"),
        (Vendor::Claude, "claude-home/projects"),
    ] {
        let mut paths = Vec::new();
        files(&root.join(directory), &mut paths);
        assert!(!paths.is_empty(), "generated evidence directory missing");
        for path in paths {
            let bytes = fs::read(path).unwrap();
            let lines: Vec<_> = bytes
                .split(|b| *b == b'\n')
                .filter(|b| !b.is_empty())
                .collect();
            let version = lines
                .iter()
                .filter_map(|b| serde_json::from_slice::<Value>(b).ok())
                .find_map(|v| Parser::detect(vendor, &v));
            let mut parser = Parser::new(vendor, version);
            assert!(parser.state.pinned, "generated evidence version not pinned");
            let mut offset = 0;
            for (i, bytes) in lines.iter().enumerate() {
                let line = parser.parse(bytes, (i + 1) as u64, offset);
                let shape = serde_json::from_slice::<Value>(bytes).ok();
                assert_ne!(
                    line.kind,
                    "unknown",
                    "unclassified generated native shape: type={:?}, payload_type={:?}",
                    shape.as_ref().map(|s| &s["type"]),
                    shape.as_ref().map(|s| &s["payload"]["type"])
                );
                assert_eq!(line.line, (i + 1) as u64);
                assert_eq!(line.offset, offset);
                assert_eq!(line.bytes, bytes.len() as u64);
                offset += (bytes.len() + 1) as u64;
                total += 1;
            }
        }
    }
    eprintln!("generated native evidence: {total} consecutive lines");
}
