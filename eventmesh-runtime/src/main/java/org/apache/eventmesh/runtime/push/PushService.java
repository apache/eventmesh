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

package org.apache.eventmesh.runtime.push;

import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.delivery.AckCallback;

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

import lombok.extern.slf4j.Slf4j;

/**
 * Buffers CloudEvents destined for a single subscriber until a transport drains them, and tracks
 * the per-delivery ACK callback so a later {@code ack(deliveryId)} can resolve it.
 *
 * <p>This is the buffer shared by every push transport: long-polling ({@code GET /events/poll},
 * §7.2 {@code LongPollingChannel}) drains it through {@link #poll}; SSE ({@code GET /events/stream})
 * and WebSocket ({@code ws://host:port/events/stream}) drain it through a per-connection
 * {@link ConnectionPushPump}. Each client owns one buffer with a bounded capacity; overflow is
 * reported to the caller so the reliability layer can apply backpressure (nack → retry) rather than
 * silently dropping (§6.6).</p>
 */
@Slf4j
public class PushService {

    /** Default per-client buffer cap (§6.6 backpressure upper bound). */
    public static final int DEFAULT_MAX_PENDING_PER_CLIENT = 10_000;

    /** Slow consumer state machine (§13.6.2). */
    public enum ClientState {
        HEALTHY, SLOW, STALLED, EVICTED
    }

    /** Overflow policy when a client's buffer is full (§13.6.2①). */
    public enum OverflowPolicy {
        BLOCK, DROP_OLDEST, DROP_NEWEST, TO_DLQ
    }

    private static final int SLOW_THRESHOLD_PERCENT = 80; // 80% full → SLOW
    private static final int STALLED_CONSECUTIVE_CHECKS = 3; // 3 consecutive slow → STALLED
    private static final int EVICT_AFTER_STALLED_CHECKS = 10; // 10 consecutive stalled → EVICTED

    private final ConcurrentHashMap<String, LinkedBlockingQueue<BufferedEvent>> buffers = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, AckCallback> callbacksByDeliveryId = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, ClientState> clientStates = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, AtomicInteger> slowCounters = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, AtomicInteger> stalledCounters = new ConcurrentHashMap<>();
    private final ConcurrentHashMap<String, Long> lastPollTime = new ConcurrentHashMap<>();
    /** Clients whose transport pushes over a connection/webhook instead of draining via poll(). */
    private final java.util.Set<String> pushChannelClients = ConcurrentHashMap.newKeySet();
    private final int maxPendingPerClient;
    private volatile java.util.function.Consumer<String> pollListener;
    private volatile OverflowPolicy overflowPolicy = OverflowPolicy.BLOCK;

    public PushService() {
        this(DEFAULT_MAX_PENDING_PER_CLIENT);
    }

    public PushService(int maxPendingPerClient) {
        this.maxPendingPerClient = maxPendingPerClient;
    }

    public void onPoll(java.util.function.Consumer<String> listener) {
        this.pollListener = listener;
    }

