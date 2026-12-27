#![no_main]

use corebank_backend::workers::command_bus::CommandEnvelope;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(env) = serde_json::from_slice::<CommandEnvelope>(data) {
        let _ = env.partition_key();
        let _ = env.command.kind_name();
        let reencoded = serde_json::to_vec(&env).expect("CommandEnvelope re-serialize");
        let roundtrip: CommandEnvelope =
            serde_json::from_slice(&reencoded).expect("CommandEnvelope round-trip");
        assert_eq!(roundtrip.command.kind_name(), env.command.kind_name());
    }
});
