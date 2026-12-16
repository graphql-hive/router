use std::{future::Future, time::SystemTime};

use retry_policies::{policies::ExponentialBackoff, RetryDecision, RetryPolicy};

/// A failed try at one endpoint, and whether trying again could help.
pub(crate) struct Failed<E> {
    pub error: E,
    pub retryable: bool,
}

impl<E> Failed<E> {
    pub fn retryable(error: E) -> Self {
        Self {
            error,
            retryable: true,
        }
    }

    pub fn fatal(error: E) -> Self {
        Self {
            error,
            retryable: false,
        }
    }
}

/// Statuses where asking again later could get a different answer.
pub(crate) fn is_transient(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// Tries every endpoint once, in order, then waits and goes again, until one answers or the
/// policy runs out. Retries go round the whole list, so a dead primary costs one failed try
/// before the mirror gets asked, not the primary's whole retry budget.
///
/// A round where nothing failed in a retryable way (say every circuit breaker is open) ends it
/// right away, so a caller isn't held up waiting on endpoints we already know are down.
pub(crate) async fn try_endpoints<T, E, Fut>(
    endpoints: usize,
    policy: &ExponentialBackoff,
    mut call: impl FnMut(usize) -> Fut,
) -> Result<T, E>
where
    Fut: Future<Output = Result<T, Failed<E>>>,
{
    let started_at = SystemTime::now();
    let mut rounds = 0;

    loop {
        let mut last_error = None;
        let mut worth_retrying = false;

        for index in 0..endpoints {
            match call(index).await {
                Ok(value) => return Ok(value),
                Err(failed) => {
                    worth_retrying |= failed.retryable;
                    last_error = Some(failed.error);
                }
            }
        }

        let Some(error) = last_error else {
            unreachable!("try_endpoints needs at least one endpoint");
        };

        if !worth_retrying {
            return Err(error);
        }

        let RetryDecision::Retry { execute_after } = policy.should_retry(started_at, rounds) else {
            return Err(error);
        };

        rounds += 1;
        let wait = execute_after
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, time::Duration};

    use super::*;

    fn policy(max_retries: u32) -> ExponentialBackoff {
        ExponentialBackoff::builder()
            .retry_bounds(Duration::from_millis(1), Duration::from_millis(1))
            .build_with_max_retries(max_retries)
    }

    #[tokio::test]
    async fn a_dead_primary_costs_one_try_before_the_mirror() {
        let calls = RefCell::new(vec![]);
        let result: Result<&str, &str> = try_endpoints(2, &policy(10), |index| {
            calls.borrow_mut().push(index);
            async move {
                match index {
                    0 => Err(Failed::retryable("primary down")),
                    _ => Ok("from mirror"),
                }
            }
        })
        .await;

        assert_eq!(result, Ok("from mirror"));
        assert_eq!(*calls.borrow(), vec![0, 1]);
    }

    #[tokio::test]
    async fn retries_go_round_the_whole_list() {
        let calls = RefCell::new(vec![]);
        let result: Result<(), &str> = try_endpoints(2, &policy(2), |index| {
            calls.borrow_mut().push(index);
            async move { Err(Failed::retryable(if index == 0 { "a" } else { "b" })) }
        })
        .await;

        assert_eq!(result, Err("b"));
        assert_eq!(*calls.borrow(), vec![0, 1, 0, 1, 0, 1]);
    }

    #[tokio::test]
    async fn no_retry_when_nothing_was_retryable() {
        let calls = RefCell::new(0);
        let result: Result<(), &str> = try_endpoints(2, &policy(10), |_| {
            *calls.borrow_mut() += 1;
            async { Err(Failed::fatal("breaker open")) }
        })
        .await;

        assert_eq!(result, Err("breaker open"));
        assert_eq!(*calls.borrow(), 2);
    }
}
