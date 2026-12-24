/*
 * Licensed to the Apache Software Foundation (ASF) under one or more
 * contributor license agreements.  See the NOTICE file distributed with
 * this work for additional information regarding copyright ownership.
 * The ASF licenses this file to You under the Apache License, Version 2.0
 * (the "License"); you may not use this file except in compliance with
 * the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package org.apache.eventmesh.runtime.subscription;

import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.Function;

/**
 * Distribution modes for EventMesh's self-managed subscription model.
 *
 * <p>EventMesh owns the distribution logic (the MQ exposes no consumer-group semantics); see
 * {@code docs/architecture/redesign.md} §4.2.</p>
 */
public enum DistributionMode {

    /**
     * Each message is delivered to exactly one subscriber, picked round-robin.
     */
    LOAD_BALANCE,

    /**
     * Each message is delivered to every active subscriber.
     */
    BROADCAST,

    /**
     * Each message is delivered to the subscribers whose {@link CloudEventFilter} matches it.
     */
    MULTICAST;

    public static <Subscriber> List<Subscriber> selectMatched(List<Subscriber> matched,
        Function<Subscriber, DistributionMode> mode, Function<Subscriber, String> clientId,
        String partitionKey, AtomicInteger roundRobin) {
        List<Subscriber> workers = new ArrayList<>();
        for (Subscriber subscriber : matched) {
            if (mode.apply(subscriber) == LOAD_BALANCE) {
                workers.add(subscriber);
            }
        }
        if (workers.isEmpty()) {
            return matched;
        }
        workers.sort(Comparator.comparing(clientId));
        int index = partitionKey == null ? (roundRobin.getAndIncrement() & Integer.MAX_VALUE) % workers.size()
            : Math.floorMod(partitionKey.hashCode(), workers.size());
        List<Subscriber> selected = new ArrayList<>(matched.size() - workers.size() + 1);
        for (Subscriber subscriber : matched) {
            if (mode.apply(subscriber) != LOAD_BALANCE) {
                selected.add(subscriber);
            }
        }
        selected.add(workers.get(index));
        return selected;
    }
}
