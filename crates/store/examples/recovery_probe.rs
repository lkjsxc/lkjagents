//! G5 store-policy probe. This is not the production core or a provider adapter.
use crew_store::Store;
use serde_json::json;
use std::path::PathBuf;
fn main() {
    let state = PathBuf::from(std::env::var_os("CREW_STATE").expect("explicit state"));
    let store = Store::read(&state).expect("read fixture store");
    let eligible = store.dispatchable().expect("dispatch candidates");
    // Simulate absence from readback for the selected recovery candidates. Absence
    // supplies no evidence and cannot mutate attempts or make a candidate eligible.
    let selected: Vec<String> = std::env::args().skip(1).collect();
    let mut sends = 0;
    let mut wakes = 0;
    for task in &selected {
        let readback_receipt: Option<&str> = None;
        if eligible.contains(task) {
            let _ = readback_receipt;
            sends += 1;
            wakes += 1;
        }
    }
    println!(
        "{}",
        json!({"scope":"store_recovery_policy","readback":"missing",
        "candidates":selected.len(),"provider_sends":sends,"wakes":wakes})
    );
}
