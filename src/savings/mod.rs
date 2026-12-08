//! Cost estimates and savings advice.
//!
//! - [`quote`]: what a run costs before it runs (`POST /v1/estimate`).
//! - [`advise`]: which cheaper models are worth testing on a recorded run, what the test costs
//!   (`POST /v1/savings/plan`), and, after the runtime replayed the recording on them, which
//!   nodes to move (`POST /v1/savings/recommend`).
//! - [`compare`]: the mechanical check that a cheaper model answered the same.
//! - [`judge`]: a small, capped judge for the pairs that check could not decide.
//! - [`recording`]: a reader for the recording file of `graphrt run --record`.
//!
//! Nothing here calls a model or touches a wallet. See `docs/savings.md`.

pub mod advise;
pub mod compare;
pub mod cost;
pub mod http;
pub mod judge;
pub mod quote;
pub mod recording;
