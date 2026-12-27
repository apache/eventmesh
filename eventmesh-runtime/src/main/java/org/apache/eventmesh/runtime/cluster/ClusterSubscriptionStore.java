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

package org.apache.eventmesh.runtime.cluster;

import org.apache.eventmesh.runtime.meta.MetaStore;
import org.apache.eventmesh.runtime.subscription.ClusterSub;
import org.apache.eventmesh.runtime.subscription.DistributionMode;
import org.apache.eventmesh.runtime.subscription.SubscriptionStore;

import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.BooleanSupplier;

import lombok.extern.slf4j.Slf4j;

/**
 * Cluster-wide subscription view backed by {@link MetaStore} (§13.2.6).
 *
 * <p>Flat subscriptions keep their legacy keys. Hierarchical IDs use two Base64URL segments
 * under {@code /em/subs/#v2/}. Every instance watches the common subscription
 * prefix and maintains a local cache, so a message pulled on the partition-owner instance can be
 * dispatched to a subscriber that registered on a different instance. This is what lets
 * "subscribe on A, pull on B" still deliver.</p>
 */
@Slf4j
public class ClusterSubscriptionStore implements SubscriptionStore, AutoCloseable {

    private final MetaStore.Registration registration;

    public static final String SUB_PREFIX = "/em/subs/";

    private final MetaStore meta;
    private final ReentrantLock[] writers = java.util.stream.Stream.generate(ReentrantLock::new)
        .limit(64).toArray(ReentrantLock[]::new);
    private final ConcurrentHashMap<String, Boolean> awaitingWatch = new ConcurrentHashMap<>();

    /** topic → clientId → ClusterSub (rebuilt from Meta on watch). */
    private final ConcurrentHashMap<String, ConcurrentHashMap<String, ClusterSub>> cache = new ConcurrentHashMap<>();

    public ClusterSubscriptionStore(MetaStore meta) {
        this.meta = meta;
        // Seed the cache with the current Meta state, then keep it fresh via watch.
        for (Map.Entry<String, String> e : meta.getWithPrefix(SUB_PREFIX).entrySet()) {
            applyChange(e.getKey(), e.getValue(), false);
        }
        registration = meta.subscribe(SUB_PREFIX, (key, value, deleted) -> awaitingWatch.compute(key, (ignored, pending) -> {
            applyChange(key, value, deleted);
            return null;
        }));
    }

    @Override
    public void close() {
        registration.close();
    }

    /**
     * Register a subscription cluster-wide.
     */
    public void put(String topic, String clientId, String instanceId, DistributionMode mode, String filterSpec) {
        String value = new ClusterSub(clientId, instanceId, mode, filterSpec).encode();
        String key = key(topic, clientId);
        mutate(key, value, () -> {
            meta.put(key, value);
            return true;
        });
    }

    public boolean remove(String topic, String clientId) {
        String key = key(topic, clientId);
        return mutate(key, null, () -> meta.delete(key));
    }

    private boolean mutate(String key, String value, BooleanSupplier mutation) {
        ReentrantLock writer = writers[Math.floorMod(key.hashCode(), writers.length)];
        writer.lock();
        try {
            awaitingWatch.put(key, Boolean.TRUE);
            boolean changed = mutation.getAsBoolean();
            if (changed) {
                awaitingWatch.computeIfPresent(key, (ignored, pending) -> {
                    applyChange(key, value, value == null);
                    return null;
                });
            }
            return changed;
        } finally {
            awaitingWatch.remove(key);
            writer.unlock();
        }
    }

    /**
     * All subscribers (across instances) on a topic whose filter matches {@code event}, after
     * applying the distribution mode. Simple per-topic round-robin for LOAD_BALANCE is the caller's
     * responsibility (the coordinator picks one of the returned subscribers).
     */
    public List<ClusterSub> targetsFor(String topic, org.apache.eventmesh.common.wire.EventMeshFrame event) {
        return match(topic, event).targets();
    }

    record Match(List<ClusterSub> targets, boolean filteredOut) {
    }

    Match match(String topic, org.apache.eventmesh.common.wire.EventMeshFrame event) {
        ConcurrentHashMap<String, ClusterSub> subs = cache.get(topic);
        if (subs == null || subs.isEmpty()) {
            return new Match(new ArrayList<>(), false);
        }
        List<ClusterSub> matched = new ArrayList<>();
        boolean rejected = false;
        boolean unknown = false;
        for (ClusterSub subscriber : subs.values()) {
            var filter = subscriber.filter();
            if (subscriber.getMode() == DistributionMode.BROADCAST || filter.match(event)) {
                matched.add(subscriber);
            } else if (filter == ClusterSub.UNSUPPORTED_FILTER) {
                unknown = true;
            } else {
                rejected = true;
            }
        }
        return new Match(matched, matched.isEmpty() && rejected && !unknown);
    }

