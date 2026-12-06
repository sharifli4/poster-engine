//! Event sources: how events get *into* the engine.
//!
//! * [`SqlEventSource`] – any Postgres / MySQL / SQLite database via configurable queries.
//! * [`HttpEventSource`] – any REST API returning JSON, mapped with [`EventMapping`].
//! * [`JsonDirEventSource`] – `<dir>/<event_id>.json` files (exports, CI fixtures).
//!
//! [`EventMapping`] is also used directly for push-style webhooks.

mod http;
mod json_dir;
pub mod mapping;
mod sql;

pub use http::{HttpEventSource, HttpSourceConfig};
pub use json_dir::JsonDirEventSource;
pub use mapping::EventMapping;
pub use sql::{SqlEventSource, SqlSourceConfig, DEFAULT_SCHEMA};
