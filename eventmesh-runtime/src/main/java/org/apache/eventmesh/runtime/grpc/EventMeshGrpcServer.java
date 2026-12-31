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

package org.apache.eventmesh.runtime.grpc;

import org.apache.eventmesh.common.protocol.SubscriptionItem;
import org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent;
import org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEventBatch;
import org.apache.eventmesh.common.protocol.grpc.cloudevents.ConsumerServiceGrpc;
import org.apache.eventmesh.common.protocol.grpc.cloudevents.HeartbeatServiceGrpc;
import org.apache.eventmesh.common.protocol.grpc.cloudevents.PublisherServiceGrpc;
import org.apache.eventmesh.common.protocol.grpc.common.ProtocolKey;
import org.apache.eventmesh.common.protocol.grpc.common.StatusCode;
import org.apache.eventmesh.common.util.JsonUtils;
import org.apache.eventmesh.common.util.UrlGuard;
import org.apache.eventmesh.runtime.contract.AckCallback;
import org.apache.eventmesh.runtime.delivery.CloudEventSerializer;
import org.apache.eventmesh.runtime.delivery.HttpCaller;
import org.apache.eventmesh.runtime.delivery.WebHookChannel;
import org.apache.eventmesh.runtime.edge.AckStateMachine;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.push.BufferedEvent;
import org.apache.eventmesh.runtime.push.PushService;
import org.apache.eventmesh.runtime.subscription.DistributionMode;

import java.io.IOException;
import java.net.InetSocketAddress;
import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;

import io.grpc.Server;
import io.grpc.stub.StreamObserver;

import com.fasterxml.jackson.core.type.TypeReference;
import com.google.protobuf.Empty;

import lombok.extern.slf4j.Slf4j;

/**
 * The legacy SDK gRPC protocol compatibility bridge (issue #5411): serves
 * {@code org.apache.eventmesh.cloudevents.v1.PublisherService/ConsumerService/HeartbeatService} on
 * the reserved port {@code eventmesh.grpc.port} (1.x default 10205), mapping everything onto the
 * v2 ingress path - no second messaging engine, the same {@link UniIngressService} the HTTP plane
 * uses (WAL durability, at-least-once delivery, shared retry/DLQ).
 *
 * <p>Opt-in like the WS port: {@code eventmesh.grpc.port} unset / 0 = disabled. Graceful shutdown
 * with the application lifecycle.</p>
 *
 * <p>Mapping summary (compat table in docs/feature/protocols.md):</p>
 * <ul>
 *   <li>publish / batchPublish / publishOneWay / batchPublishOneWay -&gt; proto CloudEvent mapped to
 *       v2 and persisted via {@code UniIngressService.publish} (topic = proto {@code subject}).</li>
 *   <li>requestReply -&gt; the v2 request/reply correlation ({@code UniIngressService.request});
 *       the reply maps back to a proto CloudEvent. Legacy {@code Response} codes on errors.</li>
 *   <li>subscribe (webhook url) -&gt; a {@link WebHookChannel} push target + v2 subscriptions
 *       (LOAD_BALANCE for the SDK's default CLUSTERING, BROADCAST for BROADCASTING).</li>
 *   <li>subscribeStream (bidi) -&gt; a {@link GrpcStreamChannel} push target pumping the v2 push
 *       pipeline into the stream; client ACKs ride back as stream replies.</li>
 *   <li>heartbeat -&gt; refreshes the {@link GrpcClientRegistry} TTL; the reaper unsubscribes
 *       stale clients (same model as the agent plane).</li>
 * </ul>
 */
@Slf4j
public class EventMeshGrpcServer {

    /** Attribute key carrying the delivery id on stream pushes (client echoes it to ACK). */
    public static final String DELIVERY_ID_ATTR = "emdeliveryid";

    /** #5484: attribute key on the subscribe response carrying the random webhook secret. */
    public static final String WEBHOOK_SECRET_ATTR = "emwebhooksecret";

