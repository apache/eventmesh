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

package org.apache.eventmesh.runtime.ingress;

import org.apache.eventmesh.api.SendCallback;
import org.apache.eventmesh.api.SendResult;
import org.apache.eventmesh.api.storage.BrokerAckToken;
import org.apache.eventmesh.api.storage.DispatchCursor;
import org.apache.eventmesh.api.storage.MeshStoragePlugin;
import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.contract.BrokerSettlement;
import org.apache.eventmesh.runtime.contract.PushChannel;
import org.apache.eventmesh.runtime.delivery.DeadLetterSink;
import org.apache.eventmesh.runtime.delivery.ReliableDispatcher;
import org.apache.eventmesh.runtime.metrics.LoadMeter;
import org.apache.eventmesh.runtime.metrics.UniMetrics;
import org.apache.eventmesh.runtime.metrics.UniTrace;
import org.apache.eventmesh.runtime.offset.OffsetStore;
import org.apache.eventmesh.runtime.push.BufferedEvent;
import org.apache.eventmesh.runtime.push.LongPollingChannel;
import org.apache.eventmesh.runtime.push.PushService;
import org.apache.eventmesh.runtime.ratelimit.RateLimit;
import org.apache.eventmesh.runtime.ratelimit.RateLimitSnapshotSink;
import org.apache.eventmesh.runtime.ratelimit.RateLimitedException;
import org.apache.eventmesh.runtime.ratelimit.TokenBucketRateLimiter;
import org.apache.eventmesh.runtime.subscription.CloudEventFilter;
import org.apache.eventmesh.runtime.subscription.DistributionMode;
import org.apache.eventmesh.runtime.subscription.Subscription;
import org.apache.eventmesh.runtime.subscription.SubscriptionManager;

import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicLong;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

import lombok.extern.slf4j.Slf4j;

/**
 * Facade that wires the uni-architecture layers into the end-to-end CloudEvents-over-MQ
 * flow (§6):
 * <pre>
 *   publish  ─▶ MeshStoragePlugin.send
 *   pullLoop ─▶ MeshStoragePlugin.poll ─▶ SubscriptionManager.targetsFor ─▶ ReliableDispatcher.deliver ─▶ PushService
 *   poll     ◀─ client long-polls PushService
 *   ack      ─▶ PushService.ack ─▶ ReliableDispatcher.ack ─▶ OffsetStore (offset advances only on ACK)
 * </pre>
 *
 * <p>This is the orchestration core; the actual HTTP endpoint wiring (§6 UniIngressHandler)
 * delegates here. Phase-1 thin storage adapter means {@code partition} is {@code -1} and the offset
 * is a per-topic monotonic logical counter until the native storage reimplementation supplies real
 * partition/offset (Phase 1 step 2).</p>
 */
@Slf4j
public class UniIngressService implements RateLimitSnapshotSink {

    private final MeshStoragePlugin storage;
    private final OffsetStore offsetStore;
    private final SubscriptionManager subscriptionManager;
    private final ReliableDispatcher dispatcher;
    private final PushService pushService;
    private volatile org.apache.eventmesh.runtime.cluster.ClusterCoordinator cluster;
    private volatile org.apache.eventmesh.runtime.cluster.PartitionOwnership partitionOwnership;
    /** Self-collected load metrics for session-distribution load balancing (§3). Null until wired. */
    private volatile LoadMeter loadMeter;

    /** Per-topic poll stats for the {@code poll_idle_ratio} gauge (§13.5.1). */
    private final ConcurrentHashMap<String, Long> pollCount = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, Long> pollEmptyCount = new ConcurrentHashMap<>();

    /**
     * Connector checkpoint store (remote side) — connector id → connector-specific offset marker
     * (§8.9). Durable/shared by default in production wiring; process-local until
     * {@link #withConnectorOffsetBackend} is called.
     */
    private volatile org.apache.eventmesh.runtime.offset.ConnectorOffsetBackend connectorOffsets =
        new org.apache.eventmesh.runtime.offset.InMemoryConnectorOffsetBackend();
    private final UniMetrics metrics;

    private final ConcurrentHashMap<String, PushChannel> channels = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, AtomicLong> topicOffsetSeq = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, CompletableFuture<CloudEvent>> pendingRequests = new ConcurrentHashMap<>();
    private final AtomicLong requestSeq = new AtomicLong();
    private final ConcurrentHashMap<String, TokenBucketRateLimiter> topicLimiters = new ConcurrentHashMap<>();
    private volatile Map<String, MetaBucket> metaLimiters = Map.of();

    /**
     * CloudEvents extension carrying the request's correlation id (§17).
     *
     * <p>Named without hyphens because the CloudEvents spec restricts extension attribute names to
     * lower-case ASCII letters and digits — the redesign doc's {@code x-em-correlation-id} spelling
     * is rejected by the SDK's name validation.</p>
     */
    public static final String EXT_CORRELATION_ID = "emcorrelationid";

    public UniIngressService(MeshStoragePlugin storage, OffsetStore offsetStore) {
        this(storage, offsetStore, new SubscriptionManager(), new PushService(),
            ReliableDispatcher.DEFAULT_ACK_TIMEOUT_MS, ReliableDispatcher.DEFAULT_MAX_ATTEMPTS,
            System::currentTimeMillis);
    }

    /**
     * Test-friendly constructor with an injectable clock and retry parameters.
     */
    public UniIngressService(MeshStoragePlugin storage, OffsetStore offsetStore,
        SubscriptionManager subscriptionManager, PushService pushService,
        long ackTimeoutMs, int maxAttempts, java.util.function.LongSupplier clock) {
        this.storage = storage;
        this.offsetStore = offsetStore;
        this.subscriptionManager = subscriptionManager;
        this.pushService = pushService;
        pushService.onPoll(subscriptionManager::heartbeatClient);
        this.metrics = new UniMetrics();
        this.dispatcher = new ReliableDispatcher(ackTimeoutMs, maxAttempts, clock, offsetStore, deadLetterSink(),
            metrics, ReliableDispatcher.DEFAULT_JITTER_RATIO);
        // #5433: recovered in-flight deliveries must land in the subscriber's poll buffer with
        // their original delivery ids, otherwise the client can never ACK them and the durable
        // pending ledger never drains. Set this before the first recover() pass and before
        // EventMeshApplication injects the RocksDB state store (which triggers another pass).
        this.dispatcher.withRecoveryChannel(this::channelFor);
        // #5449: when a delivery is retired to the DLQ, drop the ACK callback the push layer kept
        // for it. Otherwise the callback stays resolvable forever — a late subscriber ACK would
        // still "succeed" against a dead delivery, and the callback map grows with every
        // dead-lettered event.
        this.dispatcher.withRetiredDeliveryListener(pushService::removeCallback);
        // Sub-PR B: re-ACK any in-flight deliveries from a previous JVM so they do not become
        // orphans after a crash. Safe on first start (store is empty) and idempotent.
        this.dispatcher.recover();
    }

    // ---- connector offset (remote side, §8.9) ----

    /**
     * Install the durable/shared checkpoint backend (issue #5444). Called during bootstrap before
     * the admin server starts serving {@code /connector/offset}.
     */
    public void withConnectorOffsetBackend(org.apache.eventmesh.runtime.offset.ConnectorOffsetBackend backend) {
        if (backend != null) {
            this.connectorOffsets = backend;
        }
    }

    public org.apache.eventmesh.runtime.offset.ConnectorOffsetBackend connectorOffsetBackend() {
        return connectorOffsets;
    }

