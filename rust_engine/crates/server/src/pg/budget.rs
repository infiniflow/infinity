// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use super::session::QueryError;

const PORTAL_BYTES: usize = 16 * 1024 * 1024;
const CONNECTION_BYTES: usize = 32 * 1024 * 1024;
const INSTANCE_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone, Default)]
pub(super) struct InstanceBudget(Arc<AtomicUsize>);

pub(super) struct ResidentBudget {
    instance: InstanceBudget,
    used: Arc<AtomicUsize>,
}

impl InstanceBudget {
    pub fn connection(&self) -> ResidentBudget {
        ResidentBudget {
            instance: self.clone(),
            used: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[cfg(test)]
    pub fn used(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

impl ResidentBudget {
    pub fn hold(&self, bytes: usize) -> Result<Charge, QueryError> {
        if bytes > PORTAL_BYTES || !reserve(&self.used, bytes, CONNECTION_BYTES) {
            return Err(limit_error());
        }
        if !reserve(&self.instance.0, bytes, INSTANCE_BYTES) {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
            return Err(limit_error());
        }
        Ok(Charge {
            bytes,
            instance: self.instance.clone(),
            connection: self.used.clone(),
        })
    }
}

fn reserve(counter: &AtomicUsize, bytes: usize, limit: usize) -> bool {
    counter
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(bytes).filter(|&next| next <= limit)
        })
        .is_ok()
}

fn limit_error() -> QueryError {
    QueryError::new("54000", "PostgreSQL resident result budget exceeded")
}

pub(super) struct Charge {
    bytes: usize,
    instance: InstanceBudget,
    connection: Arc<AtomicUsize>,
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.instance.0.fetch_sub(self.bytes, Ordering::Relaxed);
        self.connection.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charges_enforce_all_three_limits_until_released() {
        let instance = InstanceBudget::default();
        let first = instance.connection();
        assert_eq!(first.hold(PORTAL_BYTES + 1).err().unwrap().code, "54000");
        let pinned = first.hold(PORTAL_BYTES).unwrap();
        let second = first.hold(PORTAL_BYTES).unwrap();
        assert!(first.hold(1).is_err());
        drop(second);
        assert!(first.hold(1).is_ok());
        let charges: Vec<_> = (0..7)
            .map(|_| instance.connection().hold(PORTAL_BYTES).unwrap())
            .collect();
        let next = instance.connection();
        assert!(next.hold(1).is_err());
        drop(charges);
        drop(pinned);
        assert!(next.hold(PORTAL_BYTES).is_ok());
    }
}
