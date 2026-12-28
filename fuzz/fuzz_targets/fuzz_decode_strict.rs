#![no_main]

use libfuzzer_sys::fuzz_target;

// Strict-mode decode fuzzer: enables checksum verification (Adler-32 + CRC-32)
// while keeping the 120 MP / 4 GiB default caps so an IHDR advertising
// 2^31-1 × 2^31-1 is rejected at the pixel cap rather than asking the
// allocator for exabytes (issue #19). The mirror of this config lives in
// `tests/fuzz_regression.rs` — keep the two in sync.
fuzz_target!(|data: &[u8]| {
    let config = zenpng::PngDecoderConfig::strict();
    let _ = config.decode_request().decode(data);
});
