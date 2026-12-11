//! Realtime transport and broadcasting for Rume.
//!
//! [`realtime`] serves the WebSocket/SSE hub with tenant-scoped rooms, ticket
//! auth, presence, and graceful drain. [`broadcast`] bridges typed events to
//! those rooms through validated channel names, dispatchers, presence stores,
//! and queued delivery.
//!
//! This crate is the realtime half of the HTTP layer, extracted so HTML view
//! builds do not depend on the whole HTTP stack.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod broadcast;
pub mod live;
pub mod realtime;
