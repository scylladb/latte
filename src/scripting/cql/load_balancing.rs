//! Replica choice by the number of requests in flight.
//!
//! The Java driver 4.x, which cassandra-stress uses, shuffles the replicas of a request and
//! sends it to the one of the first two that has fewer requests in flight
//! ('DefaultLoadBalancingPolicy' with 'slow-replica-avoidance'). A node with a slow shard
//! collects requests in flight, so it gets fewer new requests and the other nodes stay busy.
//! The Rust driver picks a random replica, so in a closed loop each node gets the same share
//! and the slowest shard sets the pace of the whole cluster.
//!
//! 'LeastInFlightPolicy' adds that choice on top of the driver's default policy.
//! It takes only the comparison of requests in flight from the Java driver, so the two differ:
//! - The Java driver keeps counting a request that timed out on the client, because the node
//!   likely still works on it. Here such a request is not counted anymore, so a node that
//!   causes timeouts looks less loaded than it is.
//! - The Java driver also moves replicas that it finds unhealthy, or that came up lately, to
//!   the end of the list. Here there is no such reordering.
//! - The Java driver compares the replicas only when there are 3 or more of them, which its
//!   reordering of unhealthy replicas needs. Here 2 replicas are enough.
//!
//! The driver exposes no count of requests in flight per node, and its policy callbacks miss
//! the requests that are cancelled, e.g. on a client-side timeout. So the count is kept here:
//! 'track_in_flight' wraps one driver call when this policy is in use, the policy stores the
//! counter of the node it sends the call to in the slot of that call, and the counter goes down
//! when the call moves to another node or ends in any way.

use rand::Rng;
use scylla::cluster::{ClusterState, NodeRef};
use scylla::errors::RequestAttemptError;
use scylla::policies::load_balancing::{FallbackPlan, LoadBalancingPolicy, RoutingInfo};
use scylla::routing::Shard;
use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use uuid::Uuid;

/// 2 replicas are enough to send a request to the less loaded one.
const MIN_REPLICAS: usize = 2;

tokio::task_local! {
    static PICKED_NODE: PickedNode;
}

/// The counter of the node that serves the current driver call, if the policy picked one.
#[derive(Default)]
struct PickedNode(Cell<Option<Arc<AtomicUsize>>>);

