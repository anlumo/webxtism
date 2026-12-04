//! Wall-clock timeouts for guest code.
//!
//! Timeouts use wasmer's signal-based store interrupter, which only exists on
//! the native (`sys`) backend on Unix and only when the `timeout` cargo feature
//! is enabled. A single background watchdog thread interrupts stores whose
//! deadline has passed. Because wasmer can miss an interrupt that races with
//! entering wasm, the watchdog keeps re-sending it every [`RETRY_INTERVAL`]
//! until the guarded call has finished.
//!
//! Host functions are never interrupted; the interrupt takes effect as soon as
//! control returns to wasm code (and any nested call into wasm made from the
//! host function fails immediately).
//!
//! All plugins of a context share one store, and wasmer keeps a store marked as
//! interrupted until its outermost call returns. So when a plugin called from a
//! host function (a nested call on the same store) times out, every enclosing
//! call on that store is aborted as well. Guards therefore form a per-thread
//! stack, and an expired guard marks the enclosing guards of the same store as
//! expired, so that they report a timeout instead of a generic trap.

use std::time::Duration;

#[cfg(all(feature = "timeout", unix, not(target_arch = "wasm32")))]
pub(crate) type Interrupter = wasmer::Interrupter;

/// Placeholder on platforms without interrupt support. Never constructed.
#[cfg(not(all(feature = "timeout", unix, not(target_arch = "wasm32"))))]
#[derive(Clone)]
pub(crate) enum Interrupter {}

/// Returns the interrupter for a store, if timeouts are supported.
pub(crate) fn interrupter(store: &wasmer::Store) -> Option<Interrupter> {
    #[cfg(all(feature = "timeout", unix, not(target_arch = "wasm32")))]
    {
        Some(store.interrupter())
    }
    #[cfg(not(all(feature = "timeout", unix, not(target_arch = "wasm32"))))]
    {
        let _ = store;
        None
    }
}

/// Guards one invocation of guest code on a store, arming a deadline if a
/// timeout is configured. Call [`TimeoutGuard::finish`] when the guarded code
/// has returned. Guards must be finished/dropped in reverse order of arming
/// (they are scoped to a single call).
pub(crate) struct TimeoutGuard {
    #[cfg(all(feature = "timeout", unix, not(target_arch = "wasm32")))]
    active: bool,
}

impl TimeoutGuard {
    /// Arms a deadline for the store identified by `store_key` (interrupted via
    /// `interrupter`). Without a timeout this only records the invocation, so
    /// that a nested timeout can be attributed to it.
    pub(crate) fn arm(
        store_key: usize,
        interrupter: Option<&Interrupter>,
        timeout: Option<Duration>,
    ) -> Self {
        #[cfg(all(feature = "timeout", unix, not(target_arch = "wasm32")))]
        {
            let Some(interrupter) = interrupter else {
                return Self { active: false };
            };
            native::push(store_key, interrupter, timeout);
            Self { active: true }
        }
        #[cfg(not(all(feature = "timeout", unix, not(target_arch = "wasm32"))))]
        {
            let _ = (store_key, interrupter, timeout);
            Self {}
        }
    }

    /// Ends the guarded invocation and returns whether it timed out: its own
    /// deadline expired, an enclosing call's deadline expired, or a nested call
    /// on the same store timed out (which aborts this call too).
    pub(crate) fn finish(mut self) -> bool {
        self.disarm()
    }

    fn disarm(&mut self) -> bool {
        #[cfg(all(feature = "timeout", unix, not(target_arch = "wasm32")))]
        {
            std::mem::take(&mut self.active) && native::pop()
        }
        #[cfg(not(all(feature = "timeout", unix, not(target_arch = "wasm32"))))]
        {
            false
        }
    }
}

impl Drop for TimeoutGuard {
    fn drop(&mut self) {
        self.disarm();
    }
}

#[cfg(all(feature = "timeout", unix, not(target_arch = "wasm32")))]
mod native {
    use std::{
        cell::RefCell,
        collections::BTreeMap,
        sync::{Condvar, Mutex, OnceLock, PoisonError},
        time::{Duration, Instant},
    };

