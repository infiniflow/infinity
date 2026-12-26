// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use common::{Error, Result};
use tokio::sync::Notify;
use txn::CommitCancellation;

#[derive(Clone, Default)]
pub struct Cancellation {
    commit: CommitCancellation,
    signal: Arc<Notify>,
}

impl Cancellation {
    pub fn cancel(&self) {
        if self.commit.cancel() {
            self.signal.notify_waiters();
        }
    }

    fn is_cancelled(&self) -> bool {
        self.commit.is_cancelled()
    }

    pub(super) async fn cancelled(&self) {
        let signal = self.signal.notified();
        if !self.is_cancelled() {
            signal.await;
        }
    }
}

tokio::task_local! {
    static PG_CANCELLATION: Cancellation;
}

pub async fn with_cancellation<F: std::future::Future>(
    cancellation: Cancellation,
    future: F,
) -> F::Output {
    PG_CANCELLATION.scope(cancellation, future).await
}

pub(crate) fn current() -> Option<Cancellation> {
    PG_CANCELLATION.try_with(Clone::clone).ok()
}

pub(crate) fn sync_scope<T>(cancellation: Option<Cancellation>, action: impl FnOnce() -> T) -> T {
    if let Some(cancellation) = cancellation {
        PG_CANCELLATION.sync_scope(cancellation, action)
    } else {
        action()
    }
}

pub(super) fn commit_cancellation() -> Option<CommitCancellation> {
    PG_CANCELLATION.try_with(|token| token.commit.clone()).ok()
}

pub(crate) fn is_cancelled() -> bool {
    PG_CANCELLATION
        .try_with(Cancellation::is_cancelled)
        .unwrap_or(false)
}

pub fn check() -> Result<()> {
    if is_cancelled() {
        return Err(Error::Cancelled);
    }
    Ok(())
}

#[cfg(test)]
#[path = "cancellation_tests_ut.rs"]
mod tests;
