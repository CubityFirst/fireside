//! Tasks and timers on whichever event loop the core runs on: tokio natively, the browser's own
//! in the web build. Code shared by both builds uses these; native-only modules use tokio directly.

use std::future::Future;
use std::time::Duration;

use futures_util::future::{AbortHandle, abortable};
pub use web_time::{Instant, SystemTime, UNIX_EPOCH};

/// `Send` natively, where tasks move between worker threads. Browser tasks stay on the one
/// thread and may hold JavaScript objects, which aren't `Send`.
#[cfg(not(web))]
pub trait MaybeSend: Send {}
#[cfg(not(web))]
impl<T: Send> MaybeSend for T {}
#[cfg(web)]
pub trait MaybeSend {}
#[cfg(web)]
impl<T> MaybeSend for T {}

/// A spawned task. Dropping it leaves the task running; [`Task::abort`] stops it.
pub struct Task(AbortHandle);

impl Task {
    pub fn abort(&self) {
        self.0.abort();
    }
}

/// Runs `future` in the background.
pub fn spawn(future: impl Future<Output = ()> + MaybeSend + 'static) -> Task {
    let (future, handle) = abortable(future);
    #[cfg(not(web))]
    tokio::spawn(future);
    #[cfg(web)]
    wasm_bindgen_futures::spawn_local(async move {
        let _ = future.await;
    });
    Task(handle)
}

/// Runs `work`, which may wait for the disk, where it holds nothing else up. A browser has no such
/// place, nor a disk to wait for: there it runs right away.
pub fn spawn_blocking(work: impl FnOnce() + MaybeSend + 'static) {
    #[cfg(not(web))]
    drop(tokio::task::spawn_blocking(work));
    #[cfg(web)]
    work();
}

pub async fn sleep(duration: Duration) {
    #[cfg(not(web))]
    tokio::time::sleep(duration).await;
    #[cfg(web)]
    web::sleep(duration).await;
}

/// The future's output, or `Err` if it took longer than `duration`.
pub async fn timeout<F: Future>(duration: Duration, future: F) -> Result<F::Output, TimedOut> {
    // Like tokio's: an operation that's ready wins over the deadline.
    tokio::select! {
        biased;
        output = future => Ok(output),
        () = sleep(duration) => Err(TimedOut),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimedOut;

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("timed out")
    }
}

impl std::error::Error for TimedOut {}

/// Ticks every `period`. A late tick pushes the next one back rather than bunching up.
pub struct Interval {
    next: Instant,
    period: Duration,
}

impl Interval {
    /// The first tick is immediate.
    pub fn new(period: Duration) -> Self {
        Self::starting_at(Instant::now(), period)
    }

    pub fn starting_at(first: Instant, period: Duration) -> Self {
        Self { next: first, period }
    }

    pub async fn tick(&mut self) {
        let now = Instant::now();
        if self.next > now {
            sleep(self.next - now).await;
        }
        let now = Instant::now();
        self.next = if now > self.next + self.period { now + self.period } else { self.next + self.period };
    }

    /// Makes the next tick immediate.
    pub fn reset_immediately(&mut self) {
        self.next = Instant::now();
    }
}

#[cfg(web)]
mod web {
    use std::time::Duration;

    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        // On the global object, so it works in windows and workers alike.
        #[wasm_bindgen(js_name = setTimeout)]
        fn set_timeout(callback: &js_sys::Function, ms: i32) -> JsValue;
    }

    pub async fn sleep(duration: Duration) {
        let ms = duration.as_millis().min(i32::MAX as u128) as i32;
        let promise = js_sys::Promise::new(&mut |resolve, _| {
            set_timeout(&resolve, ms);
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }
}

#[cfg(all(test, not(web)))]
mod tests {
    use super::*;

    // Real time: `Instant` is std's, which tokio's paused clock doesn't move.
    #[tokio::test]
    async fn intervals_tick_on_time_and_skip_missed_ticks() {
        let period = Duration::from_millis(50);
        let start = Instant::now();
        let mut ticks = Interval::new(period);
        ticks.tick().await;
        assert!(start.elapsed() < period);
        ticks.tick().await;
        assert!(start.elapsed() >= period);
        // Running late doesn't bunch the missed ticks up.
        std::thread::sleep(period * 3);
        ticks.tick().await;
        let late = Instant::now();
        ticks.tick().await;
        assert!(late.elapsed() >= period * 9 / 10);
    }

    #[tokio::test]
    async fn timeouts_and_aborts() {
        assert_eq!(timeout(Duration::from_millis(10), std::future::pending::<()>()).await, Err(TimedOut));
        assert_eq!(timeout(Duration::from_secs(1), async { 5 }).await, Ok(5));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let task = spawn(async move {
            std::future::pending::<()>().await;
            drop(tx);
        });
        task.abort();
        // Aborting drops the future, and with it the sender.
        assert!(rx.await.is_err());
    }
}
