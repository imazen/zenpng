//! Consolidated inventory, metadata-rewrite, and shared-contract tests for zenpng.

#[cfg(feature = "inventory")]
#[path = "inventory/conformance.rs"]
mod conformance;

#[cfg(feature = "inventory")]
#[path = "inventory/cost.rs"]
mod cost;

#[cfg(feature = "inventory")]
#[path = "inventory/review.rs"]
mod review;

#[cfg(feature = "inventory")]
#[path = "inventory/review2.rs"]
mod review2;

#[cfg(feature = "inventory")]
#[allow(dead_code, unused_imports)]
#[path = "inventory/review3.rs"]
mod review3;

#[cfg(feature = "inventory")]
#[allow(dead_code, unused_imports)]
#[path = "inventory/review4.rs"]
mod review4;

#[path = "inventory/feature.rs"]
mod feature;

#[cfg(feature = "metadata-rewrite")]
#[path = "inventory/metadata_rewrite.rs"]
mod metadata_rewrite;

#[path = "inventory/shared_contracts.rs"]
mod shared_contracts;
