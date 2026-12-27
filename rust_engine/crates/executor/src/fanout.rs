// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The engine's entry points into [`index::parallel`].
//!
//! The fan-out primitive builds no runtime of its own: it spawns on the
//! **calling thread's** runtime, which on every engine path is the one
//! [`crate::scheduler::scheduler`] owns. The `scheduler()` call in each entry
//! point below is therefore not decoration - it creates that runtime on the
//! first call, and `tokio::spawn` panics ("there is no reactor running") on a
//! thread with none entered.
//!
//! It does **not** make a runtime appear on a thread that has none: entering a
//! runtime is per-thread, so a bare `std::thread` that calls a fan-out without
//! building its own runtime panics. `Engine::execute_blocking` and the
//! blocking-pool bodies run on tokio's own threads, which carry the handle, so
//! they are fine; a caller outside the engine brings a runtime (or drives the
//! future through `block_on_runtime`).
//!
//! On a serving path the scheduler already exists, so this costs one atomic
//! load.

/// Runs the **async** body `f` over `items` with at most `workers` in flight.
///
/// The body's waits stay `.await`s; whatever it hands to the blocking pool it
/// does so itself, per leaf.
pub(crate) async fn for_each_async<T, F, Fut>(
    items: Vec<T>,
    workers: usize,
    f: F,
) -> common::Result<()>
where
    T: Send + 'static,
    F: Fn(T) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = common::Result<()>> + Send + 'static,
{
    // Creates the engine's runtime if this is the first engine call, so the
    // `tokio::spawn` inside the fan-out has a reactor on this thread. It does
    // not install one on a different thread - see the module note.
    let _ = crate::scheduler::scheduler();
    index::parallel::for_each_async(items, workers, f).await
}

/// [`for_each_async`] that collects the values, in input order.
pub(crate) async fn map_async<T, U, F, Fut>(
    items: Vec<T>,
    workers: usize,
    f: F,
) -> common::Result<Vec<U>>
where
    T: Send + 'static,
    U: Send + 'static,
    F: Fn(T) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = common::Result<U>> + Send + 'static,
{
    let _ = crate::scheduler::scheduler();
    index::parallel::map_async(items, workers, f).await
}

/// Whether the caller is a **runtime worker** (driving tasks), as opposed to a
/// blocking-pool thread or a plain thread.
///
/// A synchronous wait from a worker is what deadlocks: parking the worker
/// leaves the tasks it spawned without one to poll them, and if every worker
/// is parked the same way none is left. Callers that can also run inline (a
/// block decode) should skip the fan-out while this is true.
pub(crate) fn on_a_runtime_worker() -> bool {
    tokio::runtime::Handle::try_current()
        .map(|handle| {
            handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
                && tokio::task::try_id().is_some()
        })
        .unwrap_or(false)
}

/// The engine's parallel map for items whose body is **pure CPU**.
///
/// The body must not wait on anything - no lock, no I/O, no `block_on`. It runs
/// on the CPU-bound dispatch, which is why such a leaf can never be what fills
/// the blocking pool a parked scan needs a thread from.
pub(crate) async fn map_cpu_bound<T, U, F>(
    items: Vec<T>,
    workers: usize,
    f: F,
) -> common::Result<Vec<U>>
where
    T: Send + 'static,
    U: Send + 'static,
    F: Fn(T) -> common::Result<U> + Send + Sync + 'static,
{
    // See `for_each_async`: creates the runtime on the first engine call, so
    // the fan-out's `tokio::spawn` has a reactor on this thread.
    let _ = crate::scheduler::scheduler();
    index::parallel::map_cpu_bound(items, workers, f).await
}

#[cfg(test)]
#[path = "fanout_tests_ut.rs"]
mod tests;
