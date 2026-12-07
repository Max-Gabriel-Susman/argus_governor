//! One task's waker, set by the task and taken by an interrupt handler.
//!
//! The task registers its waker before it looks at the device; the handler
//! wakes whoever is registered. Either can interrupt the other (the handler
//! the task, on one core), so the slot is guarded by two bits: REGISTERING
//! while the task writes it, WAKING while the handler takes it. A wake that
//! lands during a registration is not lost: the task sees the WAKING bit
//! when it finishes and wakes itself.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU8, Ordering};
use core::task::Waker;

const WAITING: u8 = 0;
const REGISTERING: u8 = 1;
const WAKING: u8 = 2;

pub struct WakerSlot {
    state: AtomicU8,
    waker: UnsafeCell<Option<Waker>>,
}

// The state bits make access to `waker` exclusive: only whoever moved the
// state out of WAITING touches it.
unsafe impl Sync for WakerSlot {}

impl WakerSlot {
    pub const fn new() -> Self {
        WakerSlot {
            state: AtomicU8::new(WAITING),
            waker: UnsafeCell::new(None),
        }
    }

    /// Registers `waker` to be woken by the next [`wake`](Self::wake).
    pub fn register(&self, waker: &Waker) {
        if self.begin(waker) {
            self.finish();
        }
    }

    /// The registration's first half: take the slot and write the waker.
    /// Whether the slot was taken, so [`finish`](Self::finish) must follow.
    fn begin(&self, waker: &Waker) -> bool {
        match self.state.compare_exchange(
            WAITING,
            REGISTERING,
            Ordering::Acquire,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                // Only we hold REGISTERING, so only we touch the slot.
                let slot = unsafe { &mut *self.waker.get() };
                if !slot.as_ref().is_some_and(|w| w.will_wake(waker)) {
                    *slot = Some(waker.clone());
                }
                true
            }
            // A wake is under way: it may have taken an older waker, so
            // wake this one too.
            Err(WAKING) => {
                waker.wake_by_ref();
                false
            }
            // Another registration is under way; it can't be this task's,
            // which is here.
            Err(_) => false,
        }
    }

    /// The second half: give the slot back, or, if a wake came while we
    /// wrote, take the waker it left to us and wake it.
    fn finish(&self) {
        if self
            .state
            .compare_exchange(REGISTERING, WAITING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            let taken = unsafe { (*self.waker.get()).take() };
            self.state.store(WAITING, Ordering::Release);
            if let Some(w) = taken {
                w.wake();
            }
        }
    }

    /// Wakes whoever registered last, once. Safe to call from an interrupt
    /// handler.
    pub fn wake(&self) {
        if self.state.fetch_or(WAKING, Ordering::AcqRel) == WAITING {
            // Nobody else is in the slot.
            let taken = unsafe { (*self.waker.get()).take() };
            self.state.fetch_and(!WAKING, Ordering::Release);
            if let Some(w) = taken {
                w.wake();
            }
        }
        // Otherwise a registration is under way and will see WAKING, or
        // another wake is: either way the waker gets woken.
    }
}

impl Default for WakerSlot {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::task::Wake;

    struct Count(AtomicUsize);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counting() -> (Arc<Count>, Waker) {
        let count = Arc::new(Count(AtomicUsize::new(0)));
        (count.clone(), Waker::from(count))
    }

    #[test]
    fn a_wake_reaches_the_registered_waker_once() {
        let slot = WakerSlot::new();
        let (count, waker) = counting();
        slot.wake();
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
        slot.register(&waker);
        slot.wake();
        slot.wake();
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_latest_registration_wins() {
        let slot = WakerSlot::new();
        let (old, old_waker) = counting();
        let (new, new_waker) = counting();
        slot.register(&old_waker);
        slot.register(&new_waker);
        slot.wake();
        assert_eq!(old.0.load(Ordering::SeqCst), 0);
        assert_eq!(new.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_wake_during_a_registration_is_not_lost() {
        // The handler runs between the registration's two halves.
        let slot = WakerSlot::new();
        let (count, waker) = counting();
        assert!(slot.begin(&waker));
        slot.wake();
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
        slot.finish();
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        assert_eq!(slot.state.load(Ordering::SeqCst), WAITING);
    }

    #[test]
    fn a_registration_during_a_wake_wakes_itself() {
        // The task registers while the handler holds the slot (another
        // core, or a nested handler).
        let slot = WakerSlot::new();
        let (count, waker) = counting();
        slot.state.store(WAKING, Ordering::SeqCst);
        assert!(!slot.begin(&waker));
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn wakes_from_another_thread_are_never_lost() {
        let slot = Arc::new(WakerSlot::new());
        let (count, waker) = counting();
        let waking = slot.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..10_000 {
                waking.wake();
            }
        });
        for _ in 0..10_000 {
            slot.register(&waker);
        }
        handle.join().unwrap();
        // Whatever the interleaving, the last registration is either woken
        // or still waiting for the next wake.
        slot.wake();
        assert!(count.0.load(Ordering::SeqCst) >= 1);
        assert_eq!(slot.state.load(Ordering::SeqCst), WAITING);
    }
}
