use std::collections::{hash_map, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `TransactionTracker` tracks the state of RPC transactions to detect retransmissions.
///
/// Uses an O(1) amortized FIFO expiration queue (`VecDeque`) and interned client-address
/// `Arc<str>` keys to avoid O(N^2) mutex stalls and per-RPC `String` heap churn under
/// heavy concurrent localhost NFSv3 workloads.
pub struct TransactionTracker {
    retention_period: Duration,
    state: Mutex<TrackerState>,
}

struct TrackerState {
    clients: HashMap<String, Arc<str>>,
    transactions: HashMap<(u32, Arc<str>), TransactionState>,
    completed_order: VecDeque<((u32, Arc<str>), Instant)>,
}

impl TrackerState {
    fn intern_client(&mut self, client_addr: &str) -> Arc<str> {
        if let Some(existing) = self.clients.get(client_addr) {
            return Arc::clone(existing);
        }
        // Bound client map in case ephemeral client ports churn over long uptimes
        if self.clients.len() > 256 {
            self.clients.clear();
        }
        let arc: Arc<str> = Arc::from(client_addr);
        self.clients.insert(client_addr.to_string(), Arc::clone(&arc));
        arc
    }
}

impl TransactionTracker {
    pub fn new(retention_period: Duration) -> Self {
        Self {
            retention_period,
            state: Mutex::new(TrackerState {
                clients: HashMap::new(),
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
        let mut st = self
            .state
            .lock()
            .expect("unable to unlock transactions mutex");
        evict_expired(&mut st, now, self.retention_period);
        let client = st.intern_client(client_addr);
        let key = (xid, client);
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
        let mut st = self
            .state
            .lock()
            .expect("unable to unlock transactions mutex");
        let client = st.intern_client(client_addr);
        let key = (xid, client);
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
