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

//! 面向多 EventMesh 节点的负载均衡器（供 HTTP 传输层使用）。
//!
//! 移植自 Java 端的 `org.apache.eventmesh.common.loadbalance`。

use std::sync::Mutex;

use crate::config::{EndpointSet, LoadBalance};

/// 按配置顺序返回选中节点的下标，方便 HTTP 客户端直接复用已解析好的 URL 列表。
/// 即便在 64 位平台上，一组 `u32` 权重之和也远小于 `2^96`，用 `i128` 可以给
/// 平滑加权轮询的有符号计数器留出充裕的防溢出空间。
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

    // 每单位权重对应一张“票”，无需展开节点列表即可按权重抽样。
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
mod tests;
