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
pub mod app;
pub mod approval;
pub mod args;
pub mod build;
pub mod contract;
pub mod exit;
pub mod guides;
pub mod logs;
pub mod names;
pub mod next;
pub mod notes;
mod op;
pub mod pipeline;
pub mod release;
mod schema;
pub mod search;
pub mod tester;
pub mod text;
pub mod whoami;

pub use api::{Api, Events, Method, OpError, Request, ServerEvent};
pub use op::{
    Act, Command, Cx, Effect, Entry, Failure, Meta, Op, Plan, REGISTRY, find, name_operations,
};

pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;
