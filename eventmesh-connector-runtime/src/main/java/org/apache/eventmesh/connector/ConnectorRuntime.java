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
     * the source offset only after EventMesh accepts (at-least-once on the source side).
     *
     * <p><b>Per-event isolation (fix #5231 / #5232 / #5233 follow-up):</b> one bad event — whose
     * publish throws (e.g. CloudEvent serialization error, HTTP NPE on a broken URL) — must not
     * kill the source loop and silently strand every subsequent event in the batch. We catch
     * per-event exceptions, log+skip, and continue with the next event so the rest of the batch
     * still gets a chance to publish. Failures are also counted via
     * {@link #getSourcePublishFailures()} so the admin endpoint can surface the loss.</p>
     *
     * @return number of events successfully published
     */
    public int runSourceOnce() {
        if (source == null) {
            return 0;
        }
        List<CloudEvent> batch = source.poll();
        if (batch == null || batch.isEmpty()) {
            return 0;
        }
        CloudEvent last = null;
        int published = 0;
        for (CloudEvent event : batch) {
            if (event == null) {
                log.warn("source.poll() returned a null event — skipping (data-loss guard)");
                sourcePublishFailures.incrementAndGet();
                continue;
            }
            boolean ok;
            try {
                ok = endpoint.publish(sourceTopic, event);
            } catch (RuntimeException e) {
                // #5231-style: a publish failure (e.g. CloudEvent serialization, HTTP NPE) on one
                // event must not strand the rest of the batch or kill the source loop. Log and
                // continue so the next event still gets a chance to publish.
                log.warn("source publish threw on event id={} type={}: {} — skipping",
                    event.getId(), event.getType(), e.toString());
                sourcePublishFailures.incrementAndGet();
                continue;
            }
            if (ok) {
                last = event;
                published++;
            } else {
                // Stop at the first publish failure so the next run re-pulls from the same offset.
                break;
            }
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
        return published;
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
                if (endpoint.ack(be.getDeliveryId())) {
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
    private final java.util.concurrent.atomic.AtomicLong sinkProcessedCount = new java.util.concurrent.atomic.AtomicLong();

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

    public long getSinkProcessedCount() {
        return sinkProcessedCount.get();
    }

    public boolean hasSource() {
        return source != null;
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
                String lastOffset = offsetStore.get(sourceOffsetKey());
                if (lastOffset != null) {
                    if (source.supportsResume()) {
                        log.info("resuming source from offset: {}", lastOffset);
                        source.resume(lastOffset);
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
                int n = runSourceOnceWithRetry();
                if (n == 0) {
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

    /** runSourceOnce with exponential-backoff retry on publish failure. */
    private int runSourceOnceWithRetry() throws InterruptedException {
        for (int attempt = 1; attempt <= maxRetries; attempt++) {
            int published = runSourceOnce();
            if (published > 0) {
                return published;
            }
            // publish returned 0 (all failed); backoff and retry
            long backoff = Math.min(10_000L, 1000L * (1L << (attempt - 1)));
            Thread.sleep(backoff);
        }
        return 0;
    }
}
