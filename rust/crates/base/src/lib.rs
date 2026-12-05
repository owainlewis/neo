//! Foundations shared by every neo crate.
//!
//! - [`ctx`]: a cancellation/deadline context equivalent to Go's `context.Context`.
//! - [`atomicfile`]: atomic single-file replacement (port of `internal/atomicfile`).
//! - [`logx`]: optional structured debug logging (port of `internal/logx`).
#![forbid(unsafe_code)]

pub mod atomicfile;
pub mod ctx;
pub mod logx;

pub use ctx::{Ctx, CtxError};

/// A boxed, sendable future. Used for object-safe async traits.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
