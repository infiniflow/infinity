// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::{Arc, Mutex};

use common::{Error, Result};
use expression::Value;

pub(crate) const EXECUTION_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const CATALOG_BYTES: usize = 4 * 1024 * 1024;
pub(crate) type RequestMemory = Arc<Mutex<Materialization>>;

tokio::task_local! {
    static PG_REQUEST_MEMORY: RequestMemory;
}

pub(crate) fn current() -> Option<RequestMemory> {
    PG_REQUEST_MEMORY.try_with(Arc::clone).ok()
}

pub(crate) fn active() -> bool {
    PG_REQUEST_MEMORY.try_with(|_| ()).is_ok()
}

pub(crate) fn check_active() -> Result<()> {
    PG_REQUEST_MEMORY
        .try_with(|limit| limit.lock().unwrap().check())
        .unwrap_or_else(|_| super::cancellation::check())
}

pub(crate) async fn scope<F: std::future::Future>(limit: RequestMemory, request: F) -> F::Output {
    PG_REQUEST_MEMORY.scope(limit, request).await
}

pub(crate) fn sync_scope<T>(limit: Option<RequestMemory>, action: impl FnOnce() -> T) -> T {
    match limit {
        Some(limit) => PG_REQUEST_MEMORY.sync_scope(limit, action),
        None => action(),
    }
}

/// Reserves room for a result or a copy while using the normal executor. Native
/// SDK calls have no PG scope and continue to use their own memory management.
pub(crate) fn reserve(bytes: usize) -> Result<()> {
    if let Ok(result) = PG_REQUEST_MEMORY.try_with(|limit| limit.lock().unwrap().charge(bytes)) {
        result.ok_or_else(limit_error)?;
    }
    Ok(())
}

pub(crate) fn reserve_elements<T>(len: usize) -> Result<()> {
    // Include capacity growth for buffers that append while scanning.
    reserve(len.saturating_mul(size_of::<T>()).saturating_mul(2))
}

/// Render text into the request budget as the formatter expands it. A single
/// source literal can occupy several times its input length in plan output.
pub(crate) fn format_output(args: std::fmt::Arguments<'_>) -> Result<String> {
    use std::fmt::{self, Write};

    if !active() {
        return Ok(args.to_string());
    }

    struct Output(String);

    impl Write for Output {
        fn write_str(&mut self, part: &str) -> fmt::Result {
            let required = self.0.len().saturating_add(part.len());
            let capacity = self.0.capacity();
            if required > capacity {
                let grown = required.max(capacity.saturating_mul(2)).max(8);
                reserve(grown).map_err(|_| fmt::Error)?;
                self.0.reserve_exact(grown - self.0.len());
            }
            self.0.push_str(part);
            Ok(())
        }
    }

    let mut output = Output(String::new());
    if output.write_fmt(args).is_err() {
        check_active()?;
        return Err(Error::Invalid("cannot format query output".into()));
    }
    Ok(output.0)
}

pub(crate) fn reserve_row(row: &[Value]) -> Result<()> {
    reserve_values(row)
}

pub(crate) fn reserve_values<'a>(values: impl IntoIterator<Item = &'a Value>) -> Result<()> {
    if !active() {
        return Ok(());
    }
    let bytes = values
        .into_iter()
        .fold(size_of::<Vec<Value>>(), |size, value| {
            size.saturating_add(size_of::<Value>())
                .saturating_add(match value {
                    Value::Str(text) => text.len(),
                    Value::Embedding { bytes, .. } => bytes.len(),
                    _ => 0,
                })
        });
    reserve(bytes.saturating_mul(2))
}

/// Cumulative admission for one PG query's materialization. Callers charge
/// before growing buffers and before duplicating them for a transform.
pub(crate) struct Materialization {
    remaining: usize,
    exhausted: bool,
}

impl Materialization {
    pub(crate) fn new(bytes: usize) -> Self {
        Self {
            remaining: bytes,
            exhausted: false,
        }
    }

    pub(crate) fn charge(&mut self, bytes: usize) -> Option<()> {
        if self.exhausted || super::cancellation::is_cancelled() {
            self.exhausted = true;
            return None;
        }
        match self.remaining.checked_sub(bytes) {
            Some(remaining) => {
                self.remaining = remaining;
                Some(())
            }
            None => {
                self.exhausted = true;
                None
            }
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        super::cancellation::check()?;
        if self.exhausted {
            Err(limit_error())
        } else {
            Ok(())
        }
    }

    /// Reserves an optional optimization without failing a request when its
    /// allocation would consume more than the remaining budget.
    pub(crate) fn try_charge_optional(&mut self, bytes: usize) -> Result<bool> {
        self.check()?;
        let Some(remaining) = self.remaining.checked_sub(bytes) else {
            return Ok(false);
        };
        self.remaining = remaining;
        Ok(true)
    }
}

pub(crate) fn limit_error() -> Error {
    if super::cancellation::is_cancelled() {
        Error::Cancelled
    } else {
        Error::ResourceLimit("PostgreSQL materialization budget exceeded".into())
    }
}