    /**
     * Buffer a delivery for {@code clientId}.
     *
     * @return false if the client is paused (STALLED/EVICTED) or the buffer is full under
     *         BLOCK/DROP_NEWEST/TO_DLQ policy (caller should nack → retry/DLQ). Under DROP_OLDEST
     *         a full buffer drops the oldest entry and accepts the new one.
     *
     * <p><b>Invariant:</b> the ACK callback is registered in {@code callbacksByDeliveryId}
     * <i>before</i> the event becomes visible to {@link #poll}. Otherwise a subscriber whose poll
     * wakes up on the enqueue can call {@code ack(deliveryId)} while the callback is not yet
     * resolvable: the ACK is lost (returns false), the delivery stays in flight and is redelivered
     * after the ACK window, and a caller that treats {@code false} as "unknown delivery" cannot
     * tell the difference. This was observed in CI as an intermittent
     * {@code MemoryStorageE2EIntegrationTest#publishSubscribePollAckOverMemoryStorage} failure at
     * its {@code ack(..)} assertion.</p>
     */
    public boolean offer(String clientId, String deliveryId, EventMeshFrame event, AckCallback callback) {
        // #5449: an evicted client must not resurrect a buffer on every dispatch attempt. The
        // terminal marker is cleared by register() / resetClientState().
        if (clientStates.get(clientId) == ClientState.EVICTED) {
            return false;
        }
        LinkedBlockingQueue<BufferedEvent> queue = buffers.computeIfAbsent(clientId, k -> new LinkedBlockingQueue<>());
        // P1-4 fix: synchronize the state check + queue cap check + state transition to prevent
        // TOCTOU over-fill and racing SLOW→STALLED→EVICTED transitions from concurrent dispatchers.
        synchronized (queue) {
            ClientState state = clientStates.getOrDefault(clientId, ClientState.HEALTHY);
            if (state == ClientState.STALLED || state == ClientState.EVICTED) {
                if (state == ClientState.STALLED) {
                    // #5449: keep advancing the stall counter while the client stays stalled.
                    // offer() used to return here without ever calling updateClientState again, so
                    // the stall counter froze at 1 and the EVICTED transition was unreachable —
                    // the whole eviction path was dead code.
                    updateClientState(clientId, queue.size(), true);
                }
                return false;
            }
            if (queue.size() >= maxPendingPerClient) {
                updateClientState(clientId, queue.size(), true);
                switch (overflowPolicy) {
                    case DROP_OLDEST:
                        BufferedEvent dropped = queue.poll();
                        if (dropped != null) {
                            AckCallback droppedCb = callbacksByDeliveryId.remove(dropped.getDeliveryId());
                            if (droppedCb != null) {
                                droppedCb.nack(new IllegalStateException("buffer overflow DROP_OLDEST: " + clientId));
                            }
                        }
                        if (!enqueue(clientId, queue, deliveryId, event, callback)) {
                            return false;
                        }
                        log.warn("client {} buffer full ({}), DROP_OLDEST applied", clientId, maxPendingPerClient);
                        return true;
                    case DROP_NEWEST:
                    case TO_DLQ:
                    case BLOCK:
                    default:
                        log.warn("client {} buffer full ({}), state={}, policy={}", clientId, maxPendingPerClient,
                            clientStates.get(clientId), overflowPolicy);
                        return false;
                }
            }
            updateClientState(clientId, queue.size(), false);
            return enqueue(clientId, queue, deliveryId, event, callback);
        }
    }

    /**
     * Publish a delivery to the client's queue: register the ACK callback first, then make the
     * event visible. See {@link #offer} for why the order matters.
     *
     * @return false only if the (unbounded, therefore normally always-accepting) queue refused the
     *         event, in which case the callback registration is rolled back so no orphan remains.
     */
    private boolean enqueue(String clientId, LinkedBlockingQueue<BufferedEvent> queue, String deliveryId,
        EventMeshFrame event, AckCallback callback) {
        callbacksByDeliveryId.put(deliveryId, callback);
        if (queue.offer(new BufferedEvent(deliveryId, event))) {
            return true;
        }
        callbacksByDeliveryId.remove(deliveryId, callback);
        log.warn("client {} buffer rejected delivery {} - backpressure", clientId, deliveryId);
        return false;
    }

    /** Configure the overflow policy (default {@link OverflowPolicy#BLOCK}). */
    public void setOverflowPolicy(OverflowPolicy policy) {
        this.overflowPolicy = policy == null ? OverflowPolicy.BLOCK : policy;
    }

