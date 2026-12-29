use std::collections::{hash_map, HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `TransactionTracker` tracks the state of RPC transactions to detect retransmissions.
///
/// Uses an O(1) amortized FIFO expiration queue (`VecDeque`) instead of scanning the entire
/// `HashMap` via `retain()` on every RPC, preventing O(N^2) mutex contention under heavy
/// concurrent NFSv3 workloads.
pub struct TransactionTracker {
    retention_period: Duration,
    state: Mutex<TrackerState>,
}

struct TrackerState {
    transactions: HashMap<(u32, String), TransactionState>,
    completed_order: VecDeque<((u32, String), Instant)>,
}

impl TransactionTracker {
    pub fn new(retention_period: Duration) -> Self {
        Self {
            retention_period,
            state: Mutex::new(TrackerState {
                transactions: HashMap::new(),
                completed_order: VecDeque::new(),
            }),
        }
    }

    /// Checks if the transaction is a retransmission.
    /// If it's a new transaction, it is marked as `InProgress`.
    ///
    /// Returns `true` if the transaction is a retransmission, `false` otherwise.
    pub fn is_retransmission(&self, xid: u32, client_addr: &str) -> bool {
        let now = Instant::now();
        let key = (xid, client_addr.to_string());
        let mut st = self
            .state
            .lock()
            .expect("unable to unlock transactions mutex");
        evict_expired(&mut st, now, self.retention_period);
        if let hash_map::Entry::Vacant(e) = st.transactions.entry(key) {
            e.insert(TransactionState::InProgress);
            false
        } else {
            true
        }
    }

    /// Marks the transaction as processed.
    pub fn mark_processed(&self, xid: u32, client_addr: &str) {
        let completion_time = Instant::now();
        let key = (xid, client_addr.to_string());
        let mut st = self
            .state
            .lock()
            .expect("unable to unlock transactions mutex");
        if let Some(tx) = st.transactions.get_mut(&key) {
            *tx = TransactionState::Completed(completion_time);
            st.completed_order.push_back((key, completion_time));
        }
    }
}

fn evict_expired(st: &mut TrackerState, now: Instant, max_age: Duration) {
    while let Some((_, ts)) = st.completed_order.front() {
        if now.saturating_duration_since(*ts) < max_age {
            break;
        }
        let (key, queued_ts) = st.completed_order.pop_front().unwrap();
        if let Some(TransactionState::Completed(cur_ts)) = st.transactions.get(&key) {
            if *cur_ts == queued_ts {
                st.transactions.remove(&key);
            }
        }
    }
}

pub enum TransactionState {
    InProgress,
    Completed(Instant),
}
