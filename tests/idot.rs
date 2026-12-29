//! Consolidated iDOT parallel-decode and decode-pipeline tests for zenpng.
#![cfg(not(target_arch = "wasm32"))]

mod common;

#[path = "idot/parallel.rs"]
mod parallel;

#[path = "idot/encode.rs"]
mod encode;

#[cfg(feature = "_dev")]
#[path = "idot/encode_subbyte.rs"]
mod encode_subbyte;

#[path = "idot/imageio.rs"]
mod imageio;

#[path = "idot/tiny.rs"]
mod tiny;

#[path = "idot/decode_pipeline.rs"]
mod decode_pipeline;