    /**
     * Slow consumer state machine (§13.6.2): HEALTHY → SLOW → STALLED → EVICTED.
     * Called on every offer; transitions based on buffer utilization.
     */
    private void updateClientState(String clientId, int currentSize, boolean full) {
        ClientState state = clientStates.getOrDefault(clientId, ClientState.HEALTHY);
        int threshold = maxPendingPerClient * SLOW_THRESHOLD_PERCENT / 100;

        if (full || currentSize >= threshold) {
            // Buffer is full or near-full: count consecutive slow signals
            int slow = slowCounters.computeIfAbsent(clientId, k -> new AtomicInteger()).incrementAndGet();
            if (slow >= STALLED_CONSECUTIVE_CHECKS) {
                if (state != ClientState.STALLED) {
                    clientStates.put(clientId, ClientState.STALLED);
                    log.warn("client {} → STALLED ({} consecutive slow)", clientId, slow);
                }
                // #5449: count consecutive checks while stalled. This used to increment only on the
                // SLOW→STALLED transition, so the counter could never reach EVICT_AFTER_STALLED_CHECKS
                // and the EVICTED state was effectively unreachable — the eviction path was dead code.
                int stalled = stalledCounters.computeIfAbsent(clientId, k -> new AtomicInteger()).incrementAndGet();
                if (stalled >= EVICT_AFTER_STALLED_CHECKS) {
                    clientStates.put(clientId, ClientState.EVICTED);
                    log.warn("client {} → EVICTED (auto-unsubscribe after sustained stall)", clientId);
                    evict(clientId);
                }
            } else if (state == ClientState.HEALTHY) {
                clientStates.put(clientId, ClientState.SLOW);
                log.info("client {} → SLOW (buffer {}/{})", clientId, currentSize, maxPendingPerClient);
            }
        } else {
            // Buffer healthy: reset counters, back to HEALTHY
            if (state != ClientState.HEALTHY && state != ClientState.EVICTED) {
                slowCounters.getOrDefault(clientId, new AtomicInteger()).set(0);
                stalledCounters.getOrDefault(clientId, new AtomicInteger()).set(0);
                clientStates.put(clientId, ClientState.HEALTHY);
            }
        }
    }

    /**
     * Evict a stalled client: drop its buffer and hand every buffered delivery back to the
     * dispatcher through {@code nack}, so the deliveries are retried / dead-lettered instead of
     * being silently lost with an orphaned ACK callback.
     *
     * <p>#5449: eviction is terminal <i>for this subscription</i>. The {@code EVICTED} marker is
     * deliberately kept — it is what stops {@link #offer} from re-buffering while the client is
     * still stalled — and is cleared by {@link #register(String)} (re-subscribe) or
     * {@link #resetClientState(String)} (admin reset). Before this change the marker was never
     * cleared by anything, so an evicted client could never receive a delivery again even after
     * re-subscribing.</p>
     */
    private void evict(String clientId) {
        slowCounters.remove(clientId);
        stalledCounters.remove(clientId);
        lastPollTime.remove(clientId);
        pushChannelClients.remove(clientId);
        LinkedBlockingQueue<BufferedEvent> queue = buffers.remove(clientId);
        if (queue == null) {
            return;
        }
        List<BufferedEvent> dropped = new ArrayList<>();
        queue.drainTo(dropped);
        for (BufferedEvent event : dropped) {
            AckCallback cb = callbacksByDeliveryId.remove(event.getDeliveryId());
            if (cb != null) {
                try {
                    cb.nack(new IllegalStateException("client evicted: " + clientId));
                } catch (RuntimeException e) {
                    log.warn("nack of evicted delivery {} failed: {}", event.getDeliveryId(), e.toString());
                }
            }
        }
        log.warn("client {} evicted with {} buffered deliveries handed back for retry/DLQ", clientId, dropped.size());
    }

    /** Current state of a client (for admin/monitoring). */
    public ClientState getClientState(String clientId) {
        return clientStates.getOrDefault(clientId, ClientState.HEALTHY);
    }

    /**
     * Create the per-client buffer ahead of any delivery (called when a subscriber registers).
     *
     * <p>#5449: registering also clears any slow-consumer state left behind by a previous
     * subscription, including the terminal {@code EVICTED} marker, so a client that re-subscribes
     * after being evicted starts from {@code HEALTHY} and can receive deliveries again.</p>
     */
    public void register(String clientId) {
        resetClientState(clientId);
        buffers.computeIfAbsent(clientId, k -> new LinkedBlockingQueue<>());
    }

