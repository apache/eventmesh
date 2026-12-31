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
