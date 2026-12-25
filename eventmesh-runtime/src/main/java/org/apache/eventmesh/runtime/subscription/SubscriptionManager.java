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

import org.apache.eventmesh.api.storage.MeshStoragePlugin;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.UUID;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.Consumer;
import java.util.function.LongSupplier;

import lombok.extern.slf4j.Slf4j;

/**
 * EventMesh's self-managed subscription dispatcher — the heart of the uni architecture.
 *
 * <p>Unlike the legacy model (which delegates distribution to a MQ consumer group), this component
 * pulls CloudEvents from {@link MeshStoragePlugin#poll} and decides — per event, per the
 * subscription rules — which subscribers receive it (§4). Distribution modes:
 * {@link DistributionMode#LOAD_BALANCE} (one subscriber — hash-of-partitionkey when present,
 * round-robin otherwise, §13.3.3),
 * {@link DistributionMode#BROADCAST} (all subscribers),
 * {@link DistributionMode#MULTICAST} (filter-matched subscribers).</p>
 *
 * <p>Phase 2 scope: single-instance dispatch logic, push→pull wiring against the storage plugin,
 * and heartbeat-based subscriber liveness. Multi-instance coordination (partition assignment,
 * cross-instance forwarding, cluster-wide subscription view) is Phase 2.5; offset persistence is
 * Phase 5.5. Those phases layer on top of this class without changing its dispatch contract.</p>
 */
@Slf4j
public class SubscriptionManager {

    /** Default subscriber idle timeout before a subscription is pruned (90s). */
    public static final long DEFAULT_MAX_IDLE_MS = 90_000L;

    private final ConcurrentHashMap<String, Set<Subscription>> topicSubscriptions = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, Subscription> subscriptionsById = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, Runnable> removalHooks = new ConcurrentHashMap<>();
    private final AtomicInteger roundRobinCounter = new AtomicInteger(0);

    private final long maxIdleMs;
    private final LongSupplier clock;

    public SubscriptionManager() {
        this(DEFAULT_MAX_IDLE_MS, System::currentTimeMillis);
    }

    /**
     * @param maxIdleMs subscriber idle timeout for liveness pruning
     * @param clock     monotonic-ish time source (injectable for tests)
     */
    public SubscriptionManager(long maxIdleMs, LongSupplier clock) {
        this.maxIdleMs = maxIdleMs;
        this.clock = clock;
    }

    public String subscribe(String topic, String clientId, DistributionMode mode,
        CloudEventFilter filter, Consumer<org.apache.eventmesh.common.wire.EventMeshFrame> handler) {
        return subscribe(topic, clientId, mode, filter, handler, null);
    }

    /**
     * Register a subscription.
     *
     * <p>#5699: a client has at most one subscription per topic. Re-subscribing with the same mode
     * is idempotent — the existing subscription id is returned and its heartbeat, filter, handler
     * and removal hook are refreshed. A mode change retires the old subscription and registers a
     * new one under a new id; the old removal hook is not run, because the caller owns the
     * replacement and may reuse the same quota slot for it.</p>
     *
     * @return the subscription id (the existing one on an idempotent re-subscribe)
     */
    public synchronized String subscribe(String topic, String clientId, DistributionMode mode,
        CloudEventFilter filter, Consumer<org.apache.eventmesh.common.wire.EventMeshFrame> handler, Runnable onRemove) {
        Set<Subscription> subs = topicSubscriptions.computeIfAbsent(topic, k -> ConcurrentHashMap.newKeySet());
        long now = clock.getAsLong();
        for (Subscription existing : subs) {
            if (!clientId.equals(existing.getClientId())) {
                continue;
            }
            if (existing.getMode() == mode) {
                existing.update(filter, handler, now);
                if (onRemove != null) {
                    removalHooks.put(existing.getSubscriptionId(), onRemove);
                }
                return existing.getSubscriptionId();
            }
            subscriptionsById.remove(existing.getSubscriptionId());
            subs.remove(existing);
            removalHooks.remove(existing.getSubscriptionId());
        }
        String subId = UUID.randomUUID().toString();
        Subscription sub = new Subscription(subId, clientId, topic, mode, filter, handler, now);
        if (onRemove != null) {
            removalHooks.put(subId, onRemove);
        }
        subscriptionsById.put(subId, sub);
        subs.add(sub);
        return subId;
    }

