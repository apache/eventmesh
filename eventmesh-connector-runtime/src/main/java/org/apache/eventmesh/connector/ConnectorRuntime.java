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

package org.apache.eventmesh.connector;

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicInteger;

import io.cloudevents.CloudEvent;

import lombok.extern.slf4j.Slf4j;

/**
 * The independent Connector Runtime process logic (§8). Drives source and/or sink connectors over
 * an HTTP bridge to the EventMesh Runtime — connectors never touch the MQ directly, only CloudEvents
 * over HTTP.
 *
 * <p>Each direction is exposed as a {@code runOnce()} step rather than an infinite loop, so the
 * at-least-once flow (poll → publish/put → commit offset only on success) is unit-testable without
 * threading. A production entrypoint calls these on a schedule.</p>
 */
@Slf4j
public class ConnectorRuntime {

    private final SourceConnector source;
    private final SinkConnector sink;
    private final EventMeshEndpoint endpoint;
    private final String sourceTopic;
    private final String sinkClientId;
    private final int sinkMaxBatch;
    private final long sinkPollTimeoutMs;

    /**
     * Source-only runtime.
     */
    public ConnectorRuntime(SourceConnector source, EventMeshEndpoint endpoint, String sourceTopic) {
        this(source, null, endpoint, sourceTopic, null, 0, 0L);
    }

    /**
     * Sink-only runtime.
     */
    public ConnectorRuntime(SinkConnector sink, EventMeshEndpoint endpoint,
        String sinkClientId, int sinkMaxBatch, long sinkPollTimeoutMs) {
        this(null, sink, endpoint, null, sinkClientId, sinkMaxBatch, sinkPollTimeoutMs);
    }

    /**
     * Source + sink runtime (runs both loops simultaneously, §8).
     */
    public ConnectorRuntime(SourceConnector source, SinkConnector sink, EventMeshEndpoint endpoint,
        String sourceTopic, String sinkClientId, int sinkMaxBatch, long sinkPollTimeoutMs) {
        this.source = source;
        this.sink = sink;
        this.endpoint = endpoint;
        this.sourceTopic = sourceTopic;
        this.sinkClientId = sinkClientId;
        this.sinkMaxBatch = sinkMaxBatch;
        this.sinkPollTimeoutMs = sinkPollTimeoutMs;
        this.pollIntervalMs = DEFAULT_POLL_INTERVAL_MS;
        this.maxRetries = DEFAULT_MAX_RETRIES;
    }

    /**
     * Source step: pull a batch from the external system, publish each to EventMesh, and checkpoint
     * the source offset only after EventMesh has accepted every event up to that point
     * (at-least-once on the source side).
     *
     * <p><b>Checkpoint contract (issue #5442).</b> The source SPI checkpoints through
     * {@code commit(lastPublished)}, i.e. "everything up to and including this event is done".
     * The runtime therefore <b>stops the batch at the first event EventMesh did not accept</b> —
     * whether {@code publish} returned {@code false} or threw — and commits only the accepted
     * prefix. Advancing the checkpoint past an unaccepted event would silently drop it, turning a
     * transient publish error into permanent data loss for sources that honour
     * {@code lastPublished}.</p>
     *
     * <p><b>Poison events.</b> A batch that always stops at the same event would stall the
     * connector forever, so a failed event is retried across polls with exponential backoff
     * (see {@link #runSourceOnceWithRetry()}) and, after
     * {@link #setMaxPublishFailuresBeforeQuarantine(int)} consecutive failures on the same event
     * id, is <b>durably dead-lettered</b> by publishing it to {@code <sourceTopic>_DLQ} (the same
     * suffix the runtime's {@code ReliableDispatcher} uses). Only a successful DLQ publish counts
     * as a disposition: the checkpoint may then advance past the event. If the DLQ publish itself
     * fails, the batch stops and the checkpoint stays put — fail-closed, never lose the event.</p>
     *
     * <p>A {@code null} entry returned by {@code poll()} carries no id and cannot be dead-lettered,
     * so it stops the batch as well (counted as a publish failure).</p>
     *
     * @return number of events successfully published to the source topic
     */
    public int runSourceOnce() {
        return runSourceBatch().published;
    }

    /**
     * Outcome of one source step. {@code stoppedOnFailure} means the batch was cut short at an
     * event EventMesh did not accept, so the caller must not treat the run as a complete batch.
     */
    static final class SourceRunResult {

        final int published;
        final int quarantined;
        final boolean stoppedOnFailure;