    private final UniIngressService ingress;
    private final int port;
    private final HttpCaller httpCaller;
    private final CloudEventSerializer serializer;

    /** #5484: optional bearer token for the whole bridge; null = open (dev only, boot logs it). */
    private volatile String token;
    /** #5484: deny-by-default webhook URL policy; null = reject every webhook subscribe. */
    private volatile UrlGuard webhookGuard;
    /**
     * #5484: server TLS material for the bridge (item 1). Null = plaintext (the dev/test
     * default); production sets it from the shared {@code eventmesh.tls.*} properties.
     */
    private volatile io.grpc.netty.shaded.io.netty.handler.ssl.SslContext tlsContext;
    private Server server;
    private GrpcClientRegistry clientRegistry = new GrpcClientRegistry();
    private ScheduledExecutorService reaper;
    /** Pending stream deliveries: deliveryId -> ACK callback (fired on client stream ACK). */
    private final Map<String, AckCallback> pendingStreamAcks = new ConcurrentHashMap<>();
    /** Per-client stream channel (latest stream wins), for push targeting. */
    private final Map<String, GrpcStreamChannel> streamChannels = new ConcurrentHashMap<>();
    /** #5484: per-subscription webhook secrets (256-bit, hex). */
    private final SecureRandom webhookRandom = new SecureRandom();

    public EventMeshGrpcServer(UniIngressService ingress, int port,
        HttpCaller httpCaller, CloudEventSerializer serializer) {
        this.ingress = ingress;
        this.port = port;
        this.httpCaller = httpCaller;
        this.serializer = serializer;
    }

    /** #5484: require {@code Authorization: Bearer <token>} on every gRPC call. */
    public EventMeshGrpcServer withToken(String token) {
        this.token = token;
        return this;
    }

    /**
     * #5484: install the deny-by-default webhook URL policy (SSRF). Without a guard, webhook
     * subscriptions are refused — a subscriber-chosen URL is attacker-controlled input.
     */
    public EventMeshGrpcServer withWebhookGuard(UrlGuard guard) {
        this.webhookGuard = guard;
        return this;
    }

    /** #5484: serve the bridge over TLS with the given server context; default is plaintext. */
    public EventMeshGrpcServer withTls(io.grpc.netty.shaded.io.netty.handler.ssl.SslContext tlsContext) {
        this.tlsContext = tlsContext;
        return this;
    }

