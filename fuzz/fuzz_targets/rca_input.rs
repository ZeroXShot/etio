//! Offline RCA JSON inputs must never panic during parsing or analysis.
#![no_main]

use etio_analysis::rca::{self, RcaConfig, RcaInput};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(input) = serde_json::from_slice::<RcaInput>(data) {
        let _ = rca::analyze(&input, &RcaConfig::default());
    }
});
