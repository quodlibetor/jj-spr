/*
 * Copyright (c) Radical HQ Limited
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! How fast jj-spr talks to GitHub, and what it does when GitHub says it is
//! talking too fast.
//!
//! `jj spr diff` sends a round's requests together so that a run's wait does not
//! grow with the stack. GitHub's documentation asks for the opposite — requests
//! made "serially instead of concurrently", and a pause of at least a second
//! between requests that change something — on pain of its secondary rate
//! limits, which it does not fully disclose. The compromise here:
//!
//! - **At most [`IN_FLIGHT`] requests at once.** A stack's worth of requests is
//!   far inside the limits GitHub does publish, and a cap keeps a tall stack
//!   from becoming a burst.
//! - **Once GitHub rate-limits a run, the rest of the run goes one request at a
//!   time**, with [`WRITE_GAP`] between requests that change something, as the
//!   documentation asks.
//! - **A rate-limited request is retried**, after the wait GitHub's documentation
//!   prescribes: `retry-after` where GitHub sends it; the primary limit's reset
//!   where that has run out, unless it is too far off to wait for; otherwise a
//!   minute, doubling each time, for at most [`ATTEMPTS`] attempts in all.
//!
//! Retrying is safe because a rate-limited request is one GitHub refused
//! outright: nothing it asked for happened.

use std::{
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use tokio::sync::{Mutex, Semaphore, SemaphorePermit};

use crate::output::output;

/// Requests to GitHub in flight at once, until GitHub rate-limits the run.
pub const IN_FLIGHT: u32 = 4;

/// Attempts at one request, the first included, before a rate limit is
/// reported as the failure it is.
pub const ATTEMPTS: u32 = 3;

/// How long to wait after a rate limit GitHub gave no wait for: "at least one
/// minute", in its words.
pub const FIRST_WAIT: Duration = Duration::from_secs(60);

/// The longest a run waits for the primary rate limit to reset. Past this the
/// run fails and says when it would have reset, rather than sitting silent.
pub const LONGEST_RESET_WAIT: Duration = Duration::from_secs(120);

/// The pause between requests that change something, once a run is going one
/// request at a time.
pub const WRITE_GAP: Duration = Duration::from_secs(1);

/// Whether a request changes anything on GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Read,
    Write,
}

/// What a rate-limited response said about when to try again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backoff {
    /// GitHub named the wait.
    After(Duration),
    /// GitHub named no wait, so the documented default applies.
    Unspecified,
}

/// The pacing shared by every request a process makes. One per process, like
/// the GitHub client itself: [`GITHUB`].
pub struct Throttle {
    permits: Semaphore,
    /// Set by the first rate limit, and from then on every request takes all
    /// the permits.
    serial: AtomicBool,
    /// When the last request that changed something was sent, for
    /// [`WRITE_GAP`]. Only kept once the throttle is serial.
    last_write: Mutex<Option<tokio::time::Instant>>,
}

/// The throttle every request to GitHub goes through.
pub static GITHUB: Throttle = Throttle::new();

impl Throttle {
    pub const fn new() -> Self {
        Self {
            permits: Semaphore::const_new(IN_FLIGHT as usize),
            serial: AtomicBool::new(false),
            last_write: Mutex::const_new(None),
        }
    }

    /// Whether GitHub has rate-limited this throttle's requests yet.
    pub fn is_serial(&self) -> bool {
        self.serial.load(Ordering::SeqCst)
    }

    /// Make the request `attempt` makes, paced, retrying it while
    /// `rate_limited` says GitHub refused it for going too fast.
    pub async fn send<T, E, Fut>(
        &self,
        kind: Kind,
        attempt: impl Fn() -> Fut,
        rate_limited: impl Fn(&E) -> Option<Backoff>,
    ) -> std::result::Result<T, E>
    where
        Fut: Future<Output = std::result::Result<T, E>>,
    {
        let mut failures = 0;

        loop {
            let outcome = {
                let _permit = self.acquire().await;
                if kind == Kind::Write && self.is_serial() {
                    self.space_out_writes().await;
                }

                attempt().await
            };

            let backoff = match &outcome {
                Err(error) => rate_limited(error),
                Ok(_) => None,
            };
            let Some(backoff) = backoff else {
                return outcome;
            };

            failures += 1;
            let first = !self.serial.swap(true, Ordering::SeqCst);
            if failures >= ATTEMPTS {
                return outcome;
            }

            let wait = match backoff {
                Backoff::After(wait) => wait,
                Backoff::Unspecified => FIRST_WAIT * 2u32.pow(failures - 1),
            };

            // Saying so matters more than the wording: a minute of silence
            // reads as a hang.
            let _ = output(
                "⏳",
                &format!(
                    "GitHub asked jj-spr to slow down; trying again in {}s{}",
                    wait.as_secs(),
                    if first {
                        ", and sending one request at a time for the rest of this run"
                    } else {
                        ""
                    }
                ),
            );
            tokio::time::sleep(wait).await;
        }
    }

    async fn acquire(&self) -> SemaphorePermit<'_> {
        let permits = if self.is_serial() { IN_FLIGHT } else { 1 };

        self.permits
            .acquire_many(permits)
            .await
            .expect("the throttle's semaphore is never closed")
    }

    async fn space_out_writes(&self) {
        let mut last_write = self.last_write.lock().await;

        if let Some(last) = *last_write {
            tokio::time::sleep_until(last + WRITE_GAP).await;
        }
        *last_write = Some(tokio::time::Instant::now());
    }
}

impl Default for Throttle {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether octocrab's `error` is GitHub rate-limiting the request.
///
/// A 429 always is. A 403 is also what GitHub answers for missing permissions,
/// so it counts only where the message says it is a rate limit — which is how
/// GitHub's documentation tells the two apart ("an error message that indicates
/// that you exceeded a secondary rate limit"). octocrab keeps none of the
/// response's headers, so the wait is GitHub's documented default.
pub fn octocrab_backoff(error: &octocrab::Error) -> Option<Backoff> {
    let octocrab::Error::GitHub { source, .. } = error else {
        return None;
    };

    is_rate_limit(source.status_code.as_u16(), &source.message).then_some(Backoff::Unspecified)
}

/// Whether a response with `status` and error `message` is a rate limit.
pub fn is_rate_limit(status: u16, message: &str) -> bool {
    status == 429 || (status == 403 && message.to_lowercase().contains("rate limit"))
}

/// What a GraphQL response said about when to try again, where it was a rate
/// limit: GitHub answers those with a 200 or a 403 and an error message saying
/// so, and names the wait in its headers.
///
/// `reset_in` is how far off `x-ratelimit-reset` is; it is only consulted where
/// `x-ratelimit-remaining` has run out, and only waited for where it is near.
pub fn graphql_backoff(
    status: u16,
    retry_after: Option<&str>,
    remaining: Option<&str>,
    reset_in: Option<Duration>,
    messages: &[String],
) -> Option<Backoff> {
    let limited = status == 429
        || remaining == Some("0")
        || messages
            .iter()
            .any(|message| message.to_lowercase().contains("rate limit"));

    if !limited {
        return None;
    }

    if let Some(seconds) = retry_after.and_then(|value| value.trim().parse::<u64>().ok()) {
        return Some(Backoff::After(Duration::from_secs(seconds)));
    }

    if remaining == Some("0") {
        return reset_in
            .filter(|wait| *wait <= LONGEST_RESET_WAIT)
            .map(Backoff::After);
    }

    Some(Backoff::Unspecified)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    const LATENCY: Duration = Duration::from_millis(100);

    /// A request that takes [`LATENCY`] and fails as rate-limited the first
    /// `refusals` times it is made.
    fn request(
        refusals: Arc<AtomicU32>,
    ) -> impl Fn() -> std::pin::Pin<Box<dyn Future<Output = std::result::Result<(), Backoff>>>>
    {
        move || {
            let refusals = refusals.clone();
            Box::pin(async move {
                tokio::time::sleep(LATENCY).await;
                // The tests run on one thread, so nothing comes between the
                // load and the decrement.
                if refusals.load(Ordering::SeqCst) > 0 {
                    refusals.fetch_sub(1, Ordering::SeqCst);
                    Err(Backoff::Unspecified)
                } else {
                    Ok(())
                }
            })
        }
    }

    fn backoff(error: &Backoff) -> Option<Backoff> {
        Some(*error)
    }

    async fn run_together(throttle: &Throttle, kind: Kind, count: usize, refusals: u32) {
        let refusals = Arc::new(AtomicU32::new(refusals));
        futures::future::join_all(
            (0..count).map(|_| throttle.send(kind, request(refusals.clone()), backoff)),
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn no_more_than_the_cap_are_in_flight_at_once() {
        let throttle = Throttle::new();
        let started = tokio::time::Instant::now();

        run_together(&throttle, Kind::Read, IN_FLIGHT as usize * 2, 0).await;

        assert_eq!(started.elapsed(), LATENCY * 2);
        assert!(!throttle.is_serial());
    }

    #[tokio::test(start_paused = true)]
    async fn a_rate_limit_is_waited_out_and_the_request_made_again() {
        let throttle = Throttle::new();
        let started = tokio::time::Instant::now();

        let outcome = throttle
            .send(Kind::Read, request(Arc::new(AtomicU32::new(1))), backoff)
            .await;

        assert_eq!(outcome, Ok(()));
        assert_eq!(started.elapsed(), LATENCY + FIRST_WAIT + LATENCY);
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_doubles_and_the_request_gives_up_in_the_end() {
        let throttle = Throttle::new();
        let started = tokio::time::Instant::now();

        let outcome = throttle
            .send(
                Kind::Read,
                request(Arc::new(AtomicU32::new(u32::MAX))),
                backoff,
            )
            .await;

        assert_eq!(outcome, Err(Backoff::Unspecified));
        assert_eq!(
            started.elapsed(),
            LATENCY * ATTEMPTS + FIRST_WAIT + FIRST_WAIT * 2,
            "{ATTEMPTS} attempts with a minute, then two, between them"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_github_names_is_the_wait_taken() {
        let throttle = Throttle::new();
        let started = tokio::time::Instant::now();
        let tries = AtomicU32::new(0);

        let outcome = throttle
            .send(
                Kind::Read,
                || {
                    let first = tries.fetch_add(1, Ordering::SeqCst) == 0;
                    async move { if first { Err(()) } else { Ok(()) } }
                },
                |_: &()| Some(Backoff::After(Duration::from_secs(7))),
            )
            .await;

        assert_eq!(outcome, Ok(()));
        assert_eq!(started.elapsed(), Duration::from_secs(7));
    }

    #[tokio::test(start_paused = true)]
    async fn after_a_rate_limit_requests_go_one_at_a_time_and_writes_a_second_apart() {
        let throttle = Throttle::new();
        run_together(&throttle, Kind::Read, 1, 1).await;
        assert!(throttle.is_serial());

        let started = tokio::time::Instant::now();
        run_together(&throttle, Kind::Read, 4, 0).await;
        assert_eq!(started.elapsed(), LATENCY * 4, "reads, one after another");

        let started = tokio::time::Instant::now();
        run_together(&throttle, Kind::Write, 3, 0).await;
        assert_eq!(
            started.elapsed(),
            WRITE_GAP * 2 + LATENCY,
            "writes, each sent a second after the last was"
        );
    }

    #[test]
    fn a_403_is_a_rate_limit_only_when_it_says_so() {
        assert!(is_rate_limit(429, "anything"));
        assert!(is_rate_limit(
            403,
            "You have exceeded a secondary rate limit. Please wait a few minutes."
        ));
        assert!(is_rate_limit(403, "API rate limit exceeded for user ID 1."));
        assert!(!is_rate_limit(
            403,
            "Resource not accessible by integration"
        ));
        assert!(!is_rate_limit(422, "Validation Failed"));
    }

    #[test]
    fn a_graphql_rate_limit_takes_the_wait_github_names() {
        let limited = ["You have exceeded a secondary rate limit.".to_string()];

        assert_eq!(graphql_backoff(200, None, None, None, &[]), None);
        assert_eq!(
            graphql_backoff(200, None, None, None, &["Could not resolve".to_string()]),
            None
        );
        assert_eq!(
            graphql_backoff(403, Some("30"), None, None, &limited),
            Some(Backoff::After(Duration::from_secs(30)))
        );
        assert_eq!(
            graphql_backoff(200, None, None, None, &limited),
            Some(Backoff::Unspecified)
        );
        assert_eq!(
            graphql_backoff(200, None, Some("0"), Some(Duration::from_secs(40)), &[]),
            Some(Backoff::After(Duration::from_secs(40)))
        );
        assert_eq!(
            graphql_backoff(200, None, Some("0"), Some(Duration::from_secs(1800)), &[]),
            None,
            "a reset half an hour off is not waited for"
        );
    }
}