    /**
     * @return the stored checkpoint for {@code connectorId}, or {@code null} when it never
     *         checkpointed. Keys are connector ids, never topics: two connectors publishing into
     *         the same topic must not share a checkpoint (issue #5444).
     */
    public String getConnectorOffset(String connectorId) {
        return connectorOffsets.get(connectorId);
    }

    /**
     * @return {@code true} when the checkpoint reached the backing store
     */
    public boolean putConnectorOffset(String connectorId, String offset) {
        return connectorOffsets.put(connectorId, offset);
    }

    /** All connector checkpoints held by this Runtime, keyed by connector id. */
    public java.util.Map<String, String> listConnectorOffsets() {
        return connectorOffsets.all();
    }

    /**
     * Publish a CloudEvent to {@code topic} (persisted to MQ). Completes when the storage plugin
     * acknowledges the write.
     */
    public CompletableFuture<Void> publish(String topic, CloudEvent event) {
        if (!validateIdSegment(topic, "topic")) {
            CompletableFuture<Void> rejected = new CompletableFuture<>();
            rejected.completeExceptionally(
                new IllegalArgumentException("invalid topic: " + describeRejected(topic)));
            return rejected;
        }
        if (loadMeter != null && event.getData() != null) {
            loadMeter.recordInflow(event.getData().toBytes().length);
        }
        CompletableFuture<Void> future = new CompletableFuture<>();
        TokenBucketRateLimiter limiter = topicLimiter(topic);
        if (limiter != null && !limiter.tryAcquire()) {
            metrics.incRateLimited();
            future.completeExceptionally(new RateLimitedException(topic));
            return future;
        }
        try {
            // Ingress boundary: CloudEvent (the public/external format) → EventMeshFrame (the internal
            // wire unit). From here on the event is a Frame internally; egress converts back to the
            // client's protocol (CloudEvents / MeshMessage) at the delivery boundary.
            org.apache.eventmesh.common.wire.EventMeshFrame frame =
                org.apache.eventmesh.common.wire.EventMeshFrame.fromCloudEvent(event);
            storage.send(topic, frame, new SendCallback() {
                @Override
                public void onSuccess(SendResult sendResult) {
                    metrics.incPublish();
                    UniTrace.end(UniTrace.startPublish(topic, event));
                    future.complete(null);
                }

                @Override
                public void onException(org.apache.eventmesh.api.exception.OnExceptionContext context) {
                    metrics.incPublishFailed();
                    future.completeExceptionally(context.getException());
                }
            });
        } catch (Exception e) {
            metrics.incPublishFailed();
            future.completeExceptionally(e);
        }
        return future;
    }

    /**
     * Publish an already-internal {@link org.apache.eventmesh.common.wire.EventMeshFrame} (no
     * CloudEvent→Frame boundary conversion — the caller built the frame directly, e.g. the legacy
     * MeshMessage TCP path via {@code MeshMessageFrameCodec}). Completes when storage acks the write.
     */
    public CompletableFuture<Void> publish(String topic, org.apache.eventmesh.common.wire.EventMeshFrame frame) {
        if (!validateIdSegment(topic, "topic")) {
            CompletableFuture<Void> rejected = new CompletableFuture<>();
            rejected.completeExceptionally(
                new IllegalArgumentException("invalid topic: " + describeRejected(topic)));
            return rejected;
        }
        if (loadMeter != null && frame.data() != null) {
            loadMeter.recordInflow(frame.data().length);
        }
        CompletableFuture<Void> future = new CompletableFuture<>();
        TokenBucketRateLimiter limiter = topicLimiter(topic);
        if (limiter != null && !limiter.tryAcquire()) {
            metrics.incRateLimited();
            future.completeExceptionally(new RateLimitedException(topic));
            return future;
        }
        try {
            storage.send(topic, frame, new SendCallback() {
                @Override
                public void onSuccess(SendResult sendResult) {
                    metrics.incPublish();
                    future.complete(null);
                }

                @Override
                public void onException(org.apache.eventmesh.api.exception.OnExceptionContext context) {
                    metrics.incPublishFailed();
                    future.completeExceptionally(context.getException());
                }
            });
        } catch (Exception e) {
            metrics.incPublishFailed();
            future.completeExceptionally(e);
        }
        return future;
    }

    /**
     * Publish a batch of CloudEvents to {@code topic} (§13.7.3). Completes when all are persisted.
     * The storage plugin's own batching (e.g. Kafka producer accumulator) amortises the per-event
     * RTT; this layer fans out the per-event futures and joins them.
     */
    public CompletableFuture<Void> publishBatch(String topic, java.util.List<CloudEvent> events) {
        if (events == null || events.isEmpty()) {
            return CompletableFuture.completedFuture(null);
        }
        CompletableFuture<?>[] futures = events.stream()
            .map(e -> publish(topic, e))
            .toArray(CompletableFuture[]::new);
        return CompletableFuture.allOf(futures);
    }

    /**
     * Primary ingress entry for a batch of internal EventMeshFrames (#5299). The HTTP path uses
     * {@code FrameAdaptors.get("cloudevents").toFrame(body)} per event then calls this method; the
     * CloudEvent-typed {@link #publishBatch(String, java.util.List)} is preserved for binary
     * compatibility with the TCP bridge and any out-of-tree caller.
     */
    public CompletableFuture<Void> publishBatchFrames(String topic, java.util.List<EventMeshFrame> frames) {
        if (frames == null || frames.isEmpty()) {
            return CompletableFuture.completedFuture(null);
        }
        CompletableFuture<?>[] futures = frames.stream()
            .map(f -> publish(topic, f))
            .toArray(CompletableFuture[]::new);
        return CompletableFuture.allOf(futures);
    }

    /**
     * #5485: per-event batch result. The HTTP batch endpoint answers 202 only when every element
     * landed; on partial failure it answers 502 (docs/feature/client-java.md "batch publish"
     * contract) with one result entry per event so the client knows exactly which ids to retry.
     *
     * @return a future completed with one entry per frame (null error = that element succeeded)
     */
    public CompletableFuture<java.util.List<String>> publishBatchFramesDetailed(
        String topic, java.util.List<EventMeshFrame> frames) {
        if (frames == null || frames.isEmpty()) {
            return CompletableFuture.completedFuture(java.util.Collections.emptyList());
        }
        @SuppressWarnings("unchecked")
        CompletableFuture<String>[] futures = frames.stream()
            .map(f -> publish(topic, f)
                .handle((v, err) -> err == null ? null : err.toString()))
            .toArray(CompletableFuture[]::new);
        return CompletableFuture.allOf(futures).handle((v, aggregateErr) -> {
            java.util.List<String> results = new java.util.ArrayList<>(futures.length);
            for (CompletableFuture<String> f : futures) {
                results.add(f.isDone() && !f.isCompletedExceptionally() ? f.join() : "pending");
            }
            return results;
        });
    }

    /**
     * Register a custom push channel for a client (e.g. a WebHook URL for legacy HTTP webhook-push
     * subscribers, or a {@code TcpPushChannel} for legacy TCP clients). Overrides the default
     * long-polling channel for this {@code clientId} on subsequent dispatches.
     */
    public void registerChannel(String clientId, PushChannel channel) {
        pushService.registerPushChannel(clientId);
        channels.put(clientId, channel);
    }

    private record MetaBucket(RateLimit rule, TokenBucketRateLimiter limiter) {
    }