        SourceRunResult(int published, int quarantined, boolean stoppedOnFailure) {
            this.published = published;
            this.quarantined = quarantined;
            this.stoppedOnFailure = stoppedOnFailure;
        }
    }

    private SourceRunResult runSourceBatch() {
        if (source == null) {
            return new SourceRunResult(0, 0, false);
        }
        List<CloudEvent> batch = source.poll();
        if (batch == null || batch.isEmpty()) {
            return new SourceRunResult(0, 0, false);
        }
        CloudEvent last = null;
        int published = 0;
        int quarantined = 0;
        boolean stoppedOnFailure = false;
        for (CloudEvent event : batch) {
            if (event == null) {
                log.warn("source.poll() returned a null event — stopping the batch (a null entry has no id"
                    + " and cannot be dead-lettered; the checkpoint must not advance past it)");
                sourcePublishFailures.incrementAndGet();
                stoppedOnFailure = true;
                break;
            }
            boolean accepted;
            try {
                accepted = endpoint.publish(sourceTopic, event);
            } catch (RuntimeException e) {
                if (!onPublishFailure(event, e.toString())) {
                    stoppedOnFailure = true;
                    break;
                }
                // durably dead-lettered → disposition reached, the checkpoint may advance past it
                last = event;
                quarantined++;
                continue;
            }
            if (accepted) {
                consecutivePublishFailures.remove(event.getId());
                last = event;
                published++;
                continue;
            }
            if (!onPublishFailure(event, "publish returned false")) {
                stoppedOnFailure = true;
                break;
            }
            last = event;
            quarantined++;
        }
        if (last != null) {
            source.commit(last);
            if (offsetStore != null) {
                try {
                    offsetStore.put(sourceOffsetKey(), last.getId());
                } catch (RuntimeException e) {
                    log.warn("offsetStore.put failed for source: {} — checkpoint lost", e.toString());
                }
            }
            sourcePublishedCount.addAndGet(published);
        }
        return new SourceRunResult(published, quarantined, stoppedOnFailure);
    }

    /**
     * Records a publish failure for {@code event} and decides whether the batch may continue.
     *
     * @return {@code true} only when the event was durably dead-lettered, i.e. it has a durable
     *         disposition and the checkpoint may advance past it; {@code false} when the batch must
     *         stop at this event
     */
    private boolean onPublishFailure(CloudEvent event, String reason) {
        sourcePublishFailures.incrementAndGet();
        String id = event.getId();
        int failures = recordConsecutiveFailure(id);
        if (!quarantineEnabled || failures < maxPublishFailuresBeforeQuarantine) {
            log.warn("source publish failed for event id={} type={} ({}/{} before dead-lettering): {}"
                    + " — stopping the batch, checkpoint stays before this event",
                id, event.getType(), failures, maxPublishFailuresBeforeQuarantine, reason);
            return false;
        }
        return deadLetter(event, reason);
    }

    /** Bounded per-event-id consecutive failure counter (evict-all when the cap is reached). */
    private int recordConsecutiveFailure(String id) {
        if (id == null) {
            return Integer.MAX_VALUE; // no id → cannot be tracked; let the DLQ policy decide
        }
        if (consecutivePublishFailures.size() >= MAX_TRACKED_FAILING_EVENTS) {
            log.warn("tracked failing-event map reached {} entries — resetting poison tracking",
                MAX_TRACKED_FAILING_EVENTS);
            consecutivePublishFailures.clear();
        }
        return consecutivePublishFailures.computeIfAbsent(id, key -> new AtomicInteger()).incrementAndGet();
    }

    /**
     * Durable quarantine: publish the poison event to {@code <sourceTopic>_DLQ}. Only a successful
     * DLQ publish is a disposition — anything else keeps the checkpoint before the event.
     */
    private boolean deadLetter(CloudEvent event, String reason) {
        String dlqTopic = (sourceTopic != null ? sourceTopic : "source") + DLQ_TOPIC_SUFFIX;
        try {
            if (endpoint.publish(dlqTopic, event)) {
                consecutivePublishFailures.remove(event.getId());
                sourceQuarantinedCount.incrementAndGet();
                log.error("dead-lettered poison source event id={} to {} after {} consecutive publish"
                        + " failures (last reason: {}) — checkpoint advances past it",
                    event.getId(), dlqTopic, maxPublishFailuresBeforeQuarantine, reason);
                return true;
            }
            log.error("dead-letter publish to {} returned false for event id={} — stopping the batch",
                dlqTopic, event.getId());
        } catch (RuntimeException e) {
            log.error("dead-letter publish to {} threw for event id={}: {} — stopping the batch",
                dlqTopic, event.getId(), e.toString());
        }
        return false;
    }