    /**
     * Remove a subscription by id.
     *
     * @return true if a subscription was removed
     */
    public boolean unsubscribe(String subscriptionId) {
        Subscription sub = subscriptionsById.remove(subscriptionId);
        if (sub == null) {
            return false;
        }
        Set<Subscription> subs = topicSubscriptions.get(sub.getTopic());
        if (subs != null) {
            subs.remove(sub);
        }
        Runnable onRemove = removalHooks.remove(subscriptionId);
        if (onRemove != null) {
            onRemove.run();
        }
        return true;
    }

    /**
     * Remove a client's subscription(s) to one topic (any mode). Used by the HTTP
     * {@code /events/unsubscribe} endpoint so a client can unsubscribe from a specific topic
     * without dropping its other subscriptions. Every subscription that client holds on the topic
     * is removed (#5699).
     *
     * @return true if at least one subscription was removed
     */
    public boolean unsubscribe(String topic, String clientId) {
        Set<Subscription> subs = topicSubscriptions.get(topic);
        if (subs == null) {
            return false;
        }
        List<Subscription> matches = new ArrayList<>();
        for (Subscription s : subs) {
            if (clientId.equals(s.getClientId())) {
                matches.add(s);
            }
        }
        boolean removed = false;
        for (Subscription s : matches) {
            removed |= unsubscribe(s.getSubscriptionId());
        }
        return removed;
    }

    /**
     *  @return all topics a client is subscribed to (for cluster-wide unsubscribeByClient propagation). 
     */
    public Set<String> topicsForClient(String clientId) {
        Set<String> topics = new java.util.HashSet<>();
        for (Map.Entry<String, Set<Subscription>> entry : topicSubscriptions.entrySet()) {
            for (Subscription s : entry.getValue()) {
                if (clientId.equals(s.getClientId())) {
                    topics.add(entry.getKey());
                    break;
                }
            }
        }
        return topics;
    }

    /**
     * Look up a subscription by id without removing it (used by the ingress to propagate a cluster
     * unsubscribe, which needs the topic + clientId).
     */
    public Subscription getSubscription(String subscriptionId) {
        return subscriptionsById.get(subscriptionId);
    }

    /**
     * Refresh a subscription's heartbeat so it is not pruned as idle.
     */
    public boolean heartbeat(String subscriptionId) {
        Subscription sub = subscriptionsById.get(subscriptionId);
        if (sub == null) {
            return false;
        }
        sub.refreshHeartbeat(clock.getAsLong());
        return true;
    }

    /** Refresh every subscription owned by a client after transport activity. */
    public int heartbeatClient(String clientId) {
        if (clientId == null) {
            return 0;
        }
        long now = clock.getAsLong();
        int refreshed = 0;
        for (Subscription subscription : subscriptionsById.values()) {
            if (clientId.equals(subscription.getClientId())) {
                subscription.refreshHeartbeat(now);
                refreshed++;
            }
        }
        return refreshed;
    }

    /**
     * Pull a batch from the storage plugin and dispatch each event to the matching subscribers.
     *
     * @return the number of events pulled (and considered for dispatch)
     */
    public int pollAndDispatch(String topic, MeshStoragePlugin storage, int maxEvents, long timeoutMs) {
        // Pull EventMeshFrames (internal wire) and dispatch each as a Frame.
        List<org.apache.eventmesh.common.wire.EventMeshFrame> frames = storage.poll(topic, -1, -1, maxEvents, timeoutMs);
        if (frames == null || frames.isEmpty()) {
            return 0;
        }
        int n = 0;
        for (org.apache.eventmesh.common.wire.EventMeshFrame f : frames) {
            try {
                dispatch(topic, f);
                n++;
            } catch (Exception e) {
                log.warn("dispatch error on topic {} for frame {}: {}", topic, f.attributes().get("id"), e.toString());
            }
        }
        return n;
    }