    @Override
    public synchronized void replaceMetaRateLimits(Map<String, RateLimit> snapshot) {
        Map<String, MetaBucket> next = new HashMap<>();
        snapshot.forEach((topic, rule) -> {
            MetaBucket current = metaLimiters.get(topic);
            next.put(topic, current != null && current.rule().equals(rule) ? current
                : new MetaBucket(rule, new TokenBucketRateLimiter(rule.capacity(), rule.rate())));
        });
        metaLimiters = Map.copyOf(next);
    }

    private TokenBucketRateLimiter topicLimiter(String topic) {
        MetaBucket bucket = metaLimiters.get(topic);
        return bucket == null ? topicLimiters.get(topic) : bucket.limiter();
    }

    /**
     * Configure a per-topic rate limit (§6.6). Subsequent publishes above {@code permitsPerSecond}
     * (burst {@code capacity}) fail the publish future with {@link RateLimitedException}.
     */
    public void setTopicRateLimit(String topic, long capacity, double permitsPerSecond) {
        topicLimiters.put(topic, new TokenBucketRateLimiter(capacity, permitsPerSecond));
    }

    /**
     * Register a subscription. The subscriber retrieves events via {@link #poll}.
     *
     * @return the subscription id
     */
    public String subscribe(String topic, String clientId, DistributionMode mode, CloudEventFilter filter) {
        return subscribe(topic, clientId, mode, filter, null);
    }

    public String subscribe(String topic, String clientId, DistributionMode mode, CloudEventFilter filter,
        Runnable onRemove) {
        // #5481: the state stores key on topic/clientId — reject characters that the legacy
        // encodings could not represent safely (the V2 encodings are lossless, but admission
        // keeps the id space sane and catches accidental separators early).
        if (!validateIdSegment(topic, "topic") || !validateIdSegment(clientId, "clientId")
                || OffsetStore.MQ_CURSOR_CLIENT.equals(clientId)) {
            throw new IllegalArgumentException("invalid topic or clientId: "
                + describeRejected(topic) + " / " + describeRejected(clientId));
        }
        String filterSpec = cluster != null && mode == DistributionMode.MULTICAST && filter != null
            ? filter.clusterSpec() : null;
        pushService.register(clientId);
        String subId = subscriptionManager.subscribe(topic, clientId, mode, filter, event -> {
            // No-op: the reliability layer (ReliableDispatcher) owns delivery, not this fire-and-
            // forget callback. Kept to satisfy the SubscriptionManager handler contract.
        }, onRemove);
        // §13.2: when clustered, also register cluster-wide so other instances can route events
        // for this subscriber here (via ClusterCoordinator → HttpForwarder /internal/forward).
        // Without this the HTTP /events/subscribe path is local-only and a publish on a peer
        // never reaches this subscriber.
        if (cluster != null) {
            try {
                cluster.subscribe(topic, clientId, mode, filterSpec);
            } catch (RuntimeException failure) {
                subscriptionManager.unsubscribe(subId);
                throw failure;
            }
        }
        return subId;
    }

    /**
     * Remove a subscription.
     */
    public boolean unsubscribe(String subscriptionId) {
        // Resolve topic + clientId before removing so a clustered subscription can be deregistered
        // cluster-wide (the coordinator's unsubscribe is keyed by topic+clientId, not subId).
        org.apache.eventmesh.runtime.subscription.Subscription sub = subscriptionManager.getSubscription(subscriptionId);
        boolean removed = subscriptionManager.unsubscribe(subscriptionId);
        if (removed && cluster != null && sub != null) {
            cluster.unsubscribe(sub.getTopic(), sub.getClientId());
        }
        return removed;
    }

    /** Remove one client's subscription to one topic (HTTP /events/unsubscribe with {clientId, topic}). */
    public boolean unsubscribe(String topic, String clientId) {
        boolean removed = subscriptionManager.unsubscribe(topic, clientId);
        if (removed && cluster != null) {
            cluster.unsubscribe(topic, clientId);
        }
        return removed;
    }

    /** Remove ALL subscriptions for a client (HTTP /events/unsubscribe with {clientId} only).
     *  Propagates cluster-wide + frees the PushService buffer. */
    public int unsubscribeByClient(String clientId) {
        java.util.Set<String> topics = subscriptionManager.topicsForClient(clientId);
        final int removed = subscriptionManager.unsubscribeByClient(clientId);
        pushService.removeClient(clientId);
        // #5698: drop the push channel with the subscription. Leaving it behind made a later
        // long-poll subscription for the same clientId dispatch into the dead channel.
        channels.remove(clientId);
        if (cluster != null) {
            for (String topic : topics) {
                cluster.unsubscribe(topic, clientId);
            }
        }
        return removed;
    }

    /**
     * Drop every subscription this instance holds (local + cluster-wide). Called on graceful
     * shutdown so the instance leaves no ghost entries behind in the shared MetaStore.
     *
     * <p>Why this must exist: cluster subscriptions live in the shared Meta
     * ({@code /em/subs/<topic>/<clientId>}) and every instance mirrors that prefix. A client that
     * goes away without deregistering leaves its entry behind, and with nacos-client 2.1.1 a
     * <b>foreign</b> client's {@code deregisterInstance} is silently ignored by the server (only
     * the registering client may remove its own ephemeral instance) — so nothing else can clean
     * the entry up later. A ghost entry keeps the dead instance in every peer's
     * {@link org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore}, so peers keep
     * forwarding events to a dead URL and keep pulling/assigning partitions for a dead topic.
     * Deregistering here — from the instance's OWN client, before it exits — is the only reliable
     * cleanup.</p>
     *
     * @return number of local subscriptions dropped
     */
    public int dropAllClusterSubscriptions() {
        // Snapshot the client ids first: unsubscribeByClient mutates the manager while we iterate.
        java.util.Set<String> clientIds = new java.util.HashSet<>();
        for (String topic : subscriptionManager.activeTopics()) {
            for (org.apache.eventmesh.runtime.subscription.Subscription sub : subscriptionManager.activeSubscriptions(topic)) {
                clientIds.add(sub.getClientId());
            }
        }
        int removed = 0;
        for (String clientId : clientIds) {
            removed += unsubscribeByClient(clientId);
        }
        if (!clientIds.isEmpty()) {
            log.info("dropped {} cluster subscription(s) for {} client(s) on shutdown",
                removed, clientIds.size());
        }
        return removed;
    }

    /**
     * Pump: pull a batch from storage, route to each target subscriber via the reliability layer.
     *
     * @return number of events pulled
     */
    public int pullAndDispatch(String topic, int maxEvents, long timeoutMs) {
        pollCount.merge(topic, 1L, Long::sum);
        // Multi-instance (§13.2.3): poll only the partitions this instance owns. Single-instance
        // (no ownership) or unknown partition count → poll the whole topic (partition -1).
        java.util.List<Integer> owned = partitionOwnership == null ? null : partitionOwnership.ownedPartitions(topic);
        int total;
        if (owned == null) {
            // #5360: no ownership view (single-instance / LOCAL_STICKY_PULL) -> poll all.
            // In PARTITION_OWNED_PULL the runtime always installs the ownership view at boot
            // (#5359), so a null here means single-instance — poll-all is the documented mode.
            total = pullAndDispatchPartition(topic, -1, maxEvents, timeoutMs);
        } else if (owned.isEmpty()) {
            total = 0; // owns none -> do not poll (avoids duplicate with the real owners)
        } else {
            total = 0;
            for (int p : owned) {
                total += pullAndDispatchPartition(topic, p, maxEvents, timeoutMs);
            }
        }
        if (total == 0) {
            pollEmptyCount.merge(topic, 1L, Long::sum);
        }
        return total;
    }

