//! A cancellation and deadline context.
//!
//! The Go implementation threads `context.Context` through the agent loop,
//! providers and tools, and several user-visible messages depend on *why* a
//! context ended ("context deadline exceeded" vs "context canceled"), and on
//! whether a tool's own timeout or the caller's deadline fired first. Dropping
//! futures cannot express that, so this is a small explicit equivalent.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

/// Why a context ended. `Display` matches Go's `context` error strings, which
/// surface verbatim in `neo run` results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CtxError {
    #[error("context canceled")]
    Canceled,
    #[error("context deadline exceeded")]
    DeadlineExceeded,
}

#[derive(Debug)]
struct Inner {
    parent: Option<Ctx>,
    deadline: Option<Instant>,
    canceled: AtomicBool,
    notify: Notify,
}

/// A cheaply cloneable context. Children end when their parent ends.
#[derive(Debug, Clone)]
pub struct Ctx {
    inner: Arc<Inner>,
}

impl Default for Ctx {
    fn default() -> Self {
        Self::background()
    }
}

impl Ctx {
    /// A context that never ends on its own.
    pub fn background() -> Self {
        Self::new(None, None)
    }

    fn new(parent: Option<Ctx>, deadline: Option<Instant>) -> Self {
        Ctx {
            inner: Arc::new(Inner {
                parent,
                deadline,
                canceled: AtomicBool::new(false),
                notify: Notify::new(),
            }),
        }
    }

    /// A child that also ends `timeout` from now.
    pub fn with_timeout(&self, timeout: Duration) -> Ctx {
        Self::new(Some(self.clone()), Instant::now().checked_add(timeout))
    }

    /// A child that can be cancelled independently with [`Ctx::cancel`].
    pub fn with_cancel(&self) -> Ctx {
        Self::new(Some(self.clone()), None)
    }

    /// Cancel this context (and therefore its children). Idempotent.
    pub fn cancel(&self) {
        self.inner.canceled.store(true, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }

    /// The reason this context has ended, if it has.
    ///
    /// Like Go, the first cause wins by ancestry: a parent's state is checked
    /// before this context's own deadline only when the parent ended first is
    /// not knowable, so own cancellation, then own deadline, then the parent.
    pub fn err(&self) -> Option<CtxError> {
        if self.inner.canceled.load(Ordering::SeqCst) {
            return Some(CtxError::Canceled);
        }
        if let Some(deadline) = self.inner.deadline {
            if Instant::now() >= deadline {
                return Some(CtxError::DeadlineExceeded);
            }
        }
        self.inner.parent.as_ref().and_then(Ctx::err)
    }

    /// The earliest deadline of this context or any ancestor.
    pub fn deadline(&self) -> Option<Instant> {
        let parent = self.inner.parent.as_ref().and_then(Ctx::deadline);
        match (self.inner.deadline, parent) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Resolves when the context ends, with the reason.
    pub async fn done(&self) -> CtxError {
        loop {
            // Register for notifications on the whole chain before checking
            // state, so a cancel between the check and the await is not lost.
            let mut waiters = Vec::new();
            let mut cursor = Some(self);
            while let Some(c) = cursor {
                let mut n = Box::pin(c.inner.notify.notified());
                n.as_mut().enable();
                waiters.push(n);
                cursor = c.inner.parent.as_ref();
            }
            if let Some(err) = self.err() {
                return err;
            }
            let any_notified = async {
                let (_, _, _) = futures_lite_select_all(waiters).await;
            };
            match self.deadline() {
                Some(deadline) => {
                    tokio::select! {
                        _ = any_notified => {}
                        _ = tokio::time::sleep_until(deadline) => {}
                    }
                }
                None => any_notified.await,
            }
        }
    }

    /// Run `fut` unless the context ends first.
    pub async fn run<T>(&self, fut: impl std::future::Future<Output = T>) -> Result<T, CtxError> {
        tokio::select! {
            biased;
            out = fut => Ok(out),
            err = self.done() => Err(err),
        }
    }

    /// Sleep for `d`, or return early with the reason the context ended.
    pub async fn sleep(&self, d: Duration) -> Result<(), CtxError> {
        self.run(tokio::time::sleep(d)).await
    }
}

/// Minimal `select_all` over pinned futures, to avoid a dependency for one call.
async fn futures_lite_select_all<F: std::future::Future + Unpin>(
    mut futs: Vec<F>,
) -> (F::Output, usize, Vec<F>) {
    std::future::poll_fn(move |cx| {
        for i in 0..futs.len() {
            if let std::task::Poll::Ready(out) = std::pin::Pin::new(&mut futs[i]).poll(cx) {
                let rest = std::mem::take(&mut futs);
                return std::task::Poll::Ready((out, i, rest));
            }
        }
        std::task::Poll::Pending
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn background_never_ends() {
        let ctx = Ctx::background();
        assert_eq!(ctx.err(), None);
        assert!(ctx.sleep(Duration::from_millis(5)).await.is_ok());
    }

    #[tokio::test]
    async fn timeout_reports_deadline_exceeded() {
        let ctx = Ctx::background().with_timeout(Duration::from_millis(20));
        assert_eq!(ctx.done().await, CtxError::DeadlineExceeded);
        assert_eq!(ctx.err(), Some(CtxError::DeadlineExceeded));
        assert_eq!(
            ctx.err().map(|e| e.to_string()).as_deref(),
            Some("context deadline exceeded")
        );
    }

    #[tokio::test]
    async fn cancel_reaches_children() {
        let parent = Ctx::background().with_cancel();
        let child = parent.with_timeout(Duration::from_secs(3600));
        let waiter = tokio::spawn({
            let child = child.clone();
            async move { child.done().await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        parent.cancel();
        assert_eq!(waiter.await.unwrap(), CtxError::Canceled);
        assert_eq!(child.err(), Some(CtxError::Canceled));
    }

    #[tokio::test]
    async fn child_cancel_does_not_end_parent() {
        let parent = Ctx::background();
        let child = parent.with_cancel();
        child.cancel();
        assert_eq!(child.err(), Some(CtxError::Canceled));
        assert_eq!(parent.err(), None);
    }

    #[tokio::test]
    async fn parent_deadline_ends_child_first() {
        let parent = Ctx::background().with_timeout(Duration::from_millis(20));
        let child = parent.with_timeout(Duration::from_secs(3600));
        assert_eq!(child.done().await, CtxError::DeadlineExceeded);
        assert_eq!(parent.err(), Some(CtxError::DeadlineExceeded));
    }

    #[tokio::test]
    async fn run_returns_the_value_when_not_ended() {
        let ctx = Ctx::background().with_timeout(Duration::from_secs(5));
        assert_eq!(ctx.run(async { 7 }).await, Ok(7));
        let ended = Ctx::background().with_cancel();
        ended.cancel();
        assert_eq!(
            ended.run(std::future::pending::<()>()).await,
            Err(CtxError::Canceled)
        );
    }
}
