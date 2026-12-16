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

use crate::config::{EndpointSet, LoadBalance};

/// Return indices in configuration order so the HTTP client can reuse parsed URLs.
/// A slice of u32 weights sums to less than 2^96 even on a 64-bit target,
/// leaving headroom for signed smooth round-robin counters.
pub(crate) struct LoadBalanceSelector {
    endpoints: EndpointSet,
    strategy: LoadBalance,
    total_weight: i128,
    counters: Mutex<Vec<i128>>,
}

impl LoadBalanceSelector {
    pub(crate) fn new(endpoints: EndpointSet, strategy: LoadBalance) -> Self {
        let nodes = endpoints.endpoints();
        let total_weight = nodes.iter().map(|node| i128::from(node.weight())).sum();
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

    pub(crate) fn select(&self) -> usize {
        let nodes = self.endpoints.endpoints();
        match self.strategy {
            LoadBalance::Random => rand::random_range(0..nodes.len()),
            LoadBalance::WeightedRandom => {
                self.select_weighted(rand::random_range(0..self.total_weight))
            }
            LoadBalance::WeightedRoundRobin => {
                let mut counters = self.counters.lock().expect("counter lock poisoned");
                let mut best = 0;
                for (index, node) in nodes.iter().enumerate() {
                    counters[index] += i128::from(node.weight());
                    if counters[index] > counters[best] {
                        best = index;
                    }
                }
                counters[best] -= self.total_weight;
                best
            }
        }
    }

    // One ticket per unit of weight, without expanding the endpoint list.
    fn select_weighted(&self, mut ticket: i128) -> usize {
        for (index, endpoint) in self.endpoints.endpoints().iter().enumerate() {
            ticket -= i128::from(endpoint.weight());
            if ticket < 0 {
                return index;
            }
        }
        unreachable!("ticket must be in 0..total_weight")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Endpoint;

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
            assert!(sel.select() < nodes.endpoints().len());
        }
    }

    #[test]
    fn weight_round_robin_distributes_proportionally() {
        let sel = LoadBalanceSelector::new(nodes(5), LoadBalance::WeightedRoundRobin);
        assert_eq!((0..60).filter(|_| sel.select() == 0).count(), 50);
    }

    #[test]
    fn weight_random_distributes_proportionally() {
        let sel = LoadBalanceSelector::new(nodes(9), LoadBalance::WeightedRandom);
        let first = (0..10).filter(|ticket| sel.select_weighted(*ticket) == 0);
        assert_eq!(first.count(), 9);
    }

    #[test]
    fn full_width_weights_preserve_ticket_boundaries_and_round_robin_order() {
        let nodes = EndpointSet::new(["a", "b"].map(|host| {
            Endpoint::new(host, 1)
                .unwrap()
                .with_weight(u32::MAX)
                .unwrap()
        }))
        .unwrap();
        let random = LoadBalanceSelector::new(nodes.clone(), LoadBalance::WeightedRandom);
        let weight = i128::from(u32::MAX);
        assert_eq!(random.total_weight, 2 * weight);
        assert_eq!(random.select_weighted(weight - 1), 0);
        assert_eq!(random.select_weighted(weight), 1);
        assert_eq!(random.select_weighted(2 * weight - 1), 1);
        assert!(random.select() < 2);

        let smooth = LoadBalanceSelector::new(nodes, LoadBalance::WeightedRoundRobin);
        assert_eq!(std::array::from_fn(|_| smooth.select()), [0, 1, 0, 1]);
    }
}
