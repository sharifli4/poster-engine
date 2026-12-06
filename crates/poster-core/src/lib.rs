//! # poster-core
//!
//! The IO-free heart of the event poster engine.
//!
//! * [`domain`] – the canonical event / talk / speaker model and pipeline artefacts.
//! * [`ports`]  – the traits every adapter implements (event source, photo provider,
//!   renderer, copy writer, artifact sink).
//! * [`pipeline`] – orchestration: load event → per talk: photo → render + copy → store.
//!
//! Nothing in this crate performs network, file or database access; all side effects
//! live behind the [`ports`] traits so the pipeline can be composed with any platform.

pub mod domain;
pub mod error;
pub mod pipeline;
pub mod ports;
pub mod text;

pub use domain::*;
pub use error::{join_problems, CodedError, EventNotFound, PipelineError, Problem, Stage};
pub use pipeline::{Pipeline, PipelineBuilder, Progress, ProgressHook, RunOptions};
pub use ports::{ArtifactSink, BoxError, CopyWriter, EventSource, PhotoProvider, PosterRenderer};
