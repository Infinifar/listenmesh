//! Monotonic-time budgets for admission and reliable control traffic.

use std::collections::{BTreeMap, BTreeSet};

use lmp_core::time::HostTime;

const MAX_ADMISSION_KEYS: usize = 4_096;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Limit {
    interval_ns: u64,
    burst: u64,
}

pub(crate) const SOURCE_ADMISSION: Limit = Limit {
    interval_ns: 125_000_000,
    burst: 32,
};
/// Existing members sharing a source can all restore a default room at once.
pub(crate) const SOURCE_RESUME: Limit = Limit {
    interval_ns: 31_250_000,
    burst: 200,
};
pub(crate) const IDENTITY_ADMISSION: Limit = Limit {
    interval_ns: 1_000_000_000,
    burst: 4,
};
pub(crate) const CONTROL_TRAFFIC: Limit = Limit {
    interval_ns: 62_500_000,
    burst: 32,
};
pub(crate) const PROBE_TRAFFIC: Limit = Limit {
    interval_ns: 100_000_000,
    burst: 2,
};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Budget {
    replenished_at: HostTime,
}

impl Budget {
    pub(crate) fn wait_ns(self, limit: Limit, now: HostTime) -> u64 {
        let available_at = self
            .replenished_at
            .0
            .saturating_sub((limit.burst - 1) * limit.interval_ns);
        available_at.saturating_sub(now.0)
    }

    pub(crate) fn take(&mut self, limit: Limit, now: HostTime) -> bool {
        let next = self
            .replenished_at
            .max(now)
            .0
            .saturating_add(limit.interval_ns);
        if next.saturating_sub(now.0) > limit.burst * limit.interval_ns {
            return false;
        }
        self.replenished_at = HostTime(next);
        true
    }
}

/// A bounded table keeps a debt until it is fully replenished. A full table
/// refuses new keys without evicting the debt of any existing key.
#[derive(Debug)]
pub(crate) struct AdmissionLimits<K> {
    limit: Limit,
    budgets: BTreeMap<K, Budget>,
    expiry: BTreeSet<(HostTime, K)>,
}

impl<K: Copy + Ord> AdmissionLimits<K> {
    pub(crate) fn new(limit: Limit) -> Self {
        Self {
            limit,
            budgets: BTreeMap::new(),
            expiry: BTreeSet::new(),
        }
    }

    pub(crate) fn take(&mut self, key: K, now: HostTime) -> bool {
        while let Some(&(deadline, key)) = self.expiry.first().filter(|(at, _)| *at <= now) {
            self.expiry.remove(&(deadline, key));
            self.budgets.remove(&key);
        }
        let mut budget = self.budgets.get(&key).copied().unwrap_or_default();
        if self.budgets.len() >= MAX_ADMISSION_KEYS && !self.budgets.contains_key(&key) {
            return false;
        }
        if !budget.take(self.limit, now) {
            return false;
        }
        if let Some(previous) = self.budgets.insert(key, budget) {
            self.expiry.remove(&(previous.replenished_at, key));
        }
        self.expiry.insert((budget.replenished_at, key));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn source_admission_debt_is_per_address_and_refills_one_slot_at_a_time() {
        let mut limits = AdmissionLimits::new(SOURCE_ADMISSION);
        let a = Ipv4Addr::new(192, 0, 2, 1);
        let b = Ipv4Addr::new(192, 0, 2, 2);
        for _ in 0..SOURCE_ADMISSION.burst {
            assert!(limits.take(a, HostTime(0)));
        }
        assert!(!limits.take(a, HostTime(0)));
        assert!(limits.take(b, HostTime(0)));
        let next = HostTime(SOURCE_ADMISSION.interval_ns);
        assert!(limits.take(a, next));
        assert!(!limits.take(a, next));
    }

    #[test]
    fn capacity_pressure_preserves_active_budgets_and_releases_expired_keys() {
        let mut limits = AdmissionLimits::new(IDENTITY_ADMISSION);
        for key in 0..MAX_ADMISSION_KEYS {
            assert!(limits.take(key, HostTime(0)));
        }
        assert!(!limits.take(MAX_ADMISSION_KEYS, HostTime(0)));
        assert!(limits.take(0, HostTime(0)));
        assert!(limits.take(MAX_ADMISSION_KEYS, HostTime(IDENTITY_ADMISSION.interval_ns)));
        assert_eq!(limits.budgets.len(), 2);
        assert_eq!(limits.expiry.len(), 2);
    }
}
