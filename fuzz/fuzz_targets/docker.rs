#![no_main]
//! Whatever Docker answers, the parsers must return, never panic.
use libfuzzer_sys::fuzz_target;
use usagelensd::docker::*;

fuzz_target!(|data: &[u8]| {
    let body = parse_response(data).unwrap_or_else(|_| data.to_vec());
    let _ = parse_containers(&body);
    let _ = parse_usage(&body);
    let _ = parse_pid(&body);
    let _ = parse_layer_bytes(&body);
    let _ = parse_quick_driver(&body);
    if let Ok(paths) = parse_changes(&body) {
        assert!(summarize_layer(&paths, &mut |p| Some(p.len() as u64)).len() <= 25);
    }
    if let Some(wire) = data.first_chunk::<WIRE_LEN>() {
        if let Some(query) = Query::decode(wire) {
            assert_eq!(&query.encode(), wire);
        }
    }
});
