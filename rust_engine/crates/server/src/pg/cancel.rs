// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
};

use executor::pg_compat::{with_cancellation, Cancellation};

#[derive(Clone, Default)]
pub(super) struct Requests(Arc<Mutex<RequestState>>);

#[derive(Default)]
struct RequestState {
    active: Option<Active>,
    disconnected: bool,
}

struct Active {
    cancellation: Cancellation,
    stop_on_disconnect: bool,
}

struct RequestGuard(Requests);

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().active = None;
    }
}

impl Requests {
    pub(super) async fn run<F: Future>(&self, stop_on_disconnect: bool, request: F) -> F::Output {
        let cancellation = Cancellation::default();
        {
            let mut state = self.0.lock().unwrap();
            if state.disconnected && stop_on_disconnect {
                cancellation.cancel();
            }
            state.active = Some(Active {
                cancellation: cancellation.clone(),
                stop_on_disconnect,
            });
        }
        let _active = RequestGuard(self.clone());
        with_cancellation(cancellation, request).await
    }

    fn cancel(&self) {
        if let Some(active) = &self.0.lock().unwrap().active {
            active.cancellation.cancel();
        }
    }

    /// Simple Query can determine its disconnect policy only after parsing.
    pub(super) fn mark_read_only(&self) {
        let mut state = self.0.lock().unwrap();
        let disconnected = state.disconnected;
        if let Some(active) = &mut state.active {
            active.stop_on_disconnect = true;
            if disconnected {
                active.cancellation.cancel();
            }
        }
    }

    pub(super) fn disconnect(&self) {
        let mut state = self.0.lock().unwrap();
        state.disconnected = true;
        if let Some(active) = &state.active {
            if active.stop_on_disconnect {
                active.cancellation.cancel();
            }
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Backends(Arc<Mutex<HashMap<i32, Backend>>>);

struct Backend {
    secret: i32,
    requests: Requests,
}

pub(super) struct Registration {
    backends: Backends,
    pid: i32,
    pub(super) secret: i32,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.backends.0.lock().unwrap().remove(&self.pid);
    }
}

impl Backends {
    pub(super) fn register(
        &self,
        pid: i32,
        requests: Requests,
    ) -> Result<Registration, getrandom::Error> {
        let secret = loop {
            let mut bytes = [0; 4];
            getrandom::fill(&mut bytes)?;
            let key = i32::from_ne_bytes(bytes);
            if key != 0 {
                break key;
            }
        };
        self.0
            .lock()
            .unwrap()
            .insert(pid, Backend { requests, secret });
        Ok(Registration {
            backends: self.clone(),
            pid,
            secret,
        })
    }

    pub(super) fn cancel(&self, pid: i32, secret: i32) {
        let requests = self
            .0
            .lock()
            .unwrap()
            .get(&pid)
            .filter(|backend| backend.secret == secret)
            .map(|backend| backend.requests.clone());
        if let Some(requests) = requests {
            requests.cancel();
        }
    }

    #[cfg(test)]
    pub(super) fn is_active(&self, pid: i32) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(&pid)
            .is_some_and(|backend| backend.requests.0.lock().unwrap().active.is_some())
    }
}