    use super::Interrupter;

    /// How often an expired deadline re-sends the interrupt.
    const RETRY_INTERVAL: Duration = Duration::from_millis(10);

    struct Entry {
        deadline: Instant,
        interrupter: Interrupter,
        expired: bool,
    }

    #[derive(Default)]
    struct State {
        next_id: u64,
        entries: BTreeMap<u64, Entry>,
    }

    struct Watchdog {
        state: Mutex<State>,
        wakeup: Condvar,
    }

    fn watchdog() -> &'static Watchdog {
        static WATCHDOG: OnceLock<&'static Watchdog> = OnceLock::new();
        WATCHDOG.get_or_init(|| {
            let watchdog: &'static Watchdog = Box::leak(Box::new(Watchdog {
                state: Mutex::new(State::default()),
                wakeup: Condvar::new(),
            }));
            std::thread::Builder::new()
                .name("webxtism-timeout".to_owned())
                .spawn(move || watchdog.run())
                .expect("failed to spawn the webxtism timeout thread");
            watchdog
        })
    }

    impl Watchdog {
        fn run(&self) {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                let now = Instant::now();
                for entry in state.entries.values_mut() {
                    if entry.deadline <= now {
                        // Interrupting while holding the lock guarantees that a
                        // guard that was disarmed can never be interrupted.
                        entry.interrupter.interrupt();
                        entry.expired = true;
                        entry.deadline = now + RETRY_INTERVAL;
                    }
                }
                let next = state.entries.values().map(|entry| entry.deadline).min();
                state = match next {
                    Some(deadline) => {
                        let wait = deadline.saturating_duration_since(Instant::now());
                        self.wakeup
                            .wait_timeout(state, wait)
                            .unwrap_or_else(PoisonError::into_inner)
                            .0
                    }
                    None => self
                        .wakeup
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner),
                };
            }
        }
    }

    /// A guarded invocation on this thread.
    struct Frame {
        store_key: usize,
        watchdog_id: Option<u64>,
        /// A nested call on the same store timed out, which aborts this call.
        nested_expired: bool,
    }

    thread_local! {
        static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn push(store_key: usize, interrupter: &Interrupter, timeout: Option<Duration>) {
        let watchdog_id = timeout.map(|timeout| arm(interrupter.clone(), timeout));
        FRAMES.with(|frames| {
            frames.borrow_mut().push(Frame {
                store_key,
                watchdog_id,
                nested_expired: false,
            })
        });
    }

    pub(super) fn pop() -> bool {
        let Some(frame) = FRAMES.with(|frames| frames.borrow_mut().pop()) else {
            return false;
        };
        let own = frame.watchdog_id.is_some_and(disarm) || frame.nested_expired;
        FRAMES.with(|frames| {
            let mut frames = frames.borrow_mut();
            let mut enclosing = frames
                .iter_mut()
                .filter(|outer| outer.store_key == frame.store_key);
            if own {
                // The store stays interrupted until its outermost call returns.
                enclosing.for_each(|outer| outer.nested_expired = true);
                true
            } else {
                enclosing.any(|outer| outer.watchdog_id.is_some_and(is_expired))
            }
        })
    }

    fn is_expired(id: u64) -> bool {
        watchdog()
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .get(&id)
            .is_some_and(|entry| entry.expired)
    }

    fn arm(interrupter: Interrupter, timeout: Duration) -> u64 {
        let watchdog = watchdog();
        let mut state = watchdog
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let id = state.next_id;
        state.next_id += 1;
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(60 * 60 * 24 * 365));
        state.entries.insert(
            id,
            Entry {
                deadline,
                interrupter,
                expired: false,
            },
        );
        drop(state);
        watchdog.wakeup.notify_one();
        id
    }

    fn disarm(id: u64) -> bool {
        let mut state = watchdog()
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.entries.remove(&id).is_some_and(|entry| entry.expired)
    }
}
