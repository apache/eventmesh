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

package org.apache.eventmesh.runtime.a2a;

import org.apache.eventmesh.protocol.a2a.A2AMessageTransport;
import org.apache.eventmesh.protocol.a2a.A2ATopicFactory;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.push.BufferedEvent;
import org.apache.eventmesh.runtime.subscription.DistributionMode;

import java.util.List;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

import lombok.extern.slf4j.Slf4j;

/**
 * Bridges the A2A (Agent-to-Agent) protocol onto the EventMesh Runtime's CloudEvents-over-MQ core.
 * Implements {@link A2AMessageTransport} by mapping:
 * <ul>
 *   <li>{@code publish} → {@code UniIngressService.publish} (CloudEvent → MQ)</li>
 *   <li>{@code subscribe} → registers a poll loop on the Runtime's push buffer, driving the A2A
 *       callback when events arrive.</li>
 * </ul>
 *
 * <p>So A2A agents talk through EventMesh as their message bus — no separate transport. The A2A
 * protocol semantics (AgentCard, task lifecycle, SSE streaming) live in the A2A client; this class
 * is just the wire layer.</p>
 *
 * <p><b>Issue #5482:</b> routing is now <b>exact-topic</b>. The ingress matches subscriptions by
 * the literal topic key ({@code SubscriptionManager.topicSubscriptions}) and the runtime pull-loop
 * polls {@code activeTopics()} — a wildcard pattern like {@code .../response/{gw}/+} was stored as
 * a literal topic that never matched a real {@code .../{gw}/{taskId}} publish, and nothing ever
 * polled it. Callers that used wildcard subscriptions must now subscribe once per concrete topic
 * (the gateway does this per task; see {@code A2AGatewayService}).</p>
 */
@Slf4j
public class EventMeshA2ATransport implements A2AMessageTransport {

    /** Poll loop cadence (ms). */
    static final long POLL_INTERVAL_MS = 100L;

    /** How long one poll call may block waiting for events (ms). */
    static final long POLL_TIMEOUT_MS = 500L;

    private final UniIngressService ingress;
    private final String clientId;
    private final ScheduledExecutorService pollExecutor;
    private final AtomicBoolean polling = new AtomicBoolean(false);

    /** topic → callback registered for that exact topic. */
    private final ConcurrentHashMap<String, MessageCallback> callbacks = new ConcurrentHashMap<>();

    /** topic → ingress subscription id (used for heartbeat refresh and precise unsubscribe). */
    private final ConcurrentHashMap<String, String> ingressSubIds = new ConcurrentHashMap<>();

    /** Throttles the poll-loop failure warn: the loop retries on a fixed interval. */
    private final org.apache.eventmesh.common.util.ThrottledLog pollFailures;

