//! Pure, syscall-free, `gix`-free safety kernel for `git2`.
//!
//! This crate isolates the pure verification domains specified in ADR D005 and ADR D055:
//! path and pathspec safety guards, pending-transaction and sequencer state machines,
//! GC reachability and horizon invariants, and bounded binary recovery codecs.
//!
//! It compiles `#![no_std]` with `alloc` only and `#![forbid(unsafe_code)]`, so it can
//! never perform filesystem I/O, spawn subprocesses, or depend on external crates.
//! Deductive Verus proofs (`#[cfg(verus_keep_ghost)]`) and Kani bounded model-checking
//! harnesses (`#[cfg(kani)]`) verify the exact production functions compiled into `git2-core`.

#![no_std]
#![forbid(unsafe_code)]
#![cfg_attr(verus_keep_ghost, feature(proc_macro_hygiene))]
#![cfg_attr(kani, allow(unused_variables, dead_code))]

extern crate alloc;

#[cfg(verus_keep_ghost)]
#[allow(unused_imports)]
use vstd::prelude::*;

pub mod codecs;
pub mod error;
pub mod gc_graph;
pub mod journal_fsm;
pub mod path_guard;

pub use error::{KernelError, KernelResult};