    /**
     * Register a client whose deliveries are pushed over a connection or webhook rather than
     * drained through {@link #poll(String, int, long)} — the gRPC stream, TCP and legacy HTTP
     * webhook transports. Such a client never calls {@code poll()}, so it has no poll liveness
     * and {@link #getStaleClientIds(long)} never reports it (#5698).
     *
     * <p>The mark is cleared by {@link #removeClient(String)} (unsubscribe) and
     * {@link #evict(String)}; a plain {@link #register(String)} (e.g. the per-topic subscribe that
     * follows {@code registerChannel}) leaves it in place.</p>
     */
    public void registerPushChannel(String clientId) {
        register(clientId);
        pushChannelClients.add(clientId);
    }

    /**
     * Clear the slow-consumer state machine for a client without touching its buffer.
     *
     * <p>Used by {@link #register(String)} and exposed for an explicit admin reset of an
     * {@code EVICTED} / {@code STALLED} client.</p>
     *
     * <p>#5698: {@code lastPollTime} is deliberately not cleared here. {@link #register(String)}
     * runs on every (re-)subscribe, so clearing it made an actively polling client look like it
     * had never polled, and the zombie-poll reaper then dropped all of its subscriptions.</p>
     *
     * @param clientId the client to reset
     */
    public void resetClientState(String clientId) {
        clientStates.remove(clientId);
        slowCounters.remove(clientId);
        stalledCounters.remove(clientId);
    }

