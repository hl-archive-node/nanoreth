//! Shared utilities for block sources

use super::BlockNotFound;
use futures::{StreamExt, TryStreamExt, stream::FuturesUnordered};
use std::{future::Future, time::Duration};
use tracing::debug;

/// How long a single-block request may run before a parallel copy of it is sent.
pub const HEDGE_DELAY: Duration = Duration::from_secs(1);
/// Copies of a single-block request that may be sent in total, the first included.
pub const MAX_HEDGED_REQUESTS: usize = 3;

/// Runs `request`, and sends another copy of it every `delay` it goes unanswered, up to
/// `max_requests` in total. Returns the first success and drops the other copies. Fails once
/// every copy sent has failed, or as soon as one answers [`BlockNotFound`]: the source has
/// answered, so a copy still pending is only a slow way to the same answer.
///
/// Meant for one idempotent remote request that now and then never answers until the client
/// times out (an S3 GET on a congested link). A quick answer, a miss included, sends no copy.
pub async fn hedged<T, F, Fut>(delay: Duration, max_requests: usize, request: F) -> eyre::Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = eyre::Result<T>>,
{
    let mut requests = FuturesUnordered::new();
    requests.push(request());
    let mut sent = 1;
    // Rearmed only when a copy is sent, so a failed copy does not delay the next one.
    let next_copy = tokio::time::sleep(delay);
    tokio::pin!(next_copy);
    loop {
        tokio::select! {
            Some(result) = requests.next() => match result {
                Err(err) if requests.is_empty() || err.is::<BlockNotFound>() => return Err(err),
                Err(err) => debug!(%err, "Request failed, waiting on a parallel copy"),
                ok => return ok,
            },
            _ = &mut next_copy, if sent < max_requests => {
                debug!("Request is slow, sending a parallel copy");
                requests.push(request());
                sent += 1;
                next_copy.as_mut().reset(tokio::time::Instant::now() + delay);
            }
        }
    }
}

