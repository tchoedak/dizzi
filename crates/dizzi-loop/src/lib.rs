//! Dizzi's own agent loop (D3 Phase 2, tracer bullet): a provider-neutral
//! model layer with providers for the Anthropic Messages API, Chat Completions hosts and the OpenAI Responses API, four local tools behind a sandbox and the API's web tools, a Claude Code-shaped transcript, and
//! the loop, wired to dizzid with the same RPCs the hooks send.

pub mod agent;
pub mod anthropic;
pub mod api;
pub mod chat;
pub mod chatgpt;
pub mod failover;
pub mod failover_setup;
pub mod gating;
pub mod harness;
pub mod header;
pub mod history;
pub mod http;
pub mod instructions;
pub mod interrupt;
pub mod live;
pub mod mcp;
pub mod nap;
pub mod providers;
pub mod responses;
pub mod resume;
pub mod setup;
pub mod sse;
pub mod tools;
pub mod transcript;
pub mod view;

/// The ChatGPT plan provider's name, as `--model chatgpt:...` takes it.
pub fn chatgpt_name() -> &'static str {
    api::Provider::ChatGPT.name()
}
