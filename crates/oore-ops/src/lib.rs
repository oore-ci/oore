//! What Oore can do, defined once.
//!
//! An operation ([`Op`]) is its arguments, the API calls it makes, and its
//! answer: in full for `oore ... --json`, trimmed for an agent, and as text
//! for a person. The CLI turns each one into a command and the daemon's MCP
//! server turns it into a tool, so the two cannot drift apart.
//!
//! An operation never asks which of the two runs it. What differs, such as
//! how long a call may last or whether live events can be followed, comes
//! in through [`Cx`] and [`Api`].

pub mod api;
pub mod args;
pub mod build;
pub mod exit;
pub mod logs;
mod op;
mod schema;
pub mod text;

pub use api::{Api, Events, Method, OpError, Request, ServerEvent};
pub use op::{Cx, Effect, Entry, Failure, Meta, Op, REGISTRY, find};

pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;