impl Drop for PickedNode {
    fn drop(&mut self) {
        if let Some(counter) = self.0.take() {
            counter.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Runs the driver call in 'fut'. With 'enabled' it counts as a request in flight on the node
/// that the policy picks for it, until the call completes, fails or gets cancelled.
/// Without 'enabled' the call runs as is, so the other policies pay nothing for the count.
pub async fn track_in_flight<F: Future>(enabled: bool, fut: F) -> F::Output {
    if enabled {
        PICKED_NODE.scope(PickedNode::default(), fut).await
    } else {
        fut.await
    }
}

/// Picks 2 random items out of 'items' in one pass and returns them with the number of items.
fn sample_two<T: Copy>(
    items: impl Iterator<Item = T>,
    rng: &mut impl Rng,
) -> (Option<T>, Option<T>, usize) {
    let mut chosen = [None, None];
    let mut seen = 0;
    for item in items {
        seen += 1;
        if seen <= 2 {
            chosen[seen - 1] = Some(item);
        } else {
            let slot = rng.random_range(0..seen);
            if slot < 2 {
                chosen[slot] = Some(item);
            }
        }
    }
    (chosen[0], chosen[1], seen)
}

/// Which node of a pair to take, with its counter if the node has one already.
enum CounterOf {
    First(Option<Arc<AtomicUsize>>),
    Second(Option<Arc<AtomicUsize>>),
}

/// Wraps a policy and sends a token-aware request to the less loaded of 2 random replicas.
/// Requests it cannot do that for go the way the wrapped policy picks.
#[derive(Debug)]
pub struct LeastInFlightPolicy {
    inner: Arc<dyn LoadBalancingPolicy>,
    datacenter: Option<String>,
    in_flight: RwLock<HashMap<Uuid, Arc<AtomicUsize>>>,
}

impl LeastInFlightPolicy {
    pub fn new(inner: Arc<dyn LoadBalancingPolicy>, datacenter: Option<String>) -> Self {
        Self {
            inner,
            datacenter,
            in_flight: RwLock::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    fn in_flight(&self, host_id: Uuid) -> usize {
        let counters = self.in_flight.read().unwrap();
        counters
            .get(&host_id)
            .map_or(0, |counter| counter.load(Ordering::Relaxed))
    }

    /// Returns the counter of the less loaded of 2 nodes. Takes the lock once for both nodes,
    /// since all worker threads share it and this runs for each request.
    fn less_loaded_of(&self, first: Uuid, second: Uuid, rng: &mut impl Rng) -> CounterOf {
        let counters = self.in_flight.read().unwrap();
        let (first, second) = (counters.get(&first), counters.get(&second));
        let load = |counter: Option<&Arc<AtomicUsize>>| {
            counter.map_or(0, |counter| counter.load(Ordering::Relaxed))
        };
        // 'sample_two' does not shuffle the pair, so a tie needs a coin flip to stay random.
        let take_first = match load(first).cmp(&load(second)) {
            std::cmp::Ordering::Less => true,
            std::cmp::Ordering::Greater => false,
            std::cmp::Ordering::Equal => rng.random_bool(0.5),
        };
        if take_first {
            CounterOf::First(first.cloned())
        } else {
            CounterOf::Second(second.cloned())
        }
    }

    fn counter(&self, host_id: Uuid) -> Arc<AtomicUsize> {
        if let Some(counter) = self.in_flight.read().unwrap().get(&host_id) {
            return counter.clone();
        }
        let mut counters = self.in_flight.write().unwrap();
        counters.entry(host_id).or_default().clone()
    }

    /// Counts the current driver call as a request in flight on the node it is sent to,
    /// and not on the node of its previous attempt anymore. Only within 'track_in_flight'.
    fn record_attempt(&self, host_id: Uuid) {
        self.record_attempt_on(host_id, None)
    }

    /// The same, with the counter of the node if the caller has it already.
    fn record_attempt_on(&self, host_id: Uuid, counter: Option<Arc<AtomicUsize>>) {
        let _ = PICKED_NODE.try_with(|picked| {
            let counter = counter.unwrap_or_else(|| self.counter(host_id));
            match picked.0.take() {
                Some(previous) if Arc::ptr_eq(&previous, &counter) => {}
                previous => {
                    counter.fetch_add(1, Ordering::Relaxed);
                    if let Some(previous) = previous {
                        previous.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
            picked.0.set(Some(counter));
        });
    }

    fn pick_less_loaded<'a>(
        &'a self,
        request: &'a RoutingInfo,
        cluster: &'a ClusterState,
    ) -> Option<(NodeRef<'a>, Shard, Option<Arc<AtomicUsize>>)> {
        // The driver sends an LWT request to the same replica each time to avoid Paxos
        // conflicts, so the choice for it stays with the wrapped policy.
        if request.should_route_as_lwt() {
            return None;
        }
        let token = request.token?;
        let table = request.table?;
        let strategy = &cluster.get_keyspace(table.ks_name())?.strategy;
        let replicas = cluster
            .replica_locator()
            .replicas_for_token(token, strategy, self.datacenter.as_deref(), table)
            .into_iter()
            .filter(|(node, _)| node.is_enabled() && node.is_connected());
        let mut rng = rand::rng();
        let (first, second, count) = sample_two(replicas, &mut rng);
        if count < MIN_REPLICAS {
            return None;
        }
        let (first, second) = (first?, second?);
        Some(
            match self.less_loaded_of(first.0.host_id, second.0.host_id, &mut rng) {
                CounterOf::First(counter) => (first.0, first.1, counter),
                CounterOf::Second(counter) => (second.0, second.1, counter),
            },
        )
    }
}

impl LoadBalancingPolicy for LeastInFlightPolicy {
    fn pick<'a>(
        &'a self,
        request: &'a RoutingInfo,
        cluster: &'a ClusterState,
    ) -> Option<(NodeRef<'a>, Option<Shard>)> {
        let (node, shard, counter) = match self.pick_less_loaded(request, cluster) {
            Some((node, shard, counter)) => (node, Some(shard), counter),
            None => {
                let (node, shard) = self.inner.pick(request, cluster)?;
                (node, shard, None)
            }
        };
        self.record_attempt_on(node.host_id, counter);
        Some((node, shard))
    }

    fn fallback<'a>(
        &'a self,
        request: &'a RoutingInfo,
        cluster: &'a ClusterState,
    ) -> FallbackPlan<'a> {
        // The driver takes the next node only when it moves the request to it.
        Box::new(
            self.inner
                .fallback(request, cluster)
                .inspect(|(node, _)| self.record_attempt(node.host_id)),
        )
    }

    fn on_request_success(&self, request: &RoutingInfo, latency: Duration, node: NodeRef<'_>) {
        self.inner.on_request_success(request, latency, node)
    }

    fn on_request_failure(
        &self,
        request: &RoutingInfo,
        latency: Duration,
        node: NodeRef<'_>,
        error: &RequestAttemptError,
    ) {
        self.inner.on_request_failure(request, latency, node, error)
    }

    fn name(&self) -> String {
        "LeastInFlightPolicy".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::SmallRng;
    use rand::SeedableRng;
    use scylla::policies::load_balancing::DefaultPolicy;

    fn policy() -> LeastInFlightPolicy {
        LeastInFlightPolicy::new(DefaultPolicy::builder().build(), None)
    }

    #[test]
    fn sample_two_returns_what_it_has_for_short_inputs() {
        let mut rng = SmallRng::seed_from_u64(1);
        assert_eq!(
            sample_two(std::iter::empty::<u8>(), &mut rng),
            (None, None, 0)
        );
        assert_eq!(sample_two([7].into_iter(), &mut rng), (Some(7), None, 1));
        assert_eq!(
            sample_two([7, 8].into_iter(), &mut rng),
            (Some(7), Some(8), 2)
        );
    }

    #[test]
    fn sample_two_picks_each_pair_of_three_equally_often() {
        let mut rng = SmallRng::seed_from_u64(1);
        let mut missing = [0u32; 3];
        let rounds = 30_000;
        for _ in 0..rounds {
            let (first, second, count) = sample_two(0..3usize, &mut rng);
            assert_eq!(count, 3);
            let (first, second) = (first.unwrap(), second.unwrap());
            assert_ne!(first, second);
            missing[3 - first - second] += 1;
        }
        for count in missing {
            let share = count as f64 / rounds as f64;
            assert!((share - 1.0 / 3.0).abs() < 0.02, "share: {share}");
        }
    }

    #[tokio::test]
    async fn less_loaded_node_of_a_pair_is_taken() {
        let policy = policy();
        let mut rng = SmallRng::seed_from_u64(1);
        let (busy, idle) = (Uuid::new_v4(), Uuid::new_v4());
        track_in_flight(true, async {
            policy.record_attempt(busy);
            for _ in 0..20 {
                // 'idle' has no counter yet, which counts as no requests in flight.
                assert!(matches!(
                    policy.less_loaded_of(busy, idle, &mut rng),
                    CounterOf::Second(None)
                ));
                assert!(matches!(
                    policy.less_loaded_of(idle, busy, &mut rng),
                    CounterOf::First(None)
                ));
            }
        })
        .await;
        let (mut first, mut second) = (0, 0);
        for _ in 0..200 {
            match policy.less_loaded_of(busy, idle, &mut rng) {
                CounterOf::First(Some(_)) => first += 1,
                CounterOf::Second(None) => second += 1,
                _ => panic!("unexpected counter"),
            }
        }
        assert!(first > 50 && second > 50, "tie: {first} vs {second}");
    }

    #[tokio::test]
    async fn pick_is_in_flight_until_the_call_completes() {
        let policy = policy();
        let host_id = Uuid::new_v4();
        track_in_flight(true, async {
            policy.record_attempt(host_id);
            assert_eq!(policy.in_flight(host_id), 1);
        })
        .await;
        assert_eq!(policy.in_flight(host_id), 0);
    }

    #[tokio::test]
    async fn call_is_counted_on_the_node_of_its_last_attempt() {
        let policy = policy();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        track_in_flight(true, async {
            policy.record_attempt(first);
            policy.record_attempt(first);
            assert_eq!(policy.in_flight(first), 1);
            policy.record_attempt(second);
            assert_eq!(policy.in_flight(first), 0);
            assert_eq!(policy.in_flight(second), 1);
        })
        .await;
        assert_eq!(policy.in_flight(second), 0);
    }

    #[tokio::test]
    async fn cancelled_call_is_not_in_flight_anymore() {
        let policy = policy();
        let host_id = Uuid::new_v4();
        let mut call = Box::pin(track_in_flight(true, async {
            policy.record_attempt(host_id);
            std::future::pending::<()>().await;
        }));
        assert!(futures::poll!(call.as_mut()).is_pending());
        assert_eq!(policy.in_flight(host_id), 1);
        drop(call);
        assert_eq!(policy.in_flight(host_id), 0);
    }

    #[tokio::test]
    async fn pick_in_a_call_with_tracking_disabled_is_not_counted() {
        let policy = policy();
        let host_id = Uuid::new_v4();
        track_in_flight(false, async {
            policy.record_attempt(host_id);
            assert_eq!(policy.in_flight(host_id), 0);
        })
        .await;
    }

    #[tokio::test]
    async fn pick_outside_of_a_tracked_call_is_not_counted() {
        let policy = policy();
        let host_id = Uuid::new_v4();
        policy.record_attempt(host_id);
        assert_eq!(policy.in_flight(host_id), 0);
    }
}
