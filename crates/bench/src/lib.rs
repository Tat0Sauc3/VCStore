//! Measurements of `VCStore`: probe #2 (hot constants on the card),
//! `bench probe-inplace`; and the replay of a
//! recorded run through `vcs-mem`, `bench replay-trace` (CPU only).
//!
//! Runs write their output under `%LOCALAPPDATA%\vcstore\runs`, never into
//! the repository.

pub mod probe_inplace;
pub mod replay_trace;
pub mod rng;
pub mod slices;
pub mod stats;
