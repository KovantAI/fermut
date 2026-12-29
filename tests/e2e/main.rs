//! End-to-end smoke tests.
//!
//! These run the `fermut` binary against `examples/sample` (flat layout) and
//! `examples/monorepo_sample` (uv workspace with multiple member packages) to
//! confirm fermut walks both shapes. The flat-layout `run` test asserts that
//! the weak boundary test (`in_range`) leaves at least one survivor.
//!
//! One test binary on purpose: each `tests/*.rs` file links its own, so the
//! sections live as modules here instead.

mod common;
mod custom_ops;
mod docs_sync;
mod examples;
mod smoke;
