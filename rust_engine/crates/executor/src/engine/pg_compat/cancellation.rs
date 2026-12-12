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
    match cancellation {
        Some(cancellation) => PG_CANCELLATION.sync_scope(cancellation, action),
        None => action(),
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
mod tests {
    #[tokio::test]
    async fn cancellation_reaches_the_columnar_scan_on_the_blocking_pool() {
        use super::*;
        use crate::{engine::pg_compat::materialization::Materialization, Engine};

        let scratch =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.scratch/pg-compat");
        std::fs::create_dir_all(&scratch).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("scan-cancel-")
            .tempdir_in(scratch)
            .unwrap();
        let engine = Arc::new(
            Engine::open_async(dir.path(), Default::default())
                .await
                .unwrap(),
        );
        engine
            .execute("CREATE TABLE sample (id INT); INSERT INTO sample VALUES (1), (2); FLUSH DATA")
            .await
            .unwrap();
        let cancellation = Cancellation::default();
        let result = with_cancellation(cancellation.clone(), async {
            crate::scheduler()
                .spawn_blocking(move || {
                    cancellation.cancel();
                    engine.read_columns_batch_bounded(
                        "default_db.sample",
                        &[0],
                        None,
                        &mut Materialization::new(16 * 1024),
                        None,
                    )
                })
                .await
        })
        .await;
        assert!(matches!(result, Err(Error::Cancelled)));
    }
}
