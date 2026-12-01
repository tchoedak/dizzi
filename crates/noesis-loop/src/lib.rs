//! Noesis's own agent loop (D3 Phase 2, tracer bullet): a Messages API
//! client, four local tools behind a sandbox and the API's web tools, a Claude Code-shaped transcript, and
//! the loop, wired to noesisd with the same RPCs the hooks send.

pub mod agent;
pub mod api;
pub mod gating;
pub mod harness;
pub mod header;
pub mod history;
pub mod instructions;
pub mod interrupt;
pub mod nap;
pub mod resume;
pub mod sse;
pub mod tools;
pub mod transcript;
pub mod view;
