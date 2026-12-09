//! time: the clock, and the wait between two polls.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use psychoscript::{ClockProvider, HostFunction, HostResult, HostValue, Returned, SystemClock};

use crate::convert::{number, object};
use crate::task::blocking;

/// The longest one sleep lasts. A driver that waits longer sleeps again.
const MAX_SLEEP: Duration = Duration::from_secs(60 * 60);

/// What time it is, and how a sleep passes.
#[derive(Clone)]
pub enum Clock {
    /// The machine's clock, read through the function the composition root supplies: Unix milliseconds.
    System(Arc<dyn Fn() -> u64 + Send + Sync>),
    /// A clock that tests move by hand. A sleep returns at once and moves it forward by the time asked for.
    Manual(Arc<AtomicU64>),
}

impl Clock {
    /// The machine's clock: Unix milliseconds from the system time, and the host's time zone.
    pub fn system() -> Self {
        Clock::System(Arc::new(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64
        }))
    }

    /// A manual clock that starts at "now".
    pub fn manual(now: u64) -> Self {
        Clock::Manual(Arc::new(AtomicU64::new(now)))
    }

    /// Unix milliseconds.
    pub fn now(&self) -> u64 {
        match self {
            Clock::System(read) => read(),
            Clock::Manual(now) => now.load(Ordering::SeqCst),
        }
    }
}

impl ClockProvider for Clock {
    fn now_ms(&self) -> Result<f64, String> {
        Ok(self.now() as f64)
    }

    fn utc_offset_ms(&self, utc_ms: f64) -> (f64, String) {
        match self {
            Clock::System(_) => SystemClock.utc_offset_ms(utc_ms),
            // A manual clock is a test's: it is UTC, whatever instant it stands at.
            Clock::Manual(_) => (0.0, "UTC".into()),
        }
    }
}

pub(crate) fn namespace(clock: &Clock) -> HostValue {
    let now = {
        let clock = clock.clone();
        HostFunction::new(move |_, _| -> HostResult { Ok(HostValue::from(clock.now() as f64)) })
    };
    let sleep = {
        let clock = clock.clone();
        HostFunction::new(move |args, _| -> Returned {
            let millis = number(args.first()).unwrap_or(0.0).max(0.0) as u64;
            match &clock {
                Clock::Manual(now) => {
                    now.fetch_add(millis, Ordering::SeqCst);
                    Returned::Pending(Box::pin(async { HostResult::Ok(HostValue::Undefined) }))
                }
                Clock::System(_) => {
                    let wait = Duration::from_millis(millis).min(MAX_SLEEP);
                    let slept = blocking(move || std::thread::sleep(wait));
                    Returned::Pending(Box::pin(async move {
                        slept.await;
                        HostResult::Ok(HostValue::Undefined)
                    }))
                }
            }
        })
    };
    object([
        ("now", HostValue::from(now)),
        ("sleep", HostValue::from(sleep)),
    ])
}