    /**
     * Sink step: long-poll EventMesh, write the batch to the external system, then ACK + checkpoint.
     * On a write failure nothing is acked, so EventMesh redelivers (at-least-once; dedup externally).
     *
     * <p><b>Per-delivery ACK isolation (data-loss hardening):</b> if one delivery's ACK call throws
     * (network blip, EventMesh restart) we log it but still record the offset for the batch and
     * continue with the rest of the ACKs. EventMesh will re-deliver any un-ACKed delivery (the
     * sink must dedup by event id — same contract as before this fix).</p>
     *
     * @return number of events written
     */
    public int runSinkOnce() {
        if (sink == null) {
            return 0;
        }
        List<PollEntry> batch = endpoint.pollForSink(sinkClientId, sinkMaxBatch, sinkPollTimeoutMs);
        if (batch == null || batch.isEmpty()) {
            return 0;
        }
        List<CloudEvent> events = new ArrayList<>(batch.size());
        for (PollEntry be : batch) {
            events.add(be.getEvent());
        }
        sink.put(events); // throws on failure → no ack → redelivery
        sink.commit(events);
        int acked = 0;
        for (PollEntry be : batch) {
            try {
                if (endpoint.ack(sinkClientId, be.getDeliveryId())) {
                    acked++;
                } else {
                    log.warn("sink ACK returned false for deliveryId={} — will be redelivered",
                        be.getDeliveryId());
                }
            } catch (RuntimeException e) {
                // Per-delivery ACK failure: don't break the loop, log and let EventMesh time it out
                // and re-deliver. Sink must dedup by event id.
                log.warn("sink ACK threw for deliveryId={}: {} — will be redelivered",
                    be.getDeliveryId(), e.toString());
            }
        }
        if (offsetStore != null && !batch.isEmpty()) {
            try {
                offsetStore.put(sinkOffsetKey(), batch.get(batch.size() - 1).getDeliveryId());
            } catch (RuntimeException e) {
                log.warn("offsetStore.put failed for sink: {} — checkpoint lost", e.toString());
            }
        }
        sinkProcessedCount.addAndGet(events.size());
        return events.size();
    }

    // ---- lifecycle (background loop + retry) ----

    private static final int DEFAULT_MAX_RETRIES = 3;
    private static final long DEFAULT_POLL_INTERVAL_MS = 1000L;

    /** Dead-letter suffix, matching the runtime's {@code ReliableDispatcher} convention. */
    static final String DLQ_TOPIC_SUFFIX = "_DLQ";
    /** Consecutive failures on one event id before it is dead-lettered (issue #5442). */
    private static final int DEFAULT_MAX_PUBLISH_FAILURES_BEFORE_QUARANTINE = 5;
    /** Upper bound on tracked failing event ids, so poison tracking cannot grow without limit. */
    private static final int MAX_TRACKED_FAILING_EVENTS = 10_000;

    private final long pollIntervalMs;
    private final int maxRetries;
    private java.util.concurrent.atomic.AtomicBoolean running = new java.util.concurrent.atomic.AtomicBoolean(false);
    private java.util.concurrent.ExecutorService executor;

    // Runtime-managed offset (optional; connectors with native offset may ignore)
    private ConnectorOffsetStore offsetStore;

    /**
     * Stable connector identity used to scope the runtime-managed checkpoint (issue #5444).
     * Without it the checkpoint falls back to the target topic / sink client id, which collides
     * between two connectors writing into the same topic.
     */
    private volatile String connectorId;
    /** Optional source partition, appended to the checkpoint key when set (issue #5444). */
    private volatile String sourcePartition;
    /** Escape hatch for starting without a reachable checkpoint store. Off by default. */
    private volatile boolean allowStartWithoutCheckpoint =
        Boolean.parseBoolean(System.getProperty("connector.offset.startWithoutCheckpoint", "false"));

    private final java.util.concurrent.atomic.AtomicLong sourcePublishedCount = new java.util.concurrent.atomic.AtomicLong();
    private final java.util.concurrent.atomic.AtomicLong sourcePublishFailures = new java.util.concurrent.atomic.AtomicLong();
    private final java.util.concurrent.atomic.AtomicLong sourceQuarantinedCount = new java.util.concurrent.atomic.AtomicLong();
    private final java.util.concurrent.atomic.AtomicLong sinkProcessedCount = new java.util.concurrent.atomic.AtomicLong();