    private int pullAndDispatchPartition(String topic, int partition, int maxEvents, long timeoutMs) {
        // Pull EventMeshFrames (internal wire); dispatch each as a Frame through the internal
        // pipeline (filter/dispatcher/egress all carry Frame now; egress converts to the client's
        // protocol at the wire boundary).
        List<org.apache.eventmesh.common.wire.EventMeshFrame> frames = storage.poll(topic, partition, -1, maxEvents, timeoutMs);
        if (frames == null || frames.isEmpty()) {
            return 0;
        }
        long start = System.nanoTime();
        for (org.apache.eventmesh.common.wire.EventMeshFrame f : frames) {
            if (isExpired(f)) {
                // §13.3.4 TTL: drop expired events instead of dispatching.
                log.debug("dropping expired event {} on topic {} (emttl elapsed)", f.attributes().get("id"), topic);
                continue;
            }
            io.opentelemetry.api.trace.Span dispatchSpan = UniTrace.startDispatch(topic, f);
            BrokerAckToken popKey = BrokerAckToken.fromAttributes(f.attributes()).orElse(null);
            if (cluster != null) {
                // Multi-instance: route via the cluster coordinator (local vs cross-instance forward).
                if (popKey == null) {
                    cluster.dispatch(topic, f, target -> {
                        dispatcher.forward(topic, partition, f, target.getClientId());
                        return true;
                    });
                } else {
                    var outcome = cluster.dispatchPopWithResult(topic, f,
                        (clientId, settlement) -> {
                            if (!deliverLocal(topic, clientId, f, settlement)) {
                                // #5701: the target no longer exists locally — count it as settled
                                // so the batch's POP token is not held open by a dead target.
                                settlement.acknowledge();
                            }
                        },
                        () -> storage.acknowledgeBroker(topic, popKey),
                        () -> storage.releaseBrokerToken(topic, popKey));
                    if (outcome == org.apache.eventmesh.runtime.cluster.ClusterCoordinator.PopResult.FILTERED) {
                        metrics.incPopWithoutTargets();
                    } else if (outcome == org.apache.eventmesh.runtime.cluster.ClusterCoordinator.PopResult.DEFERRED) {
                        metrics.incPopDeferred();
                        storage.releaseBrokerToken(topic, popKey);
                    }
                }
            } else {
                DispatchCursor offset = new DispatchCursor(nextOffset(topic));
                List<Subscription> targets = subscriptionManager.targetsFor(topic, f);
                if (popKey != null && !targets.isEmpty()) {
                    BrokerSettlement settlement = popBatchSettlement(storage, topic, popKey, targets.size());
                    for (Subscription target : targets) {
                        dispatcher.deliver(topic, partition, offset, f, target.getClientId(),
                            channelFor(target.getClientId()), null, settlement);
                    }
                } else {
                    for (Subscription target : targets) {
                        dispatcher.deliver(topic, partition, offset, f, target.getClientId(),
                            channelFor(target.getClientId()), null);
                    }
                    if (popKey != null) {
                        // #5701: no local target can preserve the message — release the token so
                        // the broker can redeliver instead of holding it until its invisible time.
                        storage.releaseBrokerToken(topic, popKey);
                    }
                }
            }
            UniTrace.end(dispatchSpan);
        }
        metrics.addDispatchLatencyNanos(System.nanoTime() - start);
        metrics.incDispatched(frames.size());
        return frames.size();
    }

    /**
     * TTL expiry check (§13.3.4): an event with an {@code emttl} attribute (ms) and a {@code time}
     * is expired when {@code now > time + emttl}. Events without either field never expire. Reads the
     * attributes off the internal EventMeshFrame (emttl/time are preserved in its KV section).
     */
    private boolean isExpired(org.apache.eventmesh.common.wire.EventMeshFrame event) {
        String ttl = event.attributes().get("emttl");
        String time = event.attributes().get("time");
        if (ttl == null || time == null) {
            return false;
        }
        try {
            long ttlMs = Long.parseLong(ttl);
            long eventTime = java.time.OffsetDateTime.parse(time).toInstant().toEpochMilli();
            return System.currentTimeMillis() > eventTime + ttlMs;
        } catch (NumberFormatException | java.time.format.DateTimeParseException e) {
            return false;
        }
    }

    /**
     * Local delivery for one subscriber — handed to the reliability layer + the subscriber's push
     * channel. Exposed so a {@link org.apache.eventmesh.runtime.cluster.ClusterCoordinator} can route
     * same-instance targets here while forwarding remote ones.
     *
     * <p>#5453: returns {@code false} for a {@code clientId} this instance does not know. It used to
     * create a channel on demand and unconditionally answer {@code true}, so the
     * {@code 404 no such client} branch of {@code POST /internal/forward} was unreachable and any
     * caller could inject a frame into a buffer it had just created for a foreign client id.</p>
     */
    public boolean deliverLocal(String topic, String clientId, org.apache.eventmesh.common.wire.EventMeshFrame event) {
        return deliverLocal(topic, clientId, event, (Runnable) null);
    }

    public boolean deliverLocal(String topic, String clientId, EventMeshFrame event, Runnable onAck) {
        if (!hasLocalClient(clientId)) {
            log.warn("deliverLocal rejected: no local client {} on topic {}", clientId, topic);
            return false;
        }
        DispatchCursor offset = new DispatchCursor(nextOffset(topic));
        dispatcher.deliver(topic, -1, offset, event, clientId, channelFor(clientId), onAck);
        return true;
    }

    /**
     * #5701: local delivery whose broker POP token is settled through {@code settlement} when the
     * delivery leaves the retry loop (client ACK, confirmed DLQ copy, or an abandoned delivery).
     */
    public boolean deliverLocal(String topic, String clientId, EventMeshFrame event, BrokerSettlement settlement) {
        if (!hasLocalClient(clientId)) {
            log.warn("deliverLocal rejected: no local client {} on topic {}", clientId, topic);
            return false;
        }
        DispatchCursor offset = new DispatchCursor(nextOffset(topic));
        dispatcher.deliver(topic, -1, offset, event, clientId, channelFor(clientId), null, settlement);
        return true;
    }

    /**
     * #5701: settlement shared by every delivery of one POP batch: the broker token is
     * acknowledged once all targets settled with the message preserved, or released if any target
     * could not preserve it (its DLQ copy could not be written).
     */
    private static BrokerSettlement popBatchSettlement(MeshStoragePlugin storage, String topic,
        BrokerAckToken popKey, int targets) {
        java.util.concurrent.atomic.AtomicInteger pending = new java.util.concurrent.atomic.AtomicInteger(targets);
        java.util.concurrent.atomic.AtomicBoolean abandoned = new java.util.concurrent.atomic.AtomicBoolean();
        return new BrokerSettlement() {

            @Override
            public void acknowledge() {
                settle(false);
            }

            @Override
            public void release() {
                settle(true);
            }

            private void settle(boolean release) {
                if (release) {
                    abandoned.set(true);
                }
                if (pending.decrementAndGet() == 0) {
                    if (abandoned.get()) {
                        storage.releaseBrokerToken(topic, popKey);
                    } else {
                        storage.acknowledgeBroker(topic, popKey);
                    }
                }
            }
        };
    }