    /**
     * Select the subscribers that should receive {@code event} on {@code topic}, applying the
     * distribution mode and pruning expired subscriptions. Exposed so an external reliability layer
     * ({@code ReliableDispatcher}) can own delivery/ACK while this class owns routing.
     */
    public List<Subscription> targetsFor(String topic, org.apache.eventmesh.common.wire.EventMeshFrame event) {
        return selectTargets(topic, event);
    }

    /**
     * Remove every subscription belonging to {@code clientId} (admin client-eviction, §13.5.4).
     *
     * @return the number of subscriptions removed
     */
    public int unsubscribeByClient(String clientId) {
        int removed = 0;
        for (Set<Subscription> subs : topicSubscriptions.values()) {
            for (Subscription s : subs) {
                if (s.getClientId().equals(clientId) && unsubscribe(s.getSubscriptionId())) {
                    removed++;
                }
            }
        }
        return removed;
    }

    /**
     * Topics that currently have at least one subscription — the set the runtime pull-loop polls.
     */
    public Set<String> activeTopics() {
        return topicSubscriptions.entrySet().stream()
            .filter(e -> !e.getValue().isEmpty())
            .map(Map.Entry::getKey)
            .collect(java.util.stream.Collectors.toSet());
    }

    /**
     * Snapshot of active (non-expired) subscriptions for a topic. Mainly for inspection/tests.
     */
    public List<Subscription> activeSubscriptions(String topic) {
        Set<Subscription> subs = topicSubscriptions.get(topic);
        if (subs == null || subs.isEmpty()) {
            return Collections.emptyList();
        }
        long now = clock.getAsLong();
        List<Subscription> active = new ArrayList<>(subs.size());
        for (Subscription s : subs) {
            if (!s.isExpired(now, maxIdleMs)) {
                active.add(s);
            }
        }
        return active;
    }

    private void dispatch(String topic, org.apache.eventmesh.common.wire.EventMeshFrame event) {
        List<Subscription> targets = selectTargets(topic, event);
        if (targets.isEmpty()) {
            return;
        }
        for (Subscription target : targets) {
            deliver(target, event);
        }
    }

    private List<Subscription> selectTargets(String topic, org.apache.eventmesh.common.wire.EventMeshFrame event) {
        Set<Subscription> subs = topicSubscriptions.get(topic);
        if (subs == null || subs.isEmpty()) {
            return Collections.emptyList();
        }
        long now = clock.getAsLong();

        // Build the live list, pruning expired subscriptions lazily.
        List<Subscription> active = new ArrayList<>(subs.size());
        List<Subscription> expired = null;
        for (Subscription s : subs) {
            if (s.isExpired(now, maxIdleMs)) {
                if (expired == null) {
                    expired = new ArrayList<>();
                }
                expired.add(s);
            } else {
                active.add(s);
            }
        }
        if (expired != null) {
            for (Subscription s : expired) {
                unsubscribe(s.getSubscriptionId());
                log.debug("pruned expired subscription {} on topic {}", s.getSubscriptionId(), topic);
            }
        }
        if (active.isEmpty()) {
            return Collections.emptyList();
        }

        active.removeIf(subscriber -> subscriber.getMode() == DistributionMode.MULTICAST
            && !subscriber.getFilter().match(event));
        return DistributionMode.selectMatched(active, Subscription::getMode, Subscription::getClientId,
            event.attributes().get("partitionkey"), roundRobinCounter);
    }

    private void deliver(Subscription target, org.apache.eventmesh.common.wire.EventMeshFrame event) {
        try {
            target.getHandler().accept(event);
        } catch (RuntimeException e) {
            // A single broken delivery must not abort the batch or starve other subscribers.
            log.warn("delivery to subscription {} failed: {}", target.getSubscriptionId(), e.toString());
        }
    }
}
