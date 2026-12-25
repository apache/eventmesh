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

package org.apache.eventmesh.storage.memory;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.api.storage.StorageCapabilities;
import org.apache.eventmesh.common.wire.EventMeshFrame;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Deque;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentMap;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;

/**
 * In-memory {@link MeshStoragePlugin} that implements <b>all 7</b>
 * {@link StorageCapabilities} sub-interfaces.
 *
 * <p>A production-scope promotion of the TCK self-test fixture that lives in the
 * {@code test} source set of {@code eventmesh-storage-api}. Intended for local dev
 * sandboxes and CI smoke runs where provisioning an external broker (Kafka /
 * RocketMQ) is undesirable — select it with {@code eventmesh.storage.type=memory}
 * (env {@code EVENTMESH_STORAGE_TYPE=memory}).</p>
 *
 * <p><b>Not for production.</b> State is process-local and lost on shutdown;
 * there is no persistence of any kind.</p>
 *
 * <h2>Retention (issue #5450)</h2>
 * <p>Every published frame used to be retained forever, so a long-running instance grew
 * monotonically until it exhausted the heap. Retention is now bounded by:</p>
 * <ul>
 *   <li>{@code inmem.maxEventsPerTopic} — per-topic frame cap (default {@code 100000});</li>
 *   <li>{@code inmem.maxTotalEvents} — cap across all topics and lite topics (default
 *       {@code 1000000}); the largest log is evicted first;</li>
 *   <li>{@code inmem.ttlMs} — age-based eviction (default {@code 0} = disabled);</li>
 *   <li>{@code inmem.maxPendingAcks} — cap on retained POP ACK callbacks (default
 *       {@code 10000}), oldest evicted first.</li>
 * </ul>
 *
 * <p>Eviction is <b>head</b> eviction: the oldest frames go first and each log tracks a
 * {@code baseOffset}, so logical offsets stay stable and {@link #endOffset} keeps growing
 * after eviction. A read below {@code baseOffset} is clamped to the oldest retained frame —
 * redelivery is preferred over silent loss for an at-least-once runtime — and every eviction
 * is visible through {@link #evictedEventCount()}.</p>
 *
 * <h2>State</h2>
 * <ul>
 *   <li>{@code topics} — per-topic retained frames (WAL) with a base offset.</li>
 *   <li>{@code offsets} — per-{@code (topic, partition)} committed offset.</li>
 *   <li>{@code partitions} — per-topic set of assigned partitions.</li>
 *   <li>{@code pendingAcks} — per-{@code (topic, ackKey)} pending POP ACK callback.</li>
 *   <li>{@code liteTopics} — per-{@code (parent, lite)} retained frames with a base offset.</li>
 * </ul>
 */