    /** Bind and start serving. Returns the actual bound port. */
    public int start() throws IOException {
        io.grpc.netty.shaded.io.grpc.netty.NettyServerBuilder builder =
            io.grpc.netty.shaded.io.grpc.netty.NettyServerBuilder.forPort(port)
                .addService(new PublisherImpl())
                .addService(new ConsumerImpl())
                .addService(new HeartbeatImpl());
        if (token != null && !token.isEmpty()) {
            builder.intercept(new GrpcAuthInterceptor(token, ingress.getMetrics()));
        } else {
            log.warn("legacy gRPC bridge starting WITHOUT a token (eventmesh.grpc.token unset): "
                + "every publish/subscribe is open — dev-only configuration");
        }
        if (tlsContext != null) {
            // #5484: TLS on the bridge (grpc-netty's SslContext; built by the caller from the
            // shared eventmesh.tls.* material via TlsContextFactory/GrpcSslContexts).
            builder.sslContext(tlsContext);
        }
        server = builder
            .build()
            .start();
        // Eviction reaper: same TTL model as the agent plane; unsubscribe dead gRPC clients.
        clientRegistry.addEvictionListener(clientId -> {
            ingress.unsubscribeByClient(clientId);
            GrpcStreamChannel channel = streamChannels.remove(clientId);
            if (channel != null) {
                channel.close();
            }
        });
        reaper = Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "em-grpc-reaper");
            t.setDaemon(true);
            return t;
        });
        reaper.scheduleAtFixedRate(clientRegistry::reapStale, 30, 30, TimeUnit.SECONDS);
        int bound = server.getPort();
        log.info("legacy gRPC bridge started on port {} ({} clients capacity)", bound,
            InetSocketAddress.createUnresolved("localhost", bound).getPort());
        return bound;
    }

    /** Graceful shutdown with the application lifecycle. */
    public void stop() {
        if (reaper != null) {
            reaper.shutdownNow();
        }
        if (server != null) {
            server.shutdown();
            try {
                if (!server.awaitTermination(5, TimeUnit.SECONDS)) {
                    server.shutdownNow();
                }
            } catch (InterruptedException e) {
                server.shutdownNow();
                Thread.currentThread().interrupt();
            }
        }
        log.info("legacy gRPC bridge stopped");
    }

    public int port() {
        return server == null ? -1 : server.getPort();
    }

    // ------------------------------------------------------------------
    // PublisherService
    // ------------------------------------------------------------------

    private final class PublisherImpl extends PublisherServiceGrpc.PublisherServiceImplBase {

        @Override
        public void publish(CloudEvent request, StreamObserver<CloudEvent> responseObserver) {
            try {
                String topic = GrpcCloudEventMapper.topicOf(request);
                if (topic.isEmpty()) {
                    responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                        StatusCode.EVENTMESH_PROTOCOL_BODY_ERR, "missing subject(topic)"));
                    responseObserver.onCompleted();
                    return;
                }
                ingress.publish(topic, GrpcCloudEventMapper.toV2(request))
                    .whenComplete((v, err) -> {
                        if (err != null) {
                            responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                                StatusCode.EVENTMESH_SEND_ASYNC_MSG_ERR, err.toString()));
                        } else {
                            responseObserver.onNext(GrpcCloudEventMapper.okResponse());
                        }
                        responseObserver.onCompleted();
                    });
            } catch (RuntimeException e) {
                responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                    StatusCode.EVENTMESH_RUNTIME_ERR, e.toString()));
                responseObserver.onCompleted();
            }
        }

        @Override
        public void batchPublish(CloudEventBatch request, StreamObserver<CloudEvent> responseObserver) {
            publishBatchInternal(request, responseObserver, false);
        }

        @Override
        public void publishOneWay(CloudEvent request, StreamObserver<Empty> responseObserver) {
            String topic = GrpcCloudEventMapper.topicOf(request);
            if (topic.isEmpty()) {
                responseObserver.onError(new IllegalArgumentException("missing subject(topic)"));
                return;
            }
            ingress.publish(topic, GrpcCloudEventMapper.toV2(request));
            responseObserver.onNext(Empty.getDefaultInstance());
            responseObserver.onCompleted();
        }

        @Override
        public void batchPublishOneWay(CloudEventBatch request, StreamObserver<Empty> responseObserver) {
            publishBatchInternal(request, null, true);
            responseObserver.onNext(Empty.getDefaultInstance());
            responseObserver.onCompleted();
        }

        @SuppressWarnings("rawtypes")
        private void publishBatchInternal(CloudEventBatch request,
            StreamObserver<CloudEvent> responseObserver, boolean oneWay) {
            try {
                if (request.getEventsCount() == 0) {
                    if (!oneWay) {
                        responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                            StatusCode.EVENTMESH_PROTOCOL_BODY_ERR, "empty batch"));
                        responseObserver.onCompleted();
                    }
                    return;
                }
                // #5484: a batch is only uniform if every event targets the same subject — the
                // old code published the WHOLE batch under getEvents(0)'s topic, silently
                // misrouting events whose subjects differed.
                List<io.cloudevents.CloudEvent> events = new ArrayList<>(request.getEventsCount());
                List<String> topics = new ArrayList<>(request.getEventsCount());
                for (CloudEvent proto : request.getEventsList()) {
                    events.add(GrpcCloudEventMapper.toV2(proto));
                    topics.add(GrpcCloudEventMapper.topicOf(proto));
                }
                if (topics.contains("")) {
                    // Any event without a subject would be misrouted by a batch publish.
                    if (!oneWay) {
                        responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                            StatusCode.EVENTMESH_PROTOCOL_BODY_ERR,
                            "batch contains events with missing subject(topic)"));
                        responseObserver.onCompleted();
                    }
                    return;
                }
                String firstTopic = topics.get(0);
                boolean mixed = false;
                for (String t : topics) {
                    if (!t.equals(firstTopic)) {
                        mixed = true;
                        break;
                    }
                }
                CompletableFuture<Void> done;
                if (!mixed) {
                    done = ingress.publishBatch(firstTopic, events);
                } else {
                    // #5484: mixed-topic batches are split into one publishBatch per topic
                    // (order preserved), chained so the response covers the whole request.
                    LinkedHashMap<String, List<io.cloudevents.CloudEvent>> byTopic = new LinkedHashMap<>();
                    for (int i = 0; i < events.size(); i++) {
                        byTopic.computeIfAbsent(topics.get(i), k -> new ArrayList<>()).add(events.get(i));
                    }
                    CompletableFuture<Void> all = CompletableFuture.completedFuture(null);
                    for (Map.Entry<String, List<io.cloudevents.CloudEvent>> entry : byTopic.entrySet()) {
                        all = all.thenCompose(v -> ingress.publishBatch(entry.getKey(), entry.getValue()));
                    }
                    done = all;
                }
                if (oneWay) {
                    return;
                }
                done.whenComplete((v, err) -> {
                    if (err != null) {
                        responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                            StatusCode.EVENTMESH_BATCH_PUBLISH_ERR, err.toString()));
                    } else {
                        responseObserver.onNext(GrpcCloudEventMapper.okResponse());
                    }
                    responseObserver.onCompleted();
                });
            } catch (RuntimeException e) {
                if (!oneWay) {
                    responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                        StatusCode.EVENTMESH_RUNTIME_ERR, e.toString()));
                    responseObserver.onCompleted();
                }
            }
        }

        @Override
        public void requestReply(CloudEvent request, StreamObserver<CloudEvent> responseObserver) {
            try {
                String topic = GrpcCloudEventMapper.topicOf(request);
                if (topic.isEmpty()) {
                    responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                        StatusCode.EVENTMESH_PROTOCOL_BODY_ERR, "missing subject(topic)"));
                    responseObserver.onCompleted();
                    return;
                }
                io.cloudevents.CloudEvent reply = ingress.request(
                    topic, GrpcCloudEventMapper.toV2(request), ttlOf(request));
                responseObserver.onNext(GrpcCloudEventMapper.toProto(reply));
                responseObserver.onCompleted();
            } catch (Exception e) {
                responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                    StatusCode.EVENTMESH_REQUEST_REPLY_MSG_ERR, e.toString()));
                responseObserver.onCompleted();
            }
        }

        /** The legacy TTL attribute (ms) drives the request/reply timeout; default 10s like 1.x. */
        private long ttlOf(CloudEvent request) {
            String ttl = org.apache.eventmesh.common.protocol.grpc.common.EventMeshCloudEventUtils
                .getTtl(request, "");
            try {
                return ttl.isEmpty() ? 10_000L : Long.parseLong(ttl);
            } catch (NumberFormatException e) {
                return 10_000L;
            }
        }
    }

    // ------------------------------------------------------------------
    // ConsumerService
    // ------------------------------------------------------------------

    private final class ConsumerImpl extends ConsumerServiceGrpc.ConsumerServiceImplBase {

        @Override
        public void subscribe(CloudEvent request, StreamObserver<CloudEvent> responseObserver) {
            try {
                String url = GrpcCloudEventMapper.urlOf(request);
                if (url.isEmpty() || "grpc_stream".equals(url)) {
                    // A unary subscribe without a webhook URL is invalid - stream subs go through
                    // subscribeStream.
                    responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                        StatusCode.EVENTMESH_SUBSCRIBE_ERR, "missing url (webhook)"));
                    responseObserver.onCompleted();
                    return;
                }
                // #5484: the subscriber-chosen URL is attacker-controlled — validate it before any
                // delivery can reach it. Without a configured allow-list the guard refuses.
                UrlGuard guard = webhookGuard;
                if (guard == null) {
                    responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                        StatusCode.EVENTMESH_SUBSCRIBE_ERR,
                        "webhook url rejected: no allow-list configured (eventmesh.grpc.webhook.allowHosts)"));
                    responseObserver.onCompleted();
                    return;
                }
                try {
                    guard.validate(java.net.URI.create(url));
                } catch (RuntimeException e) {
                    responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                        StatusCode.EVENTMESH_SUBSCRIBE_ERR, "webhook url rejected: " + e.getMessage()));
                    responseObserver.onCompleted();
                    return;
                }
                String secret = webhookSecret();
                String clientId = subscribeAll(request, new WebHookChannel(
                    url, secret, httpCaller, serializer));
                // #5484: the fresh random secret rides back on the subscribe response so the
                // receiver can verify X-Em-Signature on every push. (Legacy SDKs ignore the
                // extra attribute; webhook receivers read it from the envelope directly.)
                responseObserver.onNext(GrpcCloudEventMapper.withAttribute(
                    GrpcCloudEventMapper.okResponse(), WEBHOOK_SECRET_ATTR, secret));
                responseObserver.onCompleted();
                log.info("grpc webhook subscriber: clientId={} url={}", clientId, url);
            } catch (RuntimeException e) {
                responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                    StatusCode.EVENTMESH_SUBSCRIBE_ERR, e.toString()));
                responseObserver.onCompleted();
            }
        }

        @Override
        public void unsubscribe(CloudEvent request, StreamObserver<CloudEvent> responseObserver) {
            try {
                String group = GrpcCloudEventMapper.consumerGroupOf(request);
                String env = org.apache.eventmesh.common.protocol.grpc.common.EventMeshCloudEventUtils
                    .getEnv(request, "");
                String idc = org.apache.eventmesh.common.protocol.grpc.common.EventMeshCloudEventUtils
                    .getIdc(request, "");
                String clientId = clientId(group, env, idc);
                Set<String> topics = topicsOf(request);
                int removed = 0;
                for (String topic : topics) {
                    if (ingress.unsubscribe(topic, clientId)) {
                        removed++;
                    }
                }
                clientRegistry.deregister(clientId);
                GrpcStreamChannel channel = streamChannels.remove(clientId);
                if (channel != null) {
                    channel.close();
                }
                responseObserver.onNext(GrpcCloudEventMapper.okResponse());
                responseObserver.onCompleted();
                log.info("grpc unsubscribe: clientId={} topics={} removed={}", clientId, topics, removed);
            } catch (RuntimeException e) {
                responseObserver.onNext(GrpcCloudEventMapper.errorResponse(
                    StatusCode.EVENTMESH_UNSUBSCRIBE_ERR, e.toString()));
                responseObserver.onCompleted();
            }
        }

        /**
         * subscribeStream (bidi): the first inbound message carries the subscription (same
         * envelope as unary subscribe); every later message is either a reply (SUB_REPLY_MESSAGE)
         * or an ACK ({@link #DELIVERY_ID_ATTR} echoed). Push goes through the v2 dispatcher onto
         * the {@link GrpcStreamChannel}.
         */
        @Override
        public StreamObserver<CloudEvent> subscribeStream(StreamObserver<CloudEvent> responseObserver) {
            return new StreamObserver<CloudEvent>() {

                private String clientId;

                @Override
                public void onNext(CloudEvent message) {
                    boolean isAck = message.getAttributesMap().containsKey(DELIVERY_ID_ATTR)
                        && !message.getAttributesMap().containsKey(ProtocolKey.SUB_MESSAGE_TYPE);
                    if (isAck) {
                        ackFromClient(message, clientId);
                        return;
                    }
                    if (clientId == null) {
                        // first message = the subscription envelope
                        GrpcStreamChannel channel = new GrpcStreamChannel(responseObserver);
                        clientId = subscribeAll(message, channel);
                        streamChannels.put(clientId, channel);
                        // acknowledge the subscription itself (1.x sent an ack envelope)
                        synchronized (responseObserver) {
                            responseObserver.onNext(GrpcCloudEventMapper.okResponse());
                        }
                    } else {
                        // later non-ack messages: a reply to a request/reply event routed over
                        // the stream - correlate via emcorrelationid if present.
                        String correlationId = attr(message, UniIngressService.EXT_CORRELATION_ID);
                        if (correlationId != null && !correlationId.isEmpty()) {
                            ingress.reply(correlationId, GrpcCloudEventMapper.toV2(message));
                        }
                    }
                }

                @Override
                public void onError(Throwable t) {
                    closeStream();
                    log.info("grpc subscribeStream error: {}", t.toString());
                }

                @Override
                public void onCompleted() {
                    closeStream();
                }

                private void closeStream() {
                    if (clientId != null) {
                        // Stays in the map, closed, so heartbeats stop refreshing the subscription.
                        GrpcStreamChannel channel = streamChannels.get(clientId);
                        if (channel != null) {
                            channel.close();
                        }
                    }
                }
            };
        }

        private String attr(CloudEvent message, String key) {
            CloudEvent.CloudEventAttributeValue v = message.getAttributesMap().get(key);
            return v == null ? null : v.getCeString();
        }

        /** Fire the pending stream ACK when the client echoes the delivery id back. */
        private void ackFromClient(CloudEvent message, String clientId) {
            String deliveryId = attr(message, DELIVERY_ID_ATTR);
            AckCallback callback = deliveryId == null ? null : pendingStreamAcks.remove(deliveryId);
            if (callback != null) {
                callback.ack();
            } else {
                // Fallback: long-polling style ACK via the ingress (delivery ids are shared).
                // #5711: the shared ACK state machine applies the ownership check and fenced outcome.
                AckStateMachine.Result result = AckStateMachine.acknowledge(ingress, deliveryId, clientId);
                if (!result.accepted()) {
                    log.debug("grpc stream ack not accepted from {}: {} ({})",
                        clientId, result.message(), result.outcome());
                }
            }
        }

        /**
         * Shared subscribe path: parse the subscription items, register the client + push channel,
         * map each topic to a v2 subscription. Returns the derived clientId.
         */
        private String subscribeAll(CloudEvent request,
            org.apache.eventmesh.runtime.contract.PushChannel channel) {
            String group = GrpcCloudEventMapper.consumerGroupOf(request);
            String env = org.apache.eventmesh.common.protocol.grpc.common.EventMeshCloudEventUtils
                .getEnv(request, "");
            String idc = org.apache.eventmesh.common.protocol.grpc.common.EventMeshCloudEventUtils
                .getIdc(request, "");
            String clientId = clientId(group, env, idc);
            clientRegistry.register(clientId, group);
            // The new channel replaces any earlier stream; subscribeStream adds its own afterwards.
            streamChannels.remove(clientId);
            ingress.registerChannel(clientId, channel);
            for (SubscriptionItem item : itemsOf(request)) {
                DistributionMode mode = item != null && item.getMode() != null
                    && "BROADCASTING".equals(item.getMode().getMode())
                    ? DistributionMode.BROADCAST : DistributionMode.LOAD_BALANCE;
                ingress.subscribe(item.getTopic(), clientId, mode, null);
            }
            return clientId;
        }

        /** The 1.x clientId derivation: consumerGroup + env + idc (issue #5411 item 3). */
        private String clientId(String group, String env, String idc) {
            return group + "-" + env + "-" + idc;
        }

        private Set<String> topicsOf(CloudEvent request) {
            Set<String> topics = new HashSet<>();
            for (SubscriptionItem item : itemsOf(request)) {
                topics.add(item.getTopic());
            }
            return topics;
        }

        private List<SubscriptionItem> itemsOf(CloudEvent request) {
            String json = request.getTextData();
            if (json == null || json.isEmpty()) {
                return java.util.Collections.emptyList();
            }
            return JsonUtils.parseTypeReferenceObject(json,
                new TypeReference<Set<SubscriptionItem>>() {
                }) == null ? java.util.Collections.emptyList()
                    : new java.util.ArrayList<>(JsonUtils.parseTypeReferenceObject(json,
                        new TypeReference<Set<SubscriptionItem>>() {
                        }));
        }
    }

    // ------------------------------------------------------------------
    // HeartbeatService
    // ------------------------------------------------------------------

    private final class HeartbeatImpl extends HeartbeatServiceGrpc.HeartbeatServiceImplBase {

        @Override
        public void heartbeat(CloudEvent request, StreamObserver<CloudEvent> responseObserver) {
            String group = GrpcCloudEventMapper.consumerGroupOf(request);
            String env = org.apache.eventmesh.common.protocol.grpc.common.EventMeshCloudEventUtils
                .getEnv(request, "");
            String idc = org.apache.eventmesh.common.protocol.grpc.common.EventMeshCloudEventUtils
                .getIdc(request, "");
            String clientId = new ConsumerImpl().clientId(group, env, idc);
            boolean known = clientRegistry.heartbeat(clientId);
            if (!known) {
                // 1.x answered CLIENT_RESUBSCRIBE for unknown clients - the SDK resubscribes.
                responseObserver.onNext(GrpcCloudEventMapper.response(
                    StatusCode.CLIENT_RESUBSCRIBE.getRetCode(),
                    StatusCode.CLIENT_RESUBSCRIBE.getErrMsg()));
                responseObserver.onCompleted();
                return;
            }
            // Push clients never poll, so the heartbeat is what keeps their subscriptions from
            // expiring. Webhook clients have no stream; a client whose stream closed must expire.
            GrpcStreamChannel stream = streamChannels.get(clientId);
            if (stream == null || stream.isOpen()) {
                ingress.getSubscriptionManager().heartbeatClient(clientId);
            }
            responseObserver.onNext(GrpcCloudEventMapper.okResponse());
            responseObserver.onCompleted();
        }
    }

    /**
     * #5484: a fresh 256-bit random secret per webhook subscription (hex, 64 chars) — the constant
     * "eventmesh-grpc-webhook" let anyone forge deliveries to any receiver that verified
     * signatures with the published default. Generated here; the caller is expected to hand it to
     * the receiver out-of-band (the SDK does not carry it back over the wire).
     */
    private String webhookSecret() {
        byte[] raw = new byte[32];
        webhookRandom.nextBytes(raw);
        StringBuilder hex = new StringBuilder(raw.length * 2);
        for (byte b : raw) {
            hex.append(String.format("%02x", b));
        }
        return hex.toString();
    }

    // ---- test accessors ----

    GrpcClientRegistry registryForTest() {
        return clientRegistry;
    }

    Map<String, AckCallback> pendingStreamAcksForTest() {
        return pendingStreamAcks;
    }

    PushService pushServiceForTest() {
        return ingress.getPushService();
    }

    List<BufferedEvent> pollForTest(String clientId, int max, long timeoutMs) {
        return ingress.poll(clientId, max, timeoutMs);
    }

    Map<String, GrpcStreamChannel> streamChannelsForTest() {
        return streamChannels;
    }

    Map<String, AckCallback> streamAckRegistry() {
        return pendingStreamAcks;
    }

    @SuppressWarnings("unused")
    private Map<String, String> diagnosticSnapshot() {
        Map<String, String> snap = new HashMap<>();
        snap.put("clients", Integer.toString(clientRegistry.size()));
        snap.put("streamChannels", Long.toString(streamChannels.values().stream().filter(GrpcStreamChannel::isOpen).count()));
        return snap;
    }
}