    public boolean acceptForward(String topic, String clientId, EventMeshFrame event, String handoffId) {
        if (!subscriptionManager.topicsForClient(clientId).contains(topic)) {
            return false;
        }
        EventMeshFrame localFrame = event.withAttribute("emmqpartition", null).withAttribute("emmqoffset", null);
        dispatcher.acceptForward(handoffId, topic, nextOffset(topic), localFrame, clientId, channelFor(clientId));
        return true;
    }

    /**
     * #5453: does this instance hold any state for {@code clientId} — a subscription, a registered
     * push channel, or a push buffer? Used to fail closed on delivery injection for unknown clients.
     */
    public boolean hasLocalClient(String clientId) {
        if (clientId == null || clientId.isEmpty()) {
            return false;
        }
        return channels.containsKey(clientId)
            || pushService.clientIds().contains(clientId)
            || !subscriptionManager.topicsForClient(clientId).isEmpty();
    }

    /**
     * Enable multi-instance coordination: when set, {@link #pullAndDispatch} routes each event
     * through the cluster coordinator (local targets via {@link #deliverLocal}, remote via forward).
     */
    public void withCluster(org.apache.eventmesh.runtime.cluster.ClusterCoordinator cluster) {
        this.cluster = cluster;
        if (cluster != null) {
            dispatcher.withForwardResolver(cluster::forwardChannel);
        }
    }

    /**
     * Topics this instance should pull and partition-assign: local active topics UNION cluster-wide
     * topics (topics with a remote subscriber discovered via the Meta watch). Without the cluster
     * half, an instance with no local subscriber for a topic never pulls it, so messages on its
     * partitions can't be forwarded to the remote subscriber (multi-instance message loss). Returns
     * local-only when not clustered. Both {@code UniRuntime.pullLoop} and {@code PartitionOwnership}'s
     * topic source use this so the pull set and the assignment set stay consistent (otherwise an
     * unassigned cluster topic would degrade to poll-all and duplicate).
     */
    public java.util.Set<String> activeTopicsClustered() {
        java.util.Set<String> topics = new java.util.HashSet<>(getSubscriptionManager().activeTopics());
        if (cluster != null) {
            topics.addAll(cluster.subscriptionTopics());
        }
        return topics;
    }

    // ===================== Lite Topic (RIP-83, 5.x-only) =====================
    // Lite topic ops are exposed only when the storage plugin implements LiteTopicCapable; otherwise
    // they fail fast (UnsupportedOperationException). The HTTP layer (/events/lite/*) delegates here.

    /**
     * Publish one CloudEvent to a lite topic (parentTopic, liteTopic). The storage plugin routes it
     * into the lite topic's LMQ. Requires a {@link org.apache.eventmesh.api.storage.LiteTopicCapable}
     * storage (the 5.x plugin); 4.x/kafka/standalone storages throw.
     */
    public CompletableFuture<Void> publishLite(String parentTopic, String liteTopic, CloudEvent event) {
        CompletableFuture<Void> future = new CompletableFuture<>();
        if (!(storage instanceof org.apache.eventmesh.api.storage.LiteTopicCapable)) {
            future.completeExceptionally(new UnsupportedOperationException("storage does not support lite topic"));
            return future;
        }
        try {
            // Boundary: CloudEvent → EventMeshFrame (internal wire unit).
            org.apache.eventmesh.common.wire.EventMeshFrame frame =
                org.apache.eventmesh.common.wire.EventMeshFrame.fromCloudEvent(event);
            ((org.apache.eventmesh.api.storage.LiteTopicCapable) storage).sendLite(parentTopic, liteTopic, frame,
                new SendCallback() {
                    @Override
                    public void onSuccess(SendResult sendResult) {
                        future.complete(null);
                    }

                    @Override
                    public void onException(org.apache.eventmesh.api.exception.OnExceptionContext context) {
                        future.completeExceptionally(context.getException());
                    }
                });
        } catch (Exception e) {
            future.completeExceptionally(e);
        }
        return future;
    }

    /**
     * Primary lite ingress: publish a single internal EventMeshFrame to a lite topic (LMQ) (#5299).
     * The HTTP path uses {@code FrameAdaptors.get("cloudevents").toFrame(body)} then calls this
     * method; no further CloudEvent touches runtime state.
     */
    public CompletableFuture<Void> publishLiteFrame(String parentTopic, String liteTopic, EventMeshFrame frame) {
        CompletableFuture<Void> future = new CompletableFuture<>();
        if (!(storage instanceof org.apache.eventmesh.api.storage.LiteTopicCapable)) {
            future.completeExceptionally(new UnsupportedOperationException("storage does not support lite topic"));
            return future;
        }
        if (loadMeter != null && frame.data() != null) {
            loadMeter.recordInflow(frame.data().length);
        }
        try {
            ((org.apache.eventmesh.api.storage.LiteTopicCapable) storage).sendLite(parentTopic, liteTopic, frame,
                new SendCallback() {
                    @Override
                    public void onSuccess(SendResult sendResult) {
                        future.complete(null);
                    }

                    @Override
                    public void onException(org.apache.eventmesh.api.exception.OnExceptionContext context) {
                        future.completeExceptionally(context.getException());
                    }
                });
        } catch (Exception e) {
            future.completeExceptionally(e);
        }
        return future;
    }

    /**
     * Pull a batch of CloudEvents from a lite topic (direct pull from the LMQ; no deliveryId / no
     * EventMesh reliability layer — the lite consumer self-manages offset in the storage plugin).
     * Frames pulled from the LMQ are decoded back to CloudEvents at this boundary. Empty list if lite
     * is not supported.
     */
    public List<CloudEvent> pollLite(String parentTopic, String liteTopic, int maxEvents, long timeoutMs) {
        if (!(storage instanceof org.apache.eventmesh.api.storage.LiteTopicCapable)) {
            return java.util.Collections.emptyList();
        }
        java.util.List<CloudEvent> out = new java.util.ArrayList<>();
        for (org.apache.eventmesh.common.wire.EventMeshFrame f
            : ((org.apache.eventmesh.api.storage.LiteTopicCapable) storage).pullLite(parentTopic, liteTopic, maxEvents, timeoutMs)) {
            out.add(f.toCloudEvent());
        }
        return out;
    }

    /**
     * Primary lite poll: drain a batch of internal EventMeshFrames from the LMQ (#5299). The
     * egress boundary (CloudEventsFrameAdaptor) converts back to CloudEvents JSON for the HTTP
     * response body. Returns an empty list if the storage does not support lite topics.
     */
    public List<EventMeshFrame> pollLiteFrames(String parentTopic, String liteTopic, int maxEvents, long timeoutMs) {
        if (!(storage instanceof org.apache.eventmesh.api.storage.LiteTopicCapable)) {
            return java.util.Collections.emptyList();
        }
        return ((org.apache.eventmesh.api.storage.LiteTopicCapable) storage)
            .pullLite(parentTopic, liteTopic, maxEvents, timeoutMs);
    }

    /**
     * Publish a pre-encoded EventMeshFrame byte payload to a lite topic (the internal streaming wire
     * path — SessionRouter publishes frame bytes). The payload IS an encoded EventMeshFrame; decode
     * to the Frame object the SPI now expects.
     */
    public CompletableFuture<Void> publishLiteBytes(String parentTopic, String liteTopic, byte[] payload) {
        if (loadMeter != null) {
            loadMeter.recordInflow(payload.length);
        }
        CompletableFuture<Void> future = new CompletableFuture<>();
        if (!(storage instanceof org.apache.eventmesh.api.storage.LiteTopicCapable)) {
            future.completeExceptionally(new UnsupportedOperationException("storage does not support lite topic"));
            return future;
        }
        try {
            org.apache.eventmesh.common.wire.EventMeshFrame frame = org.apache.eventmesh.common.wire.EventMeshFrame.decode(payload);
            ((org.apache.eventmesh.api.storage.LiteTopicCapable) storage).sendLite(parentTopic, liteTopic, frame,
                new SendCallback() {
                    @Override
                    public void onSuccess(SendResult sendResult) {
                        future.complete(null);
                    }

                    @Override
                    public void onException(org.apache.eventmesh.api.exception.OnExceptionContext context) {
                        future.completeExceptionally(context.getException());
                    }
                });
        } catch (Exception e) {
            future.completeExceptionally(e);
        }
        return future;
    }