    @Override
    public String instanceOf(String clientId) {
        String owner = null;
        for (ConcurrentHashMap<String, ClusterSub> subs : cache.values()) {
            ClusterSub sub = subs.get(clientId);
            if (sub != null) {
                if (owner != null && !owner.equals(sub.getInstanceId())) {
                    return null;
                }
                owner = sub.getInstanceId();
            }
        }
        return owner;
    }

    @Override
    public String instanceOf(String topic, String clientId) {
        var bucket = cache.get(topic);
        ClusterSub target = bucket == null ? null : bucket.get(clientId);
        return target == null ? null : target.getInstanceId();
    }

    public Set<String> topics() {
        return new HashSet<>(cache.keySet());
    }

    private void applyChange(String key, String value, boolean deleted) {
        SubscriptionKey parsed = parseKey(key);
        if (parsed == null) {
            log.warn("ignoring malformed cluster subscription key {}", key);
            return;
        }
        String topic = parsed.topic();
        String clientId = parsed.clientId();
        if (deleted) {
            // Remove and drop the bucket inside compute(): ConcurrentHashMap serializes it per key
            // against the concurrent put on the same topic below.
            //
            // As two steps it raced (#5522): a put landing between subs.isEmpty() and
            // cache.remove(topic, subs) reuses the SAME inner map — the bucket is still mapped —
            // so the two-arg remove still succeeded and took the freshly-put entry down with the
            // bucket. This instance then lost a subscription Meta and every other instance still
            // had, and instanceOf() — the forward-vs-local routing decision — answered
            // differently on each side.
            cache.compute(topic, (t, subs) -> {
                if (subs == null) {
                    return null;
                }
                subs.remove(clientId);
                // Drop the topic bucket once the last subscriber leaves, so topics()
                // reflects live topics only (StateStoreDurabilityTest Scenario 2; the
                // poll loop iterates topics() every tick and must not retain ghosts).
                return subs.isEmpty() ? null : subs;
            });
            return;
        }
        try {
            ClusterSub sub = ClusterSub.decode(value);
            // Inside compute() for the same reason as the delete path: computeIfAbsent(...).put(...)
            // is two steps, and a concurrent delete that dropped the bucket in between leaves this
            // thread writing into a map no longer reachable from the cache — the entry is lost to
            // this instance while Meta and every other instance keep it.
            cache.compute(topic, (t, subs) -> {
                ConcurrentHashMap<String, ClusterSub> bucket =
                    subs == null ? new ConcurrentHashMap<>() : subs;
                bucket.put(clientId, sub);
                return bucket;
            });
        } catch (RuntimeException e) {
            log.warn("ignoring malformed cluster subscription {}: {}", key, value);
        }
    }

    /**
     * The topic + clientId a subscription key encodes. Shared by {@link #applyChange} and the
     * control-plane facade so both decode the same key space.
     *
     * @param topic    the subscribed topic
     * @param clientId the subscribing client
     */
    public record SubscriptionKey(String topic, String clientId) {
    }

    /**
     * Build the Meta key for a {@code (topic, clientId)} subscription: plain
     * {@code /em/subs/<topic>/<clientId>} or the {@code #v2/} base64url form when either part
     * contains a {@code '/'}.
     *
     * @param topic    the subscribed topic
     * @param clientId the subscribing client
     * @return the Meta key
     */
    public static String key(String topic, String clientId) {
        if (!topic.contains("/") && !clientId.contains("/") && !"#v2".equals(topic)) {
            return SUB_PREFIX + topic + "/" + clientId;
        }
        return SUB_PREFIX + "#v2/" + encodeId(topic) + "/" + encodeId(clientId);
    }

    /**
     * Parse a subscription Meta key back into its topic and clientId.
     *
     * @param key the Meta key
     * @return the decoded parts, or {@code null} when the key is not a valid subscription key
     */
    public static SubscriptionKey parseKey(String key) {
        if (key == null || !key.startsWith(SUB_PREFIX)) {
            return null;
        }
        String rest = key.substring(SUB_PREFIX.length());
        if (rest.startsWith("#v2/")) {
            String[] segments = rest.split("/", -1);
            if (segments.length != 3) {
                return null;
            }
            try {
                return new SubscriptionKey(decodeId(segments[1]), decodeId(segments[2]));
            } catch (IllegalArgumentException e) {
                return null;
            }
        }
        int sep = rest.indexOf('/');
        if (sep < 0) {
            return null;
        }
        return new SubscriptionKey(rest.substring(0, sep), rest.substring(sep + 1));
    }

    private static String encodeId(String value) {
        return java.util.Base64.getUrlEncoder().withoutPadding()
            .encodeToString(value.getBytes(java.nio.charset.StandardCharsets.UTF_8));
    }

    private static String decodeId(String value) {
        return new String(java.util.Base64.getUrlDecoder().decode(value), java.nio.charset.StandardCharsets.UTF_8);
    }
}
