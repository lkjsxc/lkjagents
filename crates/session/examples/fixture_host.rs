fn main() {
    let path = std::env::args_os()
        .nth(1)
        .expect("explicit fixture launch spec");
    let spec = serde_json::from_slice(&std::fs::read(path).expect("spec file")).expect("spec JSON");
    if let Err(reason) = crew_session::holder(spec) {
        eprintln!(
            "{}",
            serde_json::json!({"outcome":"refused","reason":reason})
        );
        std::process::exit(2);
    }
}