    /**
     * Pull a batch of pre-encoded EventMeshFrame byte payloads from a lite topic (the byte counterpart
     * of {@link #pollLite}, for the internal streaming wire). Each entry is an encoded frame.
     * Empty list if lite is not supported.
     */
    public List<byte[]> pollLiteBytes(String parentTopic, String liteTopic, int maxEvents, long timeoutMs) {
        if (!(storage instanceof org.apache.eventmesh.api.storage.LiteTopicCapable)) {
            return java.util.Collections.emptyList();
        }
        java.util.List<byte[]> out = new java.util.ArrayList<>();
        for (org.apache.eventmesh.common.wire.EventMeshFrame f
            : ((org.apache.eventmesh.api.storage.LiteTopicCapable) storage).pullLite(parentTopic, liteTopic, maxEvents, timeoutMs)) {
            out.add(f.encode());
        }
        return out;
    }

    /**
     * Ensure {@code parentTopic} is lite-capable and declare {@code liteTopic} under it. Throws if the
     * storage does not support lite.
     */
    public void createLiteTopic(String parentTopic, String liteTopic) throws Exception {
        if (!(storage instanceof org.apache.eventmesh.api.storage.LiteTopicCapable)) {
            throw new UnsupportedOperationException("storage does not support lite topic");
        }
        ((org.apache.eventmesh.api.storage.LiteTopicCapable) storage).createLiteTopic(parentTopic, liteTopic);
    }

    /**
     * Ensure {@code parentTopic} is lite-capable with the given {@code queueCount} and declare
     * {@code liteTopic} under it. Use {@code queueCount=1} for strict in-order delivery (e.g. a
     * streaming-call response channel). Throws if the storage does not support lite.
     */
    public void createLiteTopic(String parentTopic, String liteTopic, int queueCount) throws Exception {
        if (!(storage instanceof org.apache.eventmesh.api.storage.LiteTopicCapable)) {
            throw new UnsupportedOperationException("storage does not support lite topic");
        }
        ((org.apache.eventmesh.api.storage.LiteTopicCapable) storage).createLiteTopic(parentTopic, liteTopic, queueCount);
    }

    /**
     * @return true iff the storage plugin implements {@link org.apache.eventmesh.api.storage.LiteTopicCapable}.
     */
    public boolean isLiteCapable() {
        return storage instanceof org.apache.eventmesh.api.storage.LiteTopicCapable;
    }

    /**
     * Enable multi-instance partition ownership (§13.2.3): when set, {@link #pullAndDispatch} polls
     * only this instance's owned partitions instead of the whole topic.
     */
    /** The reliability dispatcher (boot wiring injects durable stores into it, #5378). */
    public org.apache.eventmesh.runtime.delivery.ReliableDispatcher dispatcher() {
        return dispatcher;
    }

    /** The installed ownership view, or null before {@link #withPartitionOwnership} (#5377). */
    public org.apache.eventmesh.runtime.cluster.PartitionOwnership partitionOwnership() {
        return partitionOwnership;
    }

    public void withPartitionOwnership(org.apache.eventmesh.runtime.cluster.PartitionOwnership ownership) {
        this.partitionOwnership = ownership;
        // #5360: propagate the ownership view to the dispatcher so a fenced owner cannot write
        // offsets / ACK the broker after takeover. Guard semantics: still owning (topic, partition)
        // per the CURRENT ownership snapshot — a partition that left our owned set fails the test.
        dispatcher.withOwnershipGuard((topic, partition) -> {
            java.util.List<Integer> owned = ownership.ownedPartitions(topic);
            return owned != null && owned.contains(partition);
        });
    }

    /** Wire the load meter; ingress/egress points call its record* methods. */
    public void withLoadMeter(LoadMeter loadMeter) {
        this.loadMeter = loadMeter;
    }

    /**
     * @return the wired load meter, or null if not configured (single-instance / tests).
     */
    public LoadMeter loadMeter() {
        return loadMeter;
    }

    /**
     * Subscriber long-polls its buffered deliveries.
     */
    public List<BufferedEvent> poll(String clientId, int maxEvents, long timeoutMs) {
        return pushService.poll(clientId, maxEvents, timeoutMs);
    }

    /**
     * Subscriber acknowledges a delivery — the offset advances only on ACK (at-least-once).
     */
    public boolean ack(String deliveryId) {
        return pushService.ack(deliveryId);
    }

    /**
     * Subscriber negatively acknowledges a delivery (#5482): the delivery is not dropped — it
     * is retried with backoff (and eventually dead-lettered) by the reliability layer. Used by
     * subscribers that cannot currently process an event (e.g. no callback is registered yet)
     * instead of silently acking it away.
     *
     * @param deliveryId the delivery to nack
     * @param reason     the reason for the negative acknowledgement (logged by the dispatcher)
     * @return {@code true} when the delivery was known and nacked
     */
    public boolean nack(String deliveryId, Throwable reason) {
        return pushService.nack(deliveryId, reason);
    }

    /**
     * #5453: the client an in-flight delivery belongs to, or {@code null} when the delivery is
     * unknown here. The HTTP ACK edge compares it with the caller's client id so a third party
     * cannot complete (and thereby silently drop) another client's delivery.
     */
    public String deliveryOwner(String deliveryId) {
        return dispatcher.clientOf(deliveryId);
    }

    /**
     * Drive retry / DLQ. Call periodically from a scheduler.
     *
     * <p>#5481: scheduled via {@code ScheduledExecutorService.scheduleAtFixedRate}, whose contract
     * silently CANCELS all later executions after the first thrown exception — one failing tick
     * used to stop retries and DLQ forever (no error, no log). This entry point now catches
     * {@code Throwable}, logs, counts the failure, and returns {@code -1} so the periodic task
     * keeps running. Direct callers that want the raw behavior still have
     * {@link #dispatcherTickUnchecked()}.</p>
     */
    public int dispatcherTick() {
        try {
            return dispatcher.tick();
        } catch (Throwable t) {
            tickFailures.incrementAndGet();
            log.warn("dispatcher tick failed (failures={}) — later ticks continue",
                tickFailures.get(), t);
            return -1;
        }
    }

    /** #5481: the unwrapped {@link #dispatcherTick()} — for tests / direct callers. */
    public int dispatcherTickUnchecked() {
        return dispatcher.tick();
    }

    /** #5481: cumulative dispatcher-tick failures (the scheduler silently swallowing them). */
    private final java.util.concurrent.atomic.AtomicLong tickFailures =
        new java.util.concurrent.atomic.AtomicLong();

    /** #5481: diagnostic counter of tick failures. */
    public long dispatcherTickFailures() {
        return tickFailures.get();
    }

