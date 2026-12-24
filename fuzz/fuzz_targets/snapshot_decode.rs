//! Engine snapshots decoded from untrusted bytes must never panic during
//! deserialisation or structural validation.
#![no_main]

use etio_engine::{Engine, EngineConfig, EngineSnapshot};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(snap) = postcard::from_bytes::<EngineSnapshot>(data) {
        let _ = Engine::restore(EngineConfig::default(), snap);
    }
});