    private final ConcurrentHashMap<String, AtomicInteger> consecutivePublishFailures = new ConcurrentHashMap<>();
    private volatile int maxPublishFailuresBeforeQuarantine = DEFAULT_MAX_PUBLISH_FAILURES_BEFORE_QUARANTINE;
    private volatile boolean quarantineEnabled = true;

    public long getPollIntervalMs() {
        return pollIntervalMs;
    }

    public boolean isRunning() {
        return running.get();
    }

    public void setOffsetStore(ConnectorOffsetStore offsetStore) {
        this.offsetStore = offsetStore;
    }

    public ConnectorOffsetStore getOffsetStore() {
        return offsetStore;
    }

    public void setConnectorId(String connectorId) {
        this.connectorId = connectorId;
    }

    public String getConnectorId() {
        return connectorId;
    }

    public void setSourcePartition(String sourcePartition) {
        this.sourcePartition = sourcePartition;
    }

    public String getSourcePartition() {
        return sourcePartition;
    }

    public void setAllowStartWithoutCheckpoint(boolean allow) {
        this.allowStartWithoutCheckpoint = allow;
    }

    /**
     * Checkpoint key for the source direction, scoped by connector identity (issue #5444).
     *
     * <p>Before this, the key was the target EventMesh topic, so two source connectors publishing
     * into the same topic overwrote and read each other's checkpoint. A connector that has no id
     * (statically built runtimes) keeps the legacy topic-scoped key and logs a warning.</p>
     */
    String sourceOffsetKey() {
        if (connectorId == null || connectorId.isEmpty()) {
            log.warn("connector has no id — the source checkpoint is scoped by topic '{}', which collides"
                + " with any other connector publishing into the same topic", sourceTopic);
            return sourceTopic != null ? sourceTopic : "source";
        }
        return sourcePartition == null || sourcePartition.isEmpty()
            ? connectorId + "#source"
            : connectorId + "#source#" + sourcePartition;
    }

    /** Checkpoint key for the sink direction, scoped by connector identity (issue #5444). */
    String sinkOffsetKey() {
        if (connectorId == null || connectorId.isEmpty()) {
            return sinkClientId != null ? sinkClientId : "sink";
        }
        return connectorId + "#sink";
    }

    public long getSourcePublishedCount() {
        return sourcePublishedCount.get();
    }

    public long getSourcePublishFailures() {
        return sourcePublishFailures.get();
    }

    /** Events durably dead-lettered to {@code <sourceTopic>_DLQ} after repeated publish failures. */
    public long getSourceQuarantinedCount() {
        return sourceQuarantinedCount.get();
    }

    /** Event ids currently tracked as repeatedly failing (bounded by {@code MAX_TRACKED_FAILING_EVENTS}). */
    public int getTrackedFailingEventCount() {
        return consecutivePublishFailures.size();
    }

    /**
     * Consecutive publish failures on one event id before it is dead-lettered. Must be >= 1.
     * A lower value quarantines faster; {@link #setQuarantineEnabled(boolean)} {@code false}
     * disables dead-lettering entirely (the connector then stalls at the poison event).
     */
    public void setMaxPublishFailuresBeforeQuarantine(int max) {
        if (max < 1) {
            throw new IllegalArgumentException("maxPublishFailuresBeforeQuarantine must be >= 1, got " + max);
        }
        this.maxPublishFailuresBeforeQuarantine = max;
    }

    public int getMaxPublishFailuresBeforeQuarantine() {
        return maxPublishFailuresBeforeQuarantine;
    }

    public void setQuarantineEnabled(boolean enabled) {
        this.quarantineEnabled = enabled;
    }

    public boolean isQuarantineEnabled() {
        return quarantineEnabled;
    }

    public long getSinkProcessedCount() {
        return sinkProcessedCount.get();
    }

    public boolean hasSource() {
        return source != null;
    }

    public SourceConnector.CheckpointMode sourceCheckpointMode() {
        return source == null ? null : source.checkpointMode();
    }

    public boolean hasSink() {
        return sink != null;
    }