public class MemoryMeshStoragePlugin
    implements MeshStoragePlugin,
               StorageCapabilities.TopicManagement,
               StorageCapabilities.PartitionAssignment,
               StorageCapabilities.ExplicitOffsetCommit,
               StorageCapabilities.EndOffsetQuery,
               StorageCapabilities.AlignPullOffset,
               StorageCapabilities.DeferredPopAck,
               StorageCapabilities.LiteTopic {

    /** Default per-topic retention cap. */
    public static final int DEFAULT_MAX_EVENTS_PER_TOPIC = 100_000;
    /** Default cap across every topic and lite topic. */
    public static final int DEFAULT_MAX_TOTAL_EVENTS = 1_000_000;
    /** Default cap on retained POP ACK callbacks. */
    public static final int DEFAULT_MAX_PENDING_ACKS = 10_000;

    private final ConcurrentMap<String, TopicLog> topics = new ConcurrentHashMap<>();
    private final ConcurrentMap<String, Long> offsets = new ConcurrentHashMap<>();
    private final ConcurrentMap<String, List<Integer>> partitions = new ConcurrentHashMap<>();
    private final ConcurrentMap<String, Runnable> pendingAcks = new ConcurrentHashMap<>();
    /** FIFO of pending ACK keys so the oldest can be evicted when the cap is reached. */
    private final Deque<String> pendingAckOrder = new ArrayDeque<>();
    private final ConcurrentMap<String, TopicLog> liteTopics = new ConcurrentHashMap<>();

    // Per-(topic, partition) pull cursor, stored as a *logical* offset (baseOffset + index).
    // startOffset < 0 means "self-resume from the cursor" (the runtime pull-loop contract);
    // alignPullOffset rewinds it on ACK-timeout redelivery, giving at-least-once without
    // re-scanning the whole log every tick.
    private final ConcurrentMap<String, AtomicLong> pullCursors = new ConcurrentHashMap<>();
    /** Per-{@code (parent, lite)} pull cursor, same logical-offset contract as {@link #pullCursors}. */
    private final ConcurrentMap<String, AtomicLong> litePullCursors = new ConcurrentHashMap<>();

    private final AtomicLong evictedEvents = new AtomicLong();

    private volatile int maxEventsPerTopic = DEFAULT_MAX_EVENTS_PER_TOPIC;
    private volatile int maxTotalEvents = DEFAULT_MAX_TOTAL_EVENTS;
    private volatile long ttlMs = 0L;
    private volatile int maxPendingAcks = DEFAULT_MAX_PENDING_ACKS;

    private volatile boolean started = false;
    private volatile boolean closed = false;
    private volatile int defaultLiteQueueCount = 4;

    /**
     * A retained frame log with head eviction and stable logical offsets.
     *
     * <p>All access is guarded by the log's own monitor: {@code frames} and
     * {@code appendedAt} are plain lists, and {@code baseOffset} is the logical offset of
     * {@code frames.get(0)}.</p>
     */
    private static final class TopicLog {

        private final List<EventMeshFrame> frames = new ArrayList<>();
        private final List<Long> appendedAt = new ArrayList<>();
        private long baseOffset;

        synchronized void append(EventMeshFrame frame, long now) {
            frames.add(frame);
            appendedAt.add(now);
            notifyAll(); // wake pullLite waiters blocked on an empty log
        }

        synchronized int size() {
            return frames.size();
        }

        synchronized long baseOffset() {
            return baseOffset;
        }

        synchronized long endOffset() {
            return baseOffset + frames.size();
        }

        synchronized List<EventMeshFrame> read(long fromLogical, int maxEvents) {
            long from = Math.max(fromLogical, baseOffset);
            int index = (int) (from - baseOffset);
            if (index >= frames.size()) {
                return Collections.emptyList();
            }
            int to = Math.min(index + maxEvents, frames.size());
            return new ArrayList<>(frames.subList(index, to));
        }

        /** Logical offset just past the {@code returned} frames read from {@code fromLogical}. */
        synchronized long nextOffset(long fromLogical, int returned) {
            return Math.max(fromLogical, baseOffset) + returned;
        }

        synchronized boolean isEmpty() {
            return frames.isEmpty();
        }

        /** Drop the oldest frame; returns true when something was evicted. */
        synchronized boolean evictOldest() {
            if (frames.isEmpty()) {
                return false;
            }
            frames.remove(0);
            appendedAt.remove(0);
            baseOffset++;
            return true;
        }

        synchronized long oldestAppendedAt() {
            return appendedAt.isEmpty() ? Long.MAX_VALUE : appendedAt.get(0);
        }

        synchronized List<EventMeshFrame> snapshot() {
            return new ArrayList<>(frames);
        }
    }

    @Override
    public void init(Properties properties) {
        if (properties == null) {
            return;
        }
        defaultLiteQueueCount = intProperty(properties, "inmem.liteQueueCount", defaultLiteQueueCount);
        maxEventsPerTopic = intProperty(properties, "inmem.maxEventsPerTopic", DEFAULT_MAX_EVENTS_PER_TOPIC);
        maxTotalEvents = intProperty(properties, "inmem.maxTotalEvents", DEFAULT_MAX_TOTAL_EVENTS);
        maxPendingAcks = intProperty(properties, "inmem.maxPendingAcks", DEFAULT_MAX_PENDING_ACKS);
        ttlMs = longProperty(properties, "inmem.ttlMs", 0L);
    }

    private static int intProperty(Properties props, String key, int fallback) {
        String raw = props.getProperty(key);
        if (raw == null || raw.isBlank()) {
            return fallback;
        }
        try {
            int value = Integer.parseInt(raw.trim());
            return value > 0 ? value : fallback;
        } catch (NumberFormatException e) {
            return fallback;
        }
    }

    private static long longProperty(Properties props, String key, long fallback) {
        String raw = props.getProperty(key);
        if (raw == null || raw.isBlank()) {
            return fallback;
        }
        try {
            long value = Long.parseLong(raw.trim());
            return value >= 0 ? value : fallback;
        } catch (NumberFormatException e) {
            return fallback;
        }
    }

    @Override
    public void send(String topic, EventMeshFrame frame, SendCallback callback) {
        if (closed) {
            throw new IllegalStateException("plugin is closed");
        }
        TopicLog log = topics.computeIfAbsent(topic, k -> new TopicLog());
        long now = System.currentTimeMillis();
        log.append(frame, now);
        enforceRetention(log, now);
        if (callback != null) {
            callback.onSuccess(new org.apache.eventmesh.api.SendResult());
        }
    }

    /** Apply the per-topic cap, the TTL and the global cap after an append. */
    private void enforceRetention(TopicLog log, long now) {
        int perTopic = maxEventsPerTopic;
        while (log.size() > perTopic && log.evictOldest()) {
            evictedEvents.incrementAndGet();
        }
        long ttl = ttlMs;
        if (ttl > 0) {
            long cutoff = now - ttl;
            while (log.oldestAppendedAt() <= cutoff && log.evictOldest()) {
                evictedEvents.incrementAndGet();
            }
        }
        enforceGlobalCap();
    }

    /**
     * Evict from the largest log until the total retained count is within
     * {@code inmem.maxTotalEvents}. The largest log is chosen so that a single hot topic
     * cannot starve the others.
     */
    private void enforceGlobalCap() {
        int cap = maxTotalEvents;
        int guard = 0;
        while (retainedEventCount() > cap && guard++ < 1024) {
            TopicLog largest = null;
            int largestSize = 0;
            for (TopicLog log : topics.values()) {
                int size = log.size();
                if (size > largestSize) {
                    largestSize = size;
                    largest = log;
                }
            }
            for (TopicLog log : liteTopics.values()) {
                int size = log.size();
                if (size > largestSize) {
                    largestSize = size;
                    largest = log;
                }
            }
            if (largest == null || !largest.evictOldest()) {
                return;
            }
            evictedEvents.incrementAndGet();
        }
    }

    @Override
    public List<EventMeshFrame> poll(String topic, int partition, long startOffset, int maxEvents, long timeoutMs) {
        TopicLog log = topics.get(topic);
        if (log == null) {
            return Collections.emptyList();
        }
        AtomicLong cursor = pullCursors.get(key(topic, partition));
        synchronized (log) {
            long from = startOffset >= 0 ? startOffset : (cursor == null ? log.baseOffset() : cursor.get());
            List<EventMeshFrame> out = log.read(from, maxEvents);
            if (!out.isEmpty()) {
                pullCursors.computeIfAbsent(key(topic, partition), k -> new AtomicLong())
                    .set(log.nextOffset(from, out.size()));
            }
            return out;
        }
    }

    @Override
    public void assignPartitions(String topic, List<Integer> ps) {
        partitions.put(topic, new ArrayList<>(ps));
    }

    @Override
    public void commitOffset(String topic, int partition, long offset) {
        offsets.put(key(topic, partition), offset);
    }

    @Override
    public int partitionCount(String topic) {
        List<Integer> ps = partitions.get(topic);
        return ps == null ? -1 : ps.size();
    }

    @Override
    public long endOffset(String topic, int partition) {
        TopicLog log = topics.get(topic);
        if (log == null) {
            return -1L;
        }
        return log.endOffset();
    }

    @Override
    public boolean alignPullOffset(String topic, int partition, long ackOffset) {
        if (ackOffset < 0) {
            return false;
        }
        // Rewind the per-(topic, partition) pull cursor so the next poll re-delivers from
        // ackOffset — the redelivery path for un-ACKed events (at-least-once). A read below the
        // log's baseOffset is clamped to the oldest retained frame by TopicLog.read().
        pullCursors.computeIfAbsent(key(topic, partition), k -> new AtomicLong()).set(ackOffset);
        return true;
    }

    @Override
    public boolean ackPulledMessage(String topic, String ackKey) {
        Runnable r = pendingAcks.remove(ackKey);
        if (r == null) {
            return false;
        }
        r.run();
        return true;
    }

    @Override
    public void createTopic(String topic, int partitions) {
        topics.computeIfAbsent(topic, k -> new TopicLog());
    }

    // ============================== LiteTopic ==============================

    @Override
    public void createLiteTopic(String parentTopic, String liteTopic) {
        createLiteTopic(parentTopic, liteTopic, defaultLiteQueueCount);
    }

    @Override
    public void createLiteTopic(String parentTopic, String liteTopic, int queueCount) {
        String key = liteKey(parentTopic, liteTopic);
        liteTopics.computeIfAbsent(key, k -> new TopicLog());
    }

    @Override
    public void sendLite(String parentTopic, String liteTopic, EventMeshFrame frame, SendCallback callback) {
        if (closed) {
            throw new IllegalStateException("plugin is closed");
        }
        String key = liteKey(parentTopic, liteTopic);
        TopicLog log = liteTopics.computeIfAbsent(key, k -> new TopicLog());
        long now = System.currentTimeMillis();
        log.append(frame, now);
        enforceRetention(log, now);
        // Also register a pending POP ACK so ackPulledMessage can demonstrate true.
        registerPendingAck("ack-" + key + "-" + System.nanoTime(), () -> { /* no-op for in-memory */ });
        if (callback != null) {
            callback.onSuccess(new org.apache.eventmesh.api.SendResult());
        }
    }

    /** Register a POP ACK callback, evicting the oldest one when the cap is reached. */
    private void registerPendingAck(String ackKey, Runnable callback) {
        synchronized (pendingAckOrder) {
            pendingAcks.put(ackKey, callback);
            pendingAckOrder.addLast(ackKey);
            while (pendingAckOrder.size() > maxPendingAcks) {
                String oldest = pendingAckOrder.pollFirst();
                if (oldest != null) {
                    pendingAcks.remove(oldest);
                }
            }
        }
    }

    @Override
    public List<EventMeshFrame> pullLite(String parentTopic, String liteTopic, int maxEvents, long timeoutMs) {
        String key = liteKey(parentTopic, liteTopic);
        TopicLog log = liteTopics.computeIfAbsent(key, k -> new TopicLog());
        AtomicLong cursor = litePullCursors.computeIfAbsent(key, k -> new AtomicLong(0));
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(Math.max(0L, timeoutMs));
        synchronized (log) {
            while (true) {
                long from = cursor.get();
                List<EventMeshFrame> out = log.read(from, maxEvents);
                if (!out.isEmpty()) {
                    cursor.set(log.nextOffset(from, out.size()));
                    return out;
                }
                long remainingNanos = deadline - System.nanoTime();
                if (remainingNanos <= 0) {
                    return Collections.emptyList();
                }
                try {
                    TimeUnit.NANOSECONDS.timedWait(log, remainingNanos);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    return Collections.emptyList();
                }
            }
        }
    }

    // ============================== LifeCycle ==============================

    @Override
    public boolean isStarted() {
        return started;
    }

    @Override
    public boolean isClosed() {
        return closed;
    }

    @Override
    public void start() {
        // SPI hands out ONE instance per extension name: when several tests (or runtimes) boot
        // in the same JVM, a previous shutdown's closed flag would poison every later user of
        // this singleton ("plugin is closed"). start() marks the plugin usable again — the
        // same init→start cycle the extension factory contract supports.
        closed = false;
        started = true;
    }

    @Override
    public void shutdown() {
        closed = true;
        // Release everything deterministically instead of waiting for the GC to find it.
        topics.clear();
        liteTopics.clear();
        offsets.clear();
        partitions.clear();
        pullCursors.clear();
        litePullCursors.clear();
        synchronized (pendingAckOrder) {
            pendingAcks.clear();
            pendingAckOrder.clear();
        }
    }

    // ============================== retention / metrics ==============================

    /**
     * Drop every retained frame and every derived entry for a topic. There is no delete API on
     * {@link StorageCapabilities.TopicManagement}, so this is the explicit operator hook for
     * reclaiming a topic that is no longer referenced.
     *
     * @param topic the topic to drop
     * @return true when the topic existed
     */
    public boolean removeTopic(String topic) {
        final boolean existed = topics.remove(topic) != null;
        partitions.remove(topic);
        offsets.keySet().removeIf(k -> k.startsWith(topic + "#"));
        pullCursors.keySet().removeIf(k -> k.startsWith(topic + "#"));
        liteTopics.keySet().removeIf(k -> k.startsWith(topic + "$"));
        litePullCursors.keySet().removeIf(k -> k.startsWith(topic + "$"));
        return existed;
    }

    /** Total frames currently retained across every topic and lite topic. */
    public long retainedEventCount() {
        long total = 0;
        for (TopicLog log : topics.values()) {
            total += log.size();
        }
        for (TopicLog log : liteTopics.values()) {
            total += log.size();
        }
        return total;
    }

    /** Frames dropped by the retention policy since start-up (alert on a growing value). */
    public long evictedEventCount() {
        return evictedEvents.get();
    }

    /** Number of topics that currently retain at least one frame. */
    public int retainedTopicCount() {
        int n = 0;
        for (TopicLog log : topics.values()) {
            if (!log.isEmpty()) {
                n++;
            }
        }
        for (TopicLog log : liteTopics.values()) {
            if (!log.isEmpty()) {
                n++;
            }
        }
        return n;
    }

    /** Number of POP ACK callbacks currently retained. */
    public int pendingAckCount() {
        return pendingAcks.size();
    }

    // ============================== helpers ==============================

    private static String key(String topic, int partition) {
        return topic + "#" + partition;
    }

    private static String liteKey(String parent, String lite) {
        return parent + "$" + lite;
    }

    /**
     * Test-only accessor for verifying round-trip behavior (send then poll returns the frame).
     *
     * @return a snapshot of the retained frames per topic
     */
    public Map<String, List<EventMeshFrame>> debugTopics() {
        Map<String, List<EventMeshFrame>> snapshot = new HashMap<>();
        topics.forEach((topic, log) -> snapshot.put(topic, log.snapshot()));
        return snapshot;
    }
}