    public EventMeshA2ATransport(UniIngressService ingress, String clientId) {
        this.ingress = ingress;
        this.clientId = clientId;
        this.pollFailures = new org.apache.eventmesh.common.util.ThrottledLog();
        this.pollExecutor = Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "a2a-transport-poll");
            t.setDaemon(true);
            return t;
        });
    }

    @Override
    public void publish(String topic, CloudEvent event) throws Exception {
        // #5482: stamp the topic as the CE subject so the receiving poll loop can route the
        // response back to this exact topic — the push buffer aggregates by clientId and the
        // BufferedEvent carries no topic, so without the subject the callback lookup key on the
        // subscriber side degenerates to "default" and every reply is dropped.
        CloudEvent stamped = event.getSubject() != null ? event : CloudEventBuilder
            .from(event).withSubject(topic).build();
        ingress.publish(topic, stamped).get(10, TimeUnit.SECONDS);
    }

    @Override
    public String subscribe(String topicPattern, MessageCallback callback) throws Exception {
        // #5482: exact-topic routing. The ingress dispatches by literal topic key and the pull
        // loop polls activeTopics() — a '+' pattern never matches a concrete publish and was
        // never polled. Patterns are rejected loudly (callers must subscribe per concrete
        // topic) instead of silently never receiving anything.
        if (topicPattern != null && topicPattern.indexOf('+') >= 0) {
            throw new IllegalArgumentException(
                "#5482: wildcard topic patterns are not routable on the uni ingress: '"
                    + topicPattern + "'. Subscribe per concrete topic instead"
                    + " (e.g. .../response/{gatewayId}/{taskId}).");
        }
        var parsed = A2ATopicFactory.parse(topicPattern);
        boolean agentRequest = parsed != null && parsed.getEntityType() == A2ATopicFactory.EntityType.AGENT_REQUEST;
        String ingressSubId = ingress.subscribe(topicPattern, clientId,
            agentRequest ? DistributionMode.LOAD_BALANCE : DistributionMode.BROADCAST, null);
        callbacks.put(topicPattern, callback);
        ingressSubIds.put(topicPattern, ingressSubId);
        startPollLoop();
        return "a2a-sub-" + topicPattern;
    }

    @Override
    public void unsubscribe(String subscriptionId) throws Exception {
        // #5482: unsubscribe EXACTLY this subscription. The previous implementation called
        // unsubscribeByClient, which dropped every other subscription of the same client —
        // with per-task response subscriptions that cancelled all sibling tasks' reply routes.
        if (subscriptionId == null) {
            return;
        }
        String topic = subscriptionId.startsWith("a2a-sub-")
            ? subscriptionId.substring("a2a-sub-".length())
            : subscriptionId;
        boolean removed = ingress.unsubscribe(topic, clientId);
        if (!removed) {
            // fall back to the id the ingress handed us (covers embedder-supplied ids)
            String ingressSubId = ingressSubIds.get(topic);
            if (ingressSubId != null) {
                ingress.unsubscribe(ingressSubId);
            }
        }
        callbacks.remove(topic);
        ingressSubIds.remove(topic);
        // (The poll loop is not stopped: other subscriptions may still need it, and a stopped
        // executor can never be restarted; the parked daemon thread is cheap.)
    }

    private void startPollLoop() {
        if (!polling.compareAndSet(false, true)) {
            return;
        }
        pollExecutor.scheduleWithFixedDelay(() -> {
            if (!polling.get()) {
                return;
            }
            try {
                // #5482: refresh subscription heartbeats so a task waiting longer than the
                // SubscriptionManager idle prune (90s default) does not lose its reply route
                // (task timeout default is 120s). A missing heartbeat for an already-pruned
                // subscription is a harmless no-op.
                for (String ingressSubId : ingressSubIds.values()) {
                    ingress.getSubscriptionManager().heartbeat(ingressSubId);
                }
                List<BufferedEvent> batch = ingress.poll(clientId, 100, POLL_TIMEOUT_MS);
                for (BufferedEvent be : batch) {
                    // Egress boundary: the push buffer carries Frame; convert to CloudEvent for
                    // the A2A callback. The topic is the stamped CE subject (see publish()).
                    CloudEvent event = be.getEvent().toCloudEvent();
                    String topic = event.getSubject() != null ? event.getSubject() : "default";
                    MessageCallback cb = callbacks.get(topic);
                    if (cb == null) {
                        // #5482: unmatched events were silently ACKed (dropped). Nack so the
                        // delivery is retried with backoff (and dead-lettered after the retry
                        // budget) instead of vanishing; log at warn so misrouting is visible.
                        log.warn("A2A poll: no callback for topic {}; nacking delivery {}",
                            topic, be.getDeliveryId());
                        ingress.nack(be.getDeliveryId(),
                            new IllegalStateException("no A2A callback for topic " + topic));
                        continue;
                    }
                    try {
                        cb.onMessage(topic, event);
                    } catch (Exception e) {
                        // #5482: one throwing callback must not abort the rest of the batch —
                        // nack this delivery (it is redelivered with backoff) and keep going.
                        log.warn("A2A callback threw for topic {}; nacking delivery {}: {}",
                            topic, be.getDeliveryId(), e.toString());
                        ingress.nack(be.getDeliveryId(), e);
                        continue;
                    }
                    ingress.ack(be.getDeliveryId());
                }
            } catch (Exception e) {
                // The loop keeps running, so a persistently failing poll (storage down, bad
                // config) would be invisible at debug. Throttled warn keeps it observable.
                if (pollFailures.shouldLog()) {
                    log.warn("A2A poll loop failed ({} more suppressed): {}",
                        pollFailures.suppressed(), e.toString());
                }
            }
        }, POLL_INTERVAL_MS, POLL_INTERVAL_MS, TimeUnit.MILLISECONDS);
    }

    public void shutdown() {
        polling.set(false);
        pollExecutor.shutdownNow();
        callbacks.clear();
        ingressSubIds.clear();
    }
}