    /** Start background loops — source AND/OR sink (whichever are configured). Idempotent. */
    public void start() {
        if (!running.compareAndSet(false, true)) {
            return;
        }
        try {
            // Resume source from runtime-managed offset (if available)
            if (source != null && offsetStore != null) {
                if (!offsetStore.isAvailable() && !allowStartWithoutCheckpoint) {
                    // #5444: an unreachable checkpoint store is NOT an absent checkpoint. Starting
                    // anyway would make the source resume from its own start position and replay
                    // everything it already delivered.
                    throw new IllegalStateException("offset store is unavailable — refusing to start the"
                        + " source loop for connector '" + connectorId + "': an unreachable checkpoint store"
                        + " must not be treated as an absent checkpoint (set"
                        + " -Dconnector.offset.startWithoutCheckpoint=true to start anyway and accept replay)");
                }
                String lastOffset = null;
                try {
                    lastOffset = offsetStore.get(sourceOffsetKey());
                } catch (RuntimeException failure) {
                    if (!allowStartWithoutCheckpoint) {
                        throw failure;
                    }
                    log.warn("Starting {} without a readable checkpoint by explicit request", connectorId, failure);
                }
                if (lastOffset != null) {
                    if (sourceCheckpointMode() == SourceConnector.CheckpointMode.RUNTIME_RESUME) {
                        log.info("resuming source from offset: {}", lastOffset);
                        source.resume(lastOffset);
                    } else if (sourceCheckpointMode() == SourceConnector.CheckpointMode.CONNECTOR_NATIVE) {
                        log.info("source connector {} manages its own checkpoint", connectorId);
                    } else if (sourceCheckpointMode() == SourceConnector.CheckpointMode.BROKER_ACK_ON_POLL) {
                        log.warn("source connector {} acknowledges input before publish; the saved marker cannot recover it", connectorId);
                    } else {
                        // #5444: say so instead of implying recovery works.
                        log.error("source connector {} does not support resume() — the stored checkpoint '{}'"
                                + " will be IGNORED and this source will replay from its own start position",
                            connectorId, lastOffset);
                    }
                }
            }
        } catch (RuntimeException e) {
            running.set(false);
            throw e;
        }
        // Java 21 virtual threads: source/sink loops are blocking-I/O (poll external system, publish
        // over HTTP). A cached platform pool would spawn an unbounded number of OS threads under load;
        // a virtual-thread-per-task executor handles the same fan-out on a fixed carrier pool, with
        // named threads for traceability. Virtual threads are daemon by default.
        executor = java.util.concurrent.Executors.newThreadPerTaskExecutor(
            Thread.ofVirtual().name("em-connector-loop-", 1).factory());
        if (source != null) {
            executor.submit(this::runSourceLoop);
        }
        if (sink != null) {
            executor.submit(this::runSinkLoop);
        }
        log.info("connector runtime started (source={}, sink={}, poll={}ms, retries={})",
            source != null, sink != null, pollIntervalMs, maxRetries);
    }

    /** Stop the loop. Idempotent. */
    public void stop() {
        if (!running.compareAndSet(true, false)) {
            return;
        }
        if (executor != null) {
            executor.shutdownNow();
        }
        log.info("connector runtime stopped");
    }

    private void runSourceLoop() {
        while (running.get()) {
            try {
                SourceRunResult result = runSourceOnceWithRetry();
                // A batch that stopped on an unaccepted event must not spin: the retry budget is
                // already spent inside runSourceOnceWithRetry, so always back off before re-polling.
                if (result.published == 0 || result.stoppedOnFailure) {
                    Thread.sleep(pollIntervalMs);
                }
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                break;
            } catch (Exception e) {
                log.warn("source loop error: {}", e.toString());
            }
        }
    }

    private void runSinkLoop() {
        while (running.get()) {
            try {
                int n = runSinkOnce();
                if (n == 0) {
                    Thread.sleep(pollIntervalMs);
                }
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                break;
            } catch (Exception e) {
                log.warn("sink loop error: {}", e.toString());
            }
        }
    }

    /**
     * {@code runSourceOnce} with exponential-backoff retry.
     *
     * <p>Issue #5442: a partial batch is <b>not</b> a success. The retry budget is spent while the
     * batch stopped at an event EventMesh did not accept — re-polling then re-attempts that event
     * from the unchanged checkpoint. Once the batch drains cleanly (or the source has nothing), the
     * run is complete and no further attempt is made.</p>
     */
    private SourceRunResult runSourceOnceWithRetry() throws InterruptedException {
        SourceRunResult last = new SourceRunResult(0, 0, false);
        for (int attempt = 1; attempt <= maxRetries; attempt++) {
            last = runSourceBatch();
            if (!last.stoppedOnFailure) {
                return last;
            }
            if (attempt == maxRetries) {
                break;
            }
            long backoff = Math.min(10_000L, 1000L * (1L << (attempt - 1)));
            Thread.sleep(backoff);
        }
        return last;
    }
}
