//! Consolidated integration-test entry point for zenpng.
//!
//! Cargo compiles each top-level `tests/*.rs` file into its own test binary,
//! and every binary re-links the whole crate. Gathering the suites here as
//! submodules of one entry point builds and links them once instead of once
//! per file.
//!
//! The suite sources live under `tests/integration/` so Cargo's top-level
//! `tests/*.rs` auto-discovery does not also build them as separate binaries;
//! the `#[path]` attributes point this crate-root file at them. Add a new
//! suite as `tests/integration/<name>.rs` plus a `#[path] mod <name>;` line
//! here. Run one suite with e.g. `cargo test --test integration probe_parity::`.

#[path = "integration/probe_parity.rs"]
mod probe_parity;

#[path = "integration/simd_consistency.rs"]
mod simd_consistency;

#[path = "integration/cicp_chunk_emit.rs"]
mod cicp_chunk_emit;

#[path = "integration/truncation_series.rs"]
mod truncation_series;

#[path = "integration/apng_alloc.rs"]
mod apng_alloc;

#[path = "integration/sink_truncation.rs"]
mod sink_truncation;

#[path = "integration/content_light_raw.rs"]
mod content_light_raw;

#[path = "integration/animation_timing.rs"]
mod animation_timing;

#[path = "integration/animation_compositing.rs"]
mod animation_compositing;

#[path = "integration/mastering_raw.rs"]
mod mastering_raw;

#[path = "integration/exact_transcode.rs"]
mod exact_transcode;

#[path = "integration/checked_policy.rs"]
mod checked_policy;

#[path = "integration/decode_policy.rs"]
mod decode_policy;
#[path = "integration/decoder_contract.rs"]
mod decoder_contract;

#[path = "integration/encode_carrier_policy.rs"]
mod encode_carrier_policy;

#[path = "integration/encode_carrier_context.rs"]
mod encode_carrier_context;

#[cfg(feature = "controlled-decode")]
#[path = "integration/controlled_decode.rs"]
mod controlled_decode;

#[path = "integration/checked_metadata.rs"]
mod checked_metadata;

whereat::define_at_crate_info!(path = "zenpng/tests/");

#[path = "integration/zenpixels_color.rs"]
mod zenpixels_color;

#[path = "integration/release_020_contracts.rs"]
mod release_020_contracts;

#[path = "integration/native_pixels.rs"]
mod native_pixels;

#[path = "integration/animation_color_negotiation.rs"]
mod animation_color_negotiation;

#[path = "integration/compressor_reuse.rs"]
mod compressor_reuse;

#[path = "integration/decode_into.rs"]
mod decode_into;

#[path = "integration/operating_points.rs"]
mod operating_points;

#[path = "integration/orientation_carriage.rs"]
mod orientation_carriage;

#[path = "integration/push_parity.rs"]
mod push_parity;

#[path = "integration/required_resolution.rs"]
mod required_resolution;

#[path = "integration/row_planning.rs"]
mod row_planning;

#[path = "integration/sansio.rs"]
mod sansio;

#[path = "integration/significant_bits_details.rs"]
mod significant_bits_details;

#[path = "integration/source_color_binding.rs"]
mod source_color_binding;

#[path = "integration/sweep_validate.rs"]
mod sweep_validate;

#[path = "integration/text_chunks.rs"]
mod text_chunks;

#[cfg(not(target_arch = "wasm32"))]
#[path = "integration/animation_streaming.rs"]
mod animation_streaming;

#[cfg(not(target_arch = "wasm32"))]
#[path = "integration/apng_byte_identity.rs"]
mod apng_byte_identity;

#[cfg(not(target_arch = "wasm32"))]
#[path = "integration/apng_byte_identity_partial.rs"]
mod apng_byte_identity_partial;

#[cfg(not(target_arch = "wasm32"))]
#[path = "integration/streaming_output.rs"]
mod streaming_output;

#[cfg(not(target_arch = "wasm32"))]
#[path = "integration/strip_encode.rs"]
mod strip_encode;

#[cfg(not(target_arch = "wasm32"))]
#[path = "integration/thread_determinism.rs"]
mod thread_determinism;