    /**
     * #5481: admission check for topic/clientId segments. These ids become RocksDB keys and
     * pipe-encoded record fields in the state stores; the V2 encodings are lossless, but the
     * characters below are still rejected so that (a) pre-upgrade stores on mixed-version
     * clusters never see an unrepresentable id, and (b) an accidental separator or control
     * character fails fast at the API edge instead of corrupting a persisted record.
     *
     * <p>Allowed: any printable non-ISO-control Unicode character except {@code |} and {@code #},
     * length 1..255, no leading/trailing whitespace.</p>
     */
    static boolean validateIdSegment(String s, String what) {
        if (s == null || s.isEmpty() || s.length() > 255) {
            return false;
        }
        if (s.charAt(0) == ' ' || s.charAt(s.length() - 1) == ' ') {
            return false;
        }
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            if (c == '|' || c == '#' || c < 0x20 || c == 0x7F) {
                return false;
            }
        }
        return true;
    }

    /** #5481: short, log-safe description of a rejected id (never dumps the raw value). */
    static String describeRejected(String s) {
        if (s == null) {
            return "null";
        }
        return "len=" + s.length() + (s.isEmpty() ? " (empty)" : "");
    }

    /**
     * Operational metrics counters (publish/dispatch/ack/retry/DLQ). The dispatcher and ingress
     * share one instance.
     */
    public UniMetrics getMetrics() {
        return metrics;
    }

    // Accessors for the admin facade (Phase 7.5). The service is the single owner of these
    // collaborators; exposing them avoids reconstructing them out of band.
    public SubscriptionManager getSubscriptionManager() {
        return subscriptionManager;
    }

    public PushService getPushService() {
        return pushService;
    }

    public ReliableDispatcher getDispatcher() {
        return dispatcher;
    }

    /**
     * @return the multi-instance partition ownership (null when clustering is disabled).
     */
    public org.apache.eventmesh.runtime.cluster.PartitionOwnership getPartitionOwnership() {
        return partitionOwnership;
    }

    /**
     * Stale-poll cleanup (§13.6.5): evict clients that haven't polled within {@code thresholdMs} —
     * drops their subscriptions and push buffer so zombie subscriptions don't leak.
     *
     * <p>Eviction MUST go through {@link #unsubscribeByClient}, not the subscription manager
     * directly: that is what also deletes the cluster-wide {@code /em/subs/<topic>/<clientId>}
     * record and frees the push buffer. A locally-evicted client whose Meta entry survives stays
     * visible to every peer as a live subscriber, so peers keep forwarding its events to a URL
     * whose buffer was already dropped (they are then lost) and keep polling for it forever —
     * the ghost never expires because this reaper only ever looks at the local manager.</p>
     *
     * @return number of subscriptions removed
     */
    public int cleanupStaleClients(long thresholdMs) {
        int removed = 0;
        for (String cid : pushService.getStaleClientIds(thresholdMs)) {
            removed += unsubscribeByClient(cid);
            log.info("evicted stale client {} (no poll within {}ms)", cid, thresholdMs);
        }
        return removed;
    }

    /**
     * Register OTel observable gauges backed by live runtime state (§13.5.1 gauges with *).
     * Call once at boot. Gauges read on each OTel collection cycle.
     */
    public void registerRuntimeGauges() {
        metrics.registerGauge("eventmesh_pending_queue_size", "total buffered events across all clients",
            () -> {
                long sum = 0;
                for (String cid : pushService.clientIds()) {
                    sum += pushService.pending(cid);
                }
                return sum;
            });
        metrics.registerGauge("eventmesh_slow_consumer_count", "clients in SLOW or STALLED state",
            pushService::slowConsumerCount);
        metrics.registerGauge("eventmesh_active_topics", "topics with active subscribers",
            () -> subscriptionManager.activeTopics().size());
        metrics.registerGauge("eventmesh_active_subscribers", "active subscriptions across all topics",
            () -> {
                int sum = 0;
                for (String t : subscriptionManager.activeTopics()) {
                    sum += subscriptionManager.activeSubscriptions(t).size();
                }
                return sum;
            });

        // Labelled gauges (§13.5.1) — emit one reading per topic / partition.
        metrics.registerLabelledGauge("eventmesh_poll_idle_ratio",
            "fraction of poll cycles returning no events (per-mille, per topic)",
            () -> {
                java.util.List<UniMetrics.LabelledLong> out = new java.util.ArrayList<>();
                for (String t : pollCount.keySet()) {
                    long total = pollCount.getOrDefault(t, 0L);
                    long empty = pollEmptyCount.getOrDefault(t, 0L);
                    long perMille = total == 0 ? 0 : Math.round((double) empty / total * 1000);
                    out.add(new UniMetrics.LabelledLong(
                        io.opentelemetry.api.common.Attributes.of(io.opentelemetry.api.common.AttributeKey.stringKey("topic"), t),
                        perMille));
                }
                return out;
            });

        metrics.registerLabelledGauge("eventmesh_partition_owner",
            "1 for each partition this instance owns (per topic/partition)",
            () -> {
                java.util.List<UniMetrics.LabelledLong> out = new java.util.ArrayList<>();
                if (partitionOwnership != null) {
                    for (String t : subscriptionManager.activeTopics()) {
                        java.util.List<Integer> owned = partitionOwnership.ownedPartitions(t);
                        if (owned == null) {
                            continue;
                        }
                        for (int p : owned) {
                            out.add(new UniMetrics.LabelledLong(
                                io.opentelemetry.api.common.Attributes.of(
                                    io.opentelemetry.api.common.AttributeKey.stringKey("topic"), t,
                                    io.opentelemetry.api.common.AttributeKey.longKey("partition"), (long) p,
                                    io.opentelemetry.api.common.AttributeKey.stringKey("instance"), "self"),
                                1L));
                        }
                    }
                }
                return out;
            });

        metrics.registerLabelledGauge("eventmesh_offset_lag",
            "MQ end offset - max ACK offset (per topic/partition) — total consumer lag",
            () -> {
                java.util.List<UniMetrics.LabelledLong> out = new java.util.ArrayList<>();
                if (partitionOwnership == null) {
                    return out;
                }
                for (String t : subscriptionManager.activeTopics()) {
                    java.util.List<Integer> owned = partitionOwnership.ownedPartitions(t);
                    if (owned == null) {
                        continue;
                    }
                    // Max ACK offset per partition across all clients (key = clientId#partition).
                    // Exclude the reserved __mqcursor__ key (MQ physical offset — different
                    // magnitude from the logical sequence numbers, mixing them corrupts the gauge).
                    java.util.Map<Integer, Long> maxAckByPart = new java.util.HashMap<>();
                    String reservedPrefix =
                        org.apache.eventmesh.runtime.delivery.ReliableDispatcher.MQ_CURSOR_CLIENT + "#";
                    for (java.util.Map.Entry<String, Long> e : offsetStore.readAllOffsets(t).entrySet()) {
                        if (e.getKey().startsWith(reservedPrefix)) {
                            continue;
                        }
                        int sep = e.getKey().lastIndexOf('#');
                        if (sep > 0) {
                            try {
                                int p = Integer.parseInt(e.getKey().substring(sep + 1));
                                maxAckByPart.merge(p, e.getValue(), Math::max);
                            } catch (NumberFormatException expected) {
                                // offset key suffix is not a numeric partition; skip
                            }
                        }
                    }
                    for (int p : owned) {
                        long end = storage.endOffset(t, p);
                        long ack = maxAckByPart.getOrDefault(p, -1L);
                        if (end >= 0 && ack >= 0) {
                            out.add(new UniMetrics.LabelledLong(
                                io.opentelemetry.api.common.Attributes.of(
                                    io.opentelemetry.api.common.AttributeKey.stringKey("topic"), t,
                                    io.opentelemetry.api.common.AttributeKey.longKey("partition"), (long) p),
                                Math.max(0, end - ack)));
                        }
                    }
                }
                return out;
            });

        metrics.registerLabelledGauge("eventmesh_push_ack_lag",
            "max push offset - max ACK offset (per topic/partition) — in-flight deliveries",
            () -> {
                java.util.List<UniMetrics.LabelledLong> out = new java.util.ArrayList<>();
                for (String t : subscriptionManager.activeTopics()) {
                    // Frame architecture: the MQ physical cursor per partition is recorded by the
                    // dispatcher on client ACK under the reserved key MQ_CURSOR_CLIENT (frame
                    // attribute emmqoffset, stamped by Kafka / RocketMQ-4.x at poll). Lag =
                    // storage endOffset (physical watermark) − recorded cursor. Per-subscriber
                    // entries hold logical sequence numbers and are excluded.
                    java.util.Map<Integer, Long> cursorByPart = new java.util.HashMap<>();
                    String cursorPrefix =
                        org.apache.eventmesh.runtime.delivery.ReliableDispatcher.MQ_CURSOR_CLIENT + "#";
                    for (java.util.Map.Entry<String, Long> e : offsetStore.readAllOffsets(t).entrySet()) {
                        if (!e.getKey().startsWith(cursorPrefix)) {
                            continue;
                        }
                        try {
                            int p = Integer.parseInt(e.getKey().substring(cursorPrefix.length()));
                            cursorByPart.merge(p, e.getValue(), Math::max);
                        } catch (NumberFormatException expected) {
                        }
                    }
                    for (java.util.Map.Entry<Integer, Long> cursorEntry : cursorByPart.entrySet()) {
                        int p = cursorEntry.getKey();
                        long end = storage.endOffset(t, p);
                        long cursor = cursorEntry.getValue();
                        if (end >= 0 && cursor >= 0) {
                            out.add(new UniMetrics.LabelledLong(
                                io.opentelemetry.api.common.Attributes.of(
                                    io.opentelemetry.api.common.AttributeKey.stringKey("topic"), t,
                                    io.opentelemetry.api.common.AttributeKey.longKey("partition"), (long) p),
                                Math.max(0, end - cursor)));
                        }
                    }
                }
                return out;
            });
    }

    public OffsetStore getOffsetStore() {
        return offsetStore;
    }

    public MeshStoragePlugin getStorage() {
        return storage;
    }

    /**
     * Synchronous request-reply (§17). Publishes {@code event}, blocks for the matching reply
     * keyed by the {@code x-em-correlation-id} extension, and returns it. On timeout the future is
     * failed and a late reply is discarded. Request-reply is independent of the at-least-once
     * pub/sub path: it neither retries nor dead-letters.
     *
     * @throws Exception if the request times out, publishing fails, or the reply errors
     */
    public CloudEvent request(String topic, CloudEvent event, long timeoutMs) throws Exception {
        String correlationId = readCorrelationId(event);
        CloudEvent toPublish = event;
        if (correlationId == null) {
            correlationId = "req-" + requestSeq.incrementAndGet();
            toPublish = CloudEventBuilder.from(event).withExtension(EXT_CORRELATION_ID, correlationId).build();
        }
        CompletableFuture<CloudEvent> future = new CompletableFuture<>();
        pendingRequests.put(correlationId, future);
        try {
            publish(topic, toPublish).get();
        } catch (Exception e) {
            pendingRequests.remove(correlationId);
            throw e;
        }
        try {
            return future.get(timeoutMs, TimeUnit.MILLISECONDS);
        } catch (TimeoutException te) {
            pendingRequests.remove(correlationId);
            throw new TimeoutException("request-reply timed out: " + correlationId);
        } catch (ExecutionException ee) {
            throw ee;
        } finally {
            metrics.incRequestReply();
        }
    }

    /**
     * Deliver a reply to a pending request. Returns false if the request was unknown, already
     * replied, or had timed out (late reply discarded).
     */
    public boolean reply(String correlationId, CloudEvent replyEvent) {
        CompletableFuture<CloudEvent> future = pendingRequests.remove(correlationId);
        if (future == null) {
            log.debug("late/unknown reply for correlationId={} discarded", correlationId);
            return false;
        }
        return future.complete(replyEvent);
    }

    /**
     * Primary request-reply path (#5299, §17): publish a Frame, wait for the matching reply Frame.
     * Implementation note: this method round-trips through CloudEvent (via {@code
     * EventMeshFrame.fromCloudEvent / toCloudEvent}) so the existing {@code pendingRequests} map
     * (typed as {@code CompletableFuture<CloudEvent>}) stays untouched. A future sub-PR will
     * re-type {@code pendingRequests} to {@code CompletableFuture<EventMeshFrame>} and remove
     * the round-trip. The HTTP path now uses this method (the previous {@code request(CloudEvent)}
     * is preserved for binary compat with the TCP bridge).
     */
    public EventMeshFrame requestFrame(String topic, EventMeshFrame frame, long timeoutMs) throws Exception {
        CloudEvent reply = request(topic, frame.toCloudEvent(), timeoutMs);
        return EventMeshFrame.fromCloudEvent(reply);
    }

    /**
     * Primary reply path: complete the pending request future with a Frame (#5299). Round-trips
     * through CloudEvent for the same reason as {@link #requestFrame(String, EventMeshFrame, long)}.
     */
    public boolean replyFrame(String correlationId, EventMeshFrame replyFrame) {
        return reply(correlationId, replyFrame.toCloudEvent());
    }

    private static String readCorrelationId(CloudEvent event) {
        Object value = event.getExtension(EXT_CORRELATION_ID);
        return value == null ? null : value.toString();
    }

    private PushChannel channelFor(String clientId) {
        return channels.computeIfAbsent(clientId, id -> new LongPollingChannel(pushService, id));
    }

    /** Per-topic monotonic delivery sequence (EventMesh's logical offset for the dispatcher). */
    private long nextOffset(String topic) {
        return topicOffsetSeq.computeIfAbsent(topic, k -> new AtomicLong()).incrementAndGet();
    }

    private DeadLetterSink deadLetterSink() {
        return (originalTopic, event, reason, attempts) -> {
            String dlqTopic = originalTopic + "_DLQ";
            // Issue #5292: the dispatcher retires the delivery only once this future reports the
            // DLQ write as durably recorded by the storage plugin.
            java.util.concurrent.CompletableFuture<Boolean> future = new java.util.concurrent.CompletableFuture<>();
            try {
                // event is already an EventMeshFrame (internal); store it directly to the DLQ topic.
                storage.send(dlqTopic, event, new SendCallback() {
                    @Override
                    public void onSuccess(SendResult sendResult) {
                        log.info("event {} dead-lettered to {} after {} attempts: {}",
                            event.attributes().get("id"), dlqTopic, attempts, reason);
                        future.complete(Boolean.TRUE);
                    }

                    @Override
                    public void onException(org.apache.eventmesh.api.exception.OnExceptionContext context) {
                        log.error("failed to write DLQ event {} to {}", event.attributes().get("id"), dlqTopic, context.getException());
                        future.complete(Boolean.FALSE);
                    }
                });
            } catch (Exception e) {
                log.error("failed to send DLQ event {} to {}", event.attributes().get("id"), dlqTopic, e);
                future.complete(Boolean.FALSE);
            }
            return future;
        };
    }
}
