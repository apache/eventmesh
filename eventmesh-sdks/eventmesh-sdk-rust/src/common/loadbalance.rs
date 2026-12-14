// Licensed to the Apache Software Foundation (ASF) under one
// or more contributor license agreements.  See the NOTICE file
// distributed with this work for additional information
// regarding copyright ownership.  The ASF licenses this file
// to you under the Apache License, Version 2.0 (the
// "License"); you may not use this file except in compliance
// with the License.  You may obtain a copy of the License at
//
//   http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing,
// software distributed under the License is distributed on an
// "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
// KIND, either express or implied.  See the License for the
// specific language governing permissions and limitations
// under the License.

//! Load-balancing across multiple EventMesh nodes, used by the HTTP transport.
//!
//! Ported from `org.apache.eventmesh.common.loadbalance`.

use std::sync::Mutex;

use rand::Rng;

use crate::config::{Endpoint, EndpointSet, LoadBalance};

/// EndpointSet guarantees a nonempty slice, nonzero weights and a bounded sum.
/// Share its immutable storage with the HTTP configuration. Only smooth
/// weighted round-robin selection needs mutable per-endpoint state.
pub(crate) struct LoadBalanceSelector {
    endpoints: EndpointSet,
    strategy: LoadBalance,
    total_weight: i64,
    counters: Mutex<Vec<i64>>,
}

impl LoadBalanceSelector {
    pub(crate) fn new(endpoints: EndpointSet, strategy: LoadBalance) -> Self {
        let nodes = endpoints.endpoints();
        let total_weight = nodes.iter().map(|node| i64::from(node.weight())).sum();
        let counters = if strategy == LoadBalance::WeightedRoundRobin {
            vec![0; nodes.len()]
        } else {
            Vec::new()
        };
        Self {
            endpoints,
            strategy,
            total_weight,
            counters: Mutex::new(counters),
        }
    }

    pub(crate) fn select(&self) -> &Endpoint {
        let nodes = self.endpoints.endpoints();
        match self.strategy {
            LoadBalance::Random => &nodes[rand::thread_rng().gen_range(0..nodes.len())],
            LoadBalance::WeightedRandom => {
                self.select_weighted(rand::thread_rng().gen_range(0..self.total_weight))
            }
            LoadBalance::WeightedRoundRobin => {
                let mut counters = self.counters.lock().expect("counter lock poisoned");
                let mut best = 0;
                for (index, node) in nodes.iter().enumerate() {
                    counters[index] += i64::from(node.weight());
                    if counters[index] > counters[best] {
                        best = index;
                    }
                }
                counters[best] -= self.total_weight;
                &nodes[best]
            }
        }
    }

    // One ticket per unit of weight, without expanding the endpoint list.
    fn select_weighted(&self, mut ticket: i64) -> &Endpoint {
        for endpoint in self.endpoints.endpoints() {
            ticket -= i64::from(endpoint.weight());
            if ticket < 0 {
                return endpoint;
            }
        }
        unreachable!("ticket must be in 0..total_weight")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes(first_weight: u32) -> EndpointSet {
        EndpointSet::new([
            Endpoint::new("a", 1)
                .unwrap()
                .with_weight(first_weight)
                .unwrap(),
            Endpoint::new("b", 2).unwrap(),
        ])
        .unwrap()
    }

    #[test]
    fn random_selects_within_set() {
        let nodes = nodes(1);
        let sel = LoadBalanceSelector::new(nodes.clone(), LoadBalance::Random);
        for _ in 0..20 {
            assert!(nodes.endpoints().contains(sel.select()));
        }
    }

    #[test]
    fn weight_round_robin_distributes_proportionally() {
        let sel = LoadBalanceSelector::new(nodes(5), LoadBalance::WeightedRoundRobin);
        assert_eq!((0..60).filter(|_| sel.select().host() == "a").count(), 50);
    }

    #[test]
    fn weight_random_distributes_proportionally() {
        let sel = LoadBalanceSelector::new(nodes(9), LoadBalance::WeightedRandom);
        let first = (0..10).filter(|ticket| sel.select_weighted(*ticket).host() == "a");
        assert_eq!(first.count(), 9);
    }

    #[test]
    fn weight_random_handles_large_weight_without_oom() {
        let sel = LoadBalanceSelector::new(nodes(i32::MAX as u32 - 1), LoadBalance::WeightedRandom);
        assert_eq!(sel.select_weighted(i64::from(i32::MAX) - 1).host(), "b");
        sel.select();
    }
}
