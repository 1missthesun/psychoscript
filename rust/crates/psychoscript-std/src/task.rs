//! Blocking work as a future, without an async runtime.
//!
//! psychoscript drives a host function's future itself and needs nothing but a waker that works from any thread.
//! Everything the library waits for is a blocking call (a socket, a file, a child process, a sleep), so each wait
//! runs on a thread of its own and wakes the run when it is done. A future that is dropped leaves its thread to
//! finish the call it is in; every such call is bounded by a named timeout of the part that makes it.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

struct Slot<T> {
    value: Option<T>,
    waker: Option<Waker>,
}

/// A value another thread delivers once.
pub(crate) struct Promise<T> {
    slot: Arc<Mutex<Slot<T>>>,
}

/// The other end of a [`Promise`].
pub(crate) struct Resolver<T> {
    slot: Arc<Mutex<Slot<T>>>,
}

fn lock<T>(slot: &Mutex<Slot<T>>) -> std::sync::MutexGuard<'_, Slot<T>> {
    slot.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn promise<T>() -> (Resolver<T>, Promise<T>) {
    let slot = Arc::new(Mutex::new(Slot {
        value: None,
        waker: None,
    }));
    (Resolver { slot: slot.clone() }, Promise { slot })
}

impl<T> Resolver<T> {
    /// Delivers the value. The first one wins.
    pub(crate) fn resolve(&self, value: T) {
        let waker = {
            let mut slot = lock(&self.slot);
            if slot.value.is_some() {
                return;
            }
            slot.value = Some(value);
            slot.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T> Clone for Resolver<T> {
    fn clone(&self) -> Self {
        Self {
            slot: self.slot.clone(),
        }
    }
}

impl<T> Future for Promise<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let mut slot = lock(&self.slot);
        match slot.value.take() {
            Some(value) => Poll::Ready(value),
            None => {
                slot.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

/// Runs blocking work on a thread of its own and resolves with what it returns.
pub(crate) fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Promise<T> {
    let (resolver, promise) = promise();
    std::thread::spawn(move || resolver.resolve(work()));
    promise
}
