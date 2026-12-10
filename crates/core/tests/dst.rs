//! Seeded deterministic simulation tests (DST).
//!
//! Every scenario is a pure function of a `u64` seed so a failure is always
//! reproducible: set `RUME_DST_SEED=<n>` to replay one seed, or `RUME_DST_SEEDS`
//! to sweep a range (default `200`).

#[path = "dst/mod.rs"]
mod dst;