    /**
     * Block up to {@code timeoutMs} for at least one event for {@code clientId}, then drain up to
     * {@code maxEvents}.
     *
     * @return a possibly-empty list; never null
     */
    public List<BufferedEvent> poll(String clientId, int maxEvents, long timeoutMs) {
        LinkedBlockingQueue<BufferedEvent> queue = buffers.get(clientId);
        if (queue == null) {
            // No subscription registered for this client — nothing to wait on.
            return new ArrayList<>();
        }
        lastPollTime.put(clientId, System.currentTimeMillis());
        var listener = pollListener;
        if (listener != null) {
            listener.accept(clientId);
        }
        List<BufferedEvent> out = new ArrayList<>(Math.min(maxEvents, 64));
        try {
            BufferedEvent first = queue.poll(timeoutMs, TimeUnit.MILLISECONDS);
            if (first == null) {
                return out;
            }
            out.add(first);
            queue.drainTo(out, maxEvents - 1);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
        return out;
    }

    /**
     * Resolve a delivery's ACK callback — the subscriber has processed the event. Returns false if
     * the delivery is unknown (already acked, or never buffered here).
     *
     * <p>#5432: the callback is only dropped once the ACK actually succeeded. Removing it up
     * front lost the delivery when the callback threw — the ownership guard rejecting the ACK
     * with {@code StaleOwnerException} — so the client's retry was answered with "unknown
     * deliveryId" (404) and the delivery could never be acknowledged at all. On failure the
     * callback is put back, so the delivery stays ackable.</p>
     */
    public boolean ack(String deliveryId) {
        AckCallback cb = callbacksByDeliveryId.get(deliveryId);
        if (cb == null) {
            return false;
        }
        // If this throws (e.g. the ownership guard rejecting the ACK), the callback is still
        // registered, so the client's retry can resolve the delivery instead of getting a 404.
        if (!cb.tryAck()) {
            return false;
        }
        // Only a successful ACK consumes the callback.
        callbacksByDeliveryId.remove(deliveryId, cb);
        return true;
    }

    /**
     * Negative-acknowledge a buffered delivery (subscriber rejected it).
     */
    public boolean nack(String deliveryId, Throwable reason) {
        AckCallback cb = callbacksByDeliveryId.remove(deliveryId);
        if (cb == null) {
            return false;
        }
        cb.nack(reason);
        return true;
    }

    /**
     * Drop all state for a client (on disconnect / unsubscribe / stale cleanup).
     *
     * <p>#5449: every per-client map is cleared, not just the buffer. Previously
     * {@code clientStates}, {@code slowCounters}, {@code stalledCounters} and {@code lastPollTime}
     * retained an entry forever, so (a) the maps grew without bound across subscribe/unsubscribe
     * cycles with unique client ids, (b) {@link #slowConsumerCount()} stayed inflated by clients
     * that no longer existed, and (c) a re-subscribing client inherited a stale
     * {@code SLOW}/{@code STALLED}/{@code EVICTED} state.</p>
     *
     * <p>ACK callbacks are keyed by deliveryId rather than by client and are intentionally left
     * resolvable: the dispatcher owns their lifetime and times them out through its own ACK
     * deadline. Callbacks for deliveries that reach the DLQ are dropped by
     * {@link #removeCallback(String)}, which the dispatcher invokes when it retires a delivery.</p>
     */
    public void removeClient(String clientId) {
        buffers.remove(clientId);
        resetClientState(clientId);
        lastPollTime.remove(clientId);
        pushChannelClients.remove(clientId);
    }

    /**
     * Forget the ACK callback of a delivery that will never be acknowledged again — a delivery
     * the dispatcher retired to the DLQ (#5449). Without this the callback stays in
     * {@code callbacksByDeliveryId} forever, so a late ACK from the subscriber would still
     * "succeed" against a dead delivery and the map would grow with every dead-lettered event.
     *
     * @param deliveryId the retired delivery
     * @return true when a callback was registered and removed
     */
    public boolean removeCallback(String deliveryId) {
        return callbacksByDeliveryId.remove(deliveryId) != null;
    }

    /** Number of ACK callbacks currently retained (leak indicator for tests / metrics). */
    public int callbackCount() {
        return callbacksByDeliveryId.size();
    }

    /** Number of clients that currently have slow-consumer state retained (leak indicator). */
    public int trackedStateCount() {
        return clientStates.size();
    }

    public int pending(String clientId) {
        LinkedBlockingQueue<BufferedEvent> q = buffers.get(clientId);
        return q == null ? 0 : q.size();
    }

    /** All client ids that currently have a buffer registered. */
    public java.util.Set<String> clientIds() {
        return new java.util.HashSet<>(buffers.keySet());
    }

    /**
     * Count of clients in SLOW or STALLED state (§13.5.1 {@code eventmesh_slow_consumer_count}).
     *
     * <p>#5449: only clients that still have a buffer are counted, so retained state for clients
     * that already unsubscribed cannot inflate the gauge.</p>
     */
    public int slowConsumerCount() {
        int n = 0;
        for (java.util.Map.Entry<String, ClientState> entry : clientStates.entrySet()) {
            ClientState s = entry.getValue();
            if ((s == ClientState.SLOW || s == ClientState.STALLED) && buffers.containsKey(entry.getKey())) {
                n++;
            }
        }
        return n;
    }

    /**
     * Clients that haven't polled within {@code thresholdMs} — candidates for stale cleanup
     * (§13.6.5 zombie-poll detection). A client that never polled (no lastPollTime entry) is
     * considered stale once it has a buffer (registered but never collected).
     *
     * <p>#5698: clients registered through {@link #registerPushChannel(String)} are never
     * reported. They are served over a push transport that has no {@code poll()} at all, so the
     * absence of a poll timestamp says nothing about whether they are alive.</p>
     */
    public java.util.List<String> getStaleClientIds(long thresholdMs) {
        long cutoff = System.currentTimeMillis() - thresholdMs;
        java.util.List<String> stale = new java.util.ArrayList<>();
        for (String cid : buffers.keySet()) {
            if (pushChannelClients.contains(cid)) {
                continue;
            }
            Long last = lastPollTime.get(cid);
            if (last == null || last < cutoff) {
                stale.add(cid);
            }
        }
        return stale;
    }
}