/// Runs `f` up to `max_attempts` times, doubling the delay after each failure.
/// `on_retry` is called with the failed attempt number and its error before each retry.
pub async fn retry_with_backoff<T, F, Fut>(
    max_attempts: u32,
    initial_backoff: Duration,
    mut f: F,
    mut on_retry: impl FnMut(u32, &eyre::Report),
) -> eyre::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = eyre::Result<T>>,
{
    let mut backoff = initial_backoff;
    let mut attempt = 1;
    loop {
        match f().await {
            Ok(value) => return Ok(value),
            // A block that does not exist is not worth asking for again.
            Err(err) if attempt < max_attempts && !err.is::<BlockNotFound>() => {
                on_retry(attempt, &err);
                tokio::time::sleep(backoff).await;
                backoff *= 2;
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Fetches every height with `tokio::spawn`, keeping at most `concurrency` fetches in flight
/// (a sliding window, so one slow fetch does not hold back the rest), and returns the
/// results in input order. Fails on the first fetch error.
pub async fn fetch_ordered<T, F, Fut>(
    heights: Vec<u64>,
    concurrency: usize,
    fetch: F,
) -> eyre::Result<Vec<T>>
where
    F: Fn(u64) -> Fut,
    Fut: Future<Output = eyre::Result<T>> + Send + 'static,
    T: Send + 'static,
{
    futures::stream::iter(heights)
        .map(|height| tokio::spawn(fetch(height)))
        .buffered(concurrency.max(1))
        .map(|joined| joined.map_err(|e| eyre::eyre!(e))?)
        .try_collect()
        .await
}

/// Finds the file/directory with the largest number in its name from a list of files
pub fn name_with_largest_number(files: &[String], is_dir: bool) -> Option<(u64, String)> {
    let mut files = files
        .iter()
        .filter_map(|file_raw| {
            let file = file_raw.strip_suffix("/").unwrap_or(file_raw);
            let file = file.split("/").last().unwrap();
            let stem = if is_dir { file } else { file.strip_suffix(".rmp.lz4")? };
            stem.parse::<u64>().ok().map(|number| (number, file_raw.to_string()))
        })
        .collect::<Vec<_>>();
    if files.is_empty() {
        return None;
    }
    files.sort_by_key(|(number, _)| *number);
    files.last().cloned()
}

/// Generates the RMP file path for a given block height
pub fn rmp_path(height: u64) -> String {
    let f = ((height - 1) / 1_000_000) * 1_000_000;
    let s = ((height - 1) / 1_000) * 1_000;
    format!("{f}/{s}/{height}.rmp.lz4")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    };

    const TEST_BACKOFF: Duration = Duration::from_millis(1);

    #[tokio::test]
    async fn hedged_sends_one_request_when_it_answers_quickly() {
        for answer in [Ok(7), Err("not found")] {
            let calls = AtomicUsize::new(0);

            let result = hedged(Duration::from_millis(200), 3, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                answer.map_err(|err| eyre::eyre!(err))
            })
            .await;

            assert_eq!(result.ok(), answer.ok());
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn hedged_does_not_wait_on_a_hung_request() {
        // The second copy's answer is returned, be it the block or a miss.
        for found in [true, false] {
            let calls = AtomicUsize::new(0);

            let result = tokio::time::timeout(
                Duration::from_secs(2),
                hedged(Duration::from_millis(20), 3, || {
                    let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
                    async move {
                        if first {
                            futures::future::pending::<()>().await;
                        }
                        if found { Ok(7) } else { Err(eyre::Report::new(BlockNotFound(7))) }
                    }
                }),
            )
            .await
            .expect("stayed stuck on the hung request");

            assert_eq!(result.as_ref().ok(), found.then_some(&7));
            assert!(found || result.unwrap_err().is::<BlockNotFound>());
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hedged_waits_on_a_parallel_copy_when_one_fails() {
        let calls = AtomicUsize::new(0);

        // The first copy fails after 50 ms; the second, sent at 20 ms, answers at 120 ms.
        let result = hedged(Duration::from_millis(20), 2, || {
            let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                if first {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    return Err(eyre::eyre!("transient error"));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(7)
            }
        })
        .await;

        assert_eq!(result.unwrap(), 7);
    }

    #[tokio::test(start_paused = true)]
    async fn hedged_failed_copy_does_not_delay_the_next_one() {
        let calls = AtomicUsize::new(0);
        let started = tokio::time::Instant::now();

        // Copy 1 hangs; copy 2, sent at 200 ms, fails at 350 ms; copy 3 is due at 400 ms, not
        // 200 ms after the failure (550 ms).
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            hedged(Duration::from_millis(200), 3, || {
                let call = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    match call {
                        0 => futures::future::pending().await,
                        1 => {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                            Err(eyre::eyre!("transient error"))
                        }
                        _ => Ok(7),
                    }
                }
            }),
        )
        .await;

        assert_eq!(result.expect("third copy was late").unwrap(), 7, "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn hedged_fails_once_every_copy_failed() {
        let calls = AtomicUsize::new(0);

        let result: eyre::Result<()> = hedged(Duration::from_millis(5), 3, || {
            calls.fetch_add(1, Ordering::SeqCst);
            async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                Err(eyre::eyre!("down"))
            }
        })
        .await;

        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn retry_succeeds_after_transient_failures() {
        let calls = AtomicU32::new(0);
        let mut retried = Vec::new();
        let result = retry_with_backoff(
            6,
            TEST_BACKOFF,
            || {
                let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                async move { if call < 3 { Err(eyre::eyre!("stalled")) } else { Ok(call) } }
            },
            |attempt, _| retried.push(attempt),
        )
        .await;
        assert_eq!(result.unwrap(), 3);
        assert_eq!(retried, vec![1, 2]);
    }

    #[tokio::test]
    async fn retry_does_not_ask_again_for_a_block_not_found() {
        let calls = AtomicU32::new(0);
        let result: eyre::Result<()> = retry_with_backoff(
            4,
            TEST_BACKOFF,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(eyre::Report::new(BlockNotFound(7))) }
            },
            |_, _| {},
        )
        .await;
        assert!(result.unwrap_err().is::<BlockNotFound>());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retry_gives_up_after_max_attempts() {
        let calls = AtomicU32::new(0);
        let result: eyre::Result<()> = retry_with_backoff(
            4,
            TEST_BACKOFF,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(eyre::eyre!("stalled")) }
            },
            |_, _| {},
        )
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fetch_ordered_keeps_order_and_bounds_in_flight() {
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let heights: Vec<u64> = (1..=50).collect();
        let results = fetch_ordered(heights.clone(), 4, |height| {
            let in_flight = in_flight.clone();
            let max_in_flight = max_in_flight.clone();
            async move {
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(now, Ordering::SeqCst);
                // Later heights finish sooner, so completion order differs from input order.
                tokio::time::sleep(Duration::from_millis(50 - height)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(height)
            }
        })
        .await
        .unwrap();
        assert_eq!(results, heights);
        assert!(max_in_flight.load(Ordering::SeqCst) <= 4);
    }

    #[tokio::test]
    async fn fetch_ordered_fails_on_a_failed_fetch() {
        let result = fetch_ordered((1..=10).collect(), 4, |height| async move {
            if height == 7 { Err(eyre::eyre!("missing block {height}")) } else { Ok(height) }
        })
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn fetch_ordered_with_retry_survives_a_transient_failure() {
        let failed_once = Arc::new(AtomicU32::new(0));
        let results = fetch_ordered((1..=10).collect(), 4, |height| {
            let failed_once = failed_once.clone();
            async move {
                retry_with_backoff(
                    3,
                    TEST_BACKOFF,
                    || {
                        let fail = height == 7 && failed_once.fetch_add(1, Ordering::SeqCst) == 0;
                        async move { if fail { Err(eyre::eyre!("stalled")) } else { Ok(height) } }
                    },
                    |_, _| {},
                )
                .await
            }
        })
        .await
        .unwrap();
        assert_eq!(results, (1..=10).collect::<Vec<_>>());
        assert_eq!(failed_once.load(Ordering::SeqCst), 2);
    }
}
