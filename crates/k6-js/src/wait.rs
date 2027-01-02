//! Interruptible waits for the dedicated scheduler threads.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Instant;

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Park this thread until `event` completes or `deadline` passes, and return
/// `None` at the deadline. An event that has already completed wins over a
/// deadline that has already passed.
///
/// Use it with events that need no runtime, such as channels and cancellation
/// tokens. Tokio's timers round up to the next millisecond, which is too coarse
/// for pacing arrivals. Parking is not, and needs no runtime on these threads.
///
/// Must not be called on a thread that is driving a runtime, as it blocks.
pub(crate) fn wait_until<F: Future>(deadline: Instant, event: F) -> Option<F::Output> {
    let mut event = pin!(event);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = event.as_mut().poll(&mut cx) {
            return Some(output);
        }
        // `None` once the deadline has passed.
        let left = deadline.checked_duration_since(Instant::now())?;
        if left.is_zero() {
            return None;
        }
        // A wake since the poll makes this return at once. It may also return
        // for no reason, so poll again either way.
        thread::park_timeout(left);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    const FAR: Duration = Duration::from_secs(3600);

    #[test]
    fn a_completed_event_wins_over_a_passed_deadline() {
        let now = Instant::now();
        assert_eq!(wait_until(now, async { 1 }), Some(1));
        assert_eq!(wait_until(now, std::future::pending::<()>()), None);
    }

    #[test]
    fn the_deadline_is_never_early() {
        for micros in [0, 50, 700, 3_000] {
            let deadline = Instant::now() + Duration::from_micros(micros);
            assert_eq!(wait_until(deadline, std::future::pending::<()>()), None);
            assert!(Instant::now() >= deadline);
        }
    }

    /// The wake falls between the poll and the park, where it is easiest to lose.
    #[test]
    fn a_wake_before_parking_is_not_lost() {
        let polls = Cell::new(0);
        let event = std::future::poll_fn(|cx| {
            polls.set(polls.get() + 1);
            if polls.get() == 1 {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(())
        });
        assert_eq!(wait_until(Instant::now() + FAR, event), Some(()));
        assert_eq!(polls.get(), 2);
    }

    /// Unparking the thread for another reason must not end the wait.
    #[test]
    fn a_stray_unpark_does_not_end_the_wait() {
        thread::current().unpark();
        let deadline = Instant::now() + Duration::from_millis(20);
        assert_eq!(wait_until(deadline, std::future::pending::<()>()), None);
        assert!(Instant::now() >= deadline);
    }

    /// Cancelling at any point around the start of the wait ends it. A lost wakeup
    /// would hang this test for an hour.
    #[test]
    fn cancellation_from_another_thread_ends_the_wait() {
        for _ in 0..2_000 {
            let token = CancellationToken::new();
            let remote = token.clone();
            let canceller = thread::spawn(move || remote.cancel());
            let ended = wait_until(Instant::now() + FAR, token.cancelled());
            assert_eq!(ended, Some(()));
            canceller.join().unwrap();
        }
    }

    #[test]
    fn a_closed_channel_ends_the_wait() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<u8>();
        let sender = thread::spawn(move || drop(tx));
        assert_eq!(wait_until(Instant::now() + FAR, rx.recv()), Some(None));
        sender.join().unwrap();
    }
}
