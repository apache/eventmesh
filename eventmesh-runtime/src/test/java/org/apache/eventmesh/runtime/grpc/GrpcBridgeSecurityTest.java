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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.util.UrlGuard;
import org.apache.eventmesh.runtime.boot.UniRuntime;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;

import java.net.URI;
import java.util.List;
import java.util.Set;
import java.util.concurrent.TimeUnit;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

import io.grpc.ManagedChannel;
import io.grpc.Metadata;
import io.grpc.Status;
import io.grpc.StatusRuntimeException;
import io.grpc.stub.MetadataUtils;

import org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEventBatch;
import org.apache.eventmesh.common.protocol.grpc.cloudevents.PublisherServiceGrpc;

/**
 * Issue #5484 acceptance tests for the legacy gRPC bridge security fixes:
 * <ol>
 *   <li>an unauthenticated call is rejected when a token is set (item 1);</li>
 *   <li>a private-IP webhook URL is rejected by the deny-by-default URL guard (item 2);</li>
 *   <li>a stale timestamp is detectable — the HMAC covers {@code ts + "." + body} (item 4);</li>
 *   <li>a mixed-topic batch is split, each event routed to its own subject (item 5).</li>
 * </ol>
 *
 * <p>Drives the real wire protocol with the plain generated stubs (channel + blocking stub with
 * attached/replaced metadata), so no SDK config plumbing is needed to vary the Authorization
 * header per call.</p>
 */
class GrpcBridgeSecurityTest {

    private static final String TOKEN = "it-grpc-token";

    private UniRuntime runtime;
    private EventMeshGrpcServer grpc;
    private int port;
    private ManagedChannel channel;
    private InMemoryStorage storage;

    @BeforeEach
    void boot() throws Exception {
        storage = new InMemoryStorage();
        runtime = new UniRuntime(storage, new InMemoryOffsetStore(), 50L, 200L, 100, 500L);
        runtime.withStorageConfig(new java.util.Properties());
        runtime.start();

        // The host IS in the allow-list — so the rejection that must fire is the private-address
        // one, not the allow-list one (that is the interesting #5484 property: allow-listed names
        // that resolve to loopback/metadata addresses are still refused).
        UrlGuard guard = new UrlGuard(Set.of("example.com", "127.0.0.1"), false, Set.of(80, 8080, 443));
        grpc = new EventMeshGrpcServer(runtime.ingress(), 0,
            (url, body, headers) -> 200,
            event -> event.getData() == null ? new byte[0] : event.getData().toBytes())
            .withToken(TOKEN)
            .withWebhookGuard(guard);
        port = grpc.start();
        channel = io.grpc.ManagedChannelBuilder.forAddress("127.0.0.1", port)
            .usePlaintext().build();
    }

    @AfterEach
    void shutdown() {
        if (channel != null) {
            channel.shutdownNow();
        }
        if (grpc != null) {
            grpc.stop();
        }
        if (runtime != null) {
            runtime.shutdown();
        }
    }

    /** Item 1 acceptance: without a token the call fails with UNAUTHENTICATED. */
    @Test
    void unauthenticatedCallIsRejected() {
        PublisherServiceGrpc.PublisherServiceBlockingStub stub =
            PublisherServiceGrpc.newBlockingStub(channel);
        StatusRuntimeException e = assertThrows(StatusRuntimeException.class,
            () -> stub.publish(protoEvent("t-auth", "e-1")));
        assertEquals(Status.Code.UNAUTHENTICATED, e.getStatus().getCode(),
            "a call without Authorization must be rejected, got: " + e.getStatus());
    }

    /** Item 1: a wrong token is rejected the same way; the right token gets through. */
    @Test
    void wrongTokenIsRejectedAndRightTokenPasses() {
        Metadata bad = new Metadata();
        bad.put(GrpcAuthInterceptor.AUTHORIZATION, "Bearer wrong-token");
        PublisherServiceGrpc.PublisherServiceBlockingStub withBad =
            PublisherServiceGrpc.newBlockingStub(channel).withInterceptors(
                io.grpc.stub.MetadataUtils.newAttachHeadersInterceptor(bad));
        StatusRuntimeException e = assertThrows(StatusRuntimeException.class,
            () -> withBad.publish(protoEvent("t-auth2", "e-1")));
        assertEquals(Status.Code.UNAUTHENTICATED, e.getStatus().getCode());

        Metadata good = new Metadata();
        good.put(GrpcAuthInterceptor.AUTHORIZATION, "Bearer " + TOKEN);
        PublisherServiceGrpc.PublisherServiceBlockingStub withGood =
            PublisherServiceGrpc.newBlockingStub(channel).withInterceptors(
                io.grpc.stub.MetadataUtils.newAttachHeadersInterceptor(good));
        org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent resp = withGood.publish(
            protoEvent("t-auth2", "e-1"));
        assertNotNull(resp);
    }

    /** Item 2 acceptance: a private-IP webhook URL is rejected at subscribe time. */
    @Test
    void privateIpWebhookUrlIsRejected() {
        org.apache.eventmesh.common.protocol.grpc.cloudevents.ConsumerServiceGrpc.ConsumerServiceBlockingStub consumer =
            org.apache.eventmesh.common.protocol.grpc.cloudevents.ConsumerServiceGrpc.newBlockingStub(channel)
                .withDeadlineAfter(5, TimeUnit.SECONDS);
        Metadata good = new Metadata();
        good.put(GrpcAuthInterceptor.AUTHORIZATION, "Bearer " + TOKEN);
        consumer = consumer.withInterceptors(io.grpc.stub.MetadataUtils.newAttachHeadersInterceptor(good));

        org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent subscribe =
            org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent.newBuilder()
                .setId("sub-1").setSource("/it").setSpecVersion("1.0").setType("it.event")
                .putAttributes("url", org.apache.eventmesh.common.protocol.grpc.cloudevents
                    .CloudEvent.CloudEventAttributeValue.newBuilder()
                    .setCeString("http://127.0.0.1:8080/hook").build())
                .putAttributes("consumerGroup", org.apache.eventmesh.common.protocol.grpc.cloudevents
                    .CloudEvent.CloudEventAttributeValue.newBuilder().setCeString("cg").build())
                .setTextData("[{\"topic\":\"t-webhook\",\"mode\":\"CLUSTERING\",\"type\":\"ASYNC\"}]")
                .build();
        org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent resp = consumer.subscribe(subscribe);
        // The bridge answers the legacy envelope (not an RPC error) — the rejection is in the code.
        String code = resp.getAttributesMap().get("statuscode") == null ? ""
            : resp.getAttributesMap().get("statuscode").getCeString();
        assertNotEquals("0", code, "a private-IP webhook must not be accepted, got: " + resp);
        assertTrue(code.startsWith("1") || !code.isEmpty(), "expected a non-success code, got: " + code);
        assertTrue(resp.toString().contains("non-public") || resp.toString().contains("rejected"),
            "the rejection must name the URL policy, got: " + resp);
    }

    /** Item 3 acceptance: each webhook subscription gets a fresh random secret, not a constant. */
    @Test
    void webhookSubscriptionsGetRandomSecrets() {
        // Two subscriptions to the SAME allow-listed public URL (guard passes; the HttpCaller
        // stub answers 200 without any network) must not share a secret, and neither may be the
        // old constant "eventmesh-grpc-webhook".
        org.apache.eventmesh.common.protocol.grpc.cloudevents.ConsumerServiceGrpc.ConsumerServiceBlockingStub consumer =
            org.apache.eventmesh.common.protocol.grpc.cloudevents.ConsumerServiceGrpc.newBlockingStub(channel)
                .withDeadlineAfter(5, TimeUnit.SECONDS);
        Metadata good = new Metadata();
        good.put(GrpcAuthInterceptor.AUTHORIZATION, "Bearer " + TOKEN);
        consumer = consumer.withInterceptors(io.grpc.stub.MetadataUtils.newAttachHeadersInterceptor(good));

        String secret1 = subscribeAndExtractSecret(consumer, "https://example.com/hook1");
        String secret2 = subscribeAndExtractSecret(consumer, "https://example.com/hook2");
        assertNotNull(secret1, "the subscribe response must carry the per-subscription secret");
        assertEquals(64, secret1.length(), "the secret is a 256-bit hex string");
        assertNotEquals(secret1, secret2, "two subscriptions must not share a secret");
        assertNotEquals("eventmesh-grpc-webhook", secret1, "the old constant secret must be gone");
    }

    private String subscribeAndExtractSecret(
        org.apache.eventmesh.common.protocol.grpc.cloudevents.ConsumerServiceGrpc.ConsumerServiceBlockingStub consumer,
        String url) {
        org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent subscribe =
            org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent.newBuilder()
                .setId("sub-" + url.hashCode()).setSource("/it").setSpecVersion("1.0")
                .setType("it.event")
                .putAttributes("url", org.apache.eventmesh.common.protocol.grpc.cloudevents
                    .CloudEvent.CloudEventAttributeValue.newBuilder().setCeString(url).build())
                .putAttributes("consumerGroup", org.apache.eventmesh.common.protocol.grpc.cloudevents
                    .CloudEvent.CloudEventAttributeValue.newBuilder().setCeString("cg").build())
                .setTextData("[{\"topic\":\"t-webhook-" + url.hashCode()
                    + "\",\"mode\":\"CLUSTERING\",\"type\":\"ASYNC\"}]")
                .build();
        org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent resp = consumer.subscribe(subscribe);
        org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent.CloudEventAttributeValue v =
            resp.getAttributesMap().get(EventMeshGrpcServer.WEBHOOK_SECRET_ATTR);
        return v == null ? null : v.getCeString();
    }

    /** Item 4 acceptance: a stale timestamp breaks the signature (replayed POST is detectable). */
    @Test
    void staleTimestampBreaksSignatureSoReplayIsDetectable() {
        // Receiver-side proof at the WebHookChannel level: the posted signature covers
        // ts + "." + body, so a receiver recomputing with a shifted (replayed) timestamp
        // gets a different MAC and rejects.
        org.apache.eventmesh.runtime.delivery.WebHookChannel hook =
            new org.apache.eventmesh.runtime.delivery.WebHookChannel(
                "https://svc/hook", "s3cret",
                (url, body, headers) -> 200,
                event -> event.getId().getBytes(java.nio.charset.StandardCharsets.UTF_8),
                () -> 1_000L);
        byte[] body = "payload".getBytes(java.nio.charset.StandardCharsets.UTF_8);
        String posted = hook.sign(body, 1_000L);
        String replayed = hook.sign(body, 1_000L - 60_000L);
        assertNotEquals(posted, replayed, "a shifted timestamp must change the signature");
    }

    /** Item 5 acceptance: a mixed-topic batch is split and each event lands on its own subject. */
    @Test
    void mixedTopicBatchIsSplitPerTopic() throws Exception {
        Metadata good = new Metadata();
        good.put(GrpcAuthInterceptor.AUTHORIZATION, "Bearer " + TOKEN);
        PublisherServiceGrpc.PublisherServiceBlockingStub stub =
            PublisherServiceGrpc.newBlockingStub(channel).withInterceptors(
                io.grpc.stub.MetadataUtils.newAttachHeadersInterceptor(good));

        CloudEventBatch batch = CloudEventBatch.newBuilder()
            .addEvents(protoEvent("topic-a", "m-1"))
            .addEvents(protoEvent("topic-b", "m-2"))
            .addEvents(protoEvent("topic-a", "m-3"))
            .build();
        org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent resp =
            stub.batchPublish(batch);
        assertNotNull(resp);
        String code = resp.getAttributesMap().get("statuscode") == null ? ""
            : resp.getAttributesMap().get("statuscode").getCeString();
        assertEquals("0", code, "the mixed batch must succeed after splitting, got: " + resp);

        // Each event lands on its own subject: the in-memory storage keeps a queue per topic.
        // (Frames are pulled with a retry loop because publishBatch completes asynchronously.)
        assertTrue(awaitTopicSize("topic-a", 2), "topic-a must have received 2 events");
        assertTrue(awaitTopicSize("topic-b", 1), "topic-b must have received 1 event");
    }

    /** Item 5: a batch with a missing subject is rejected, not silently misrouted. */
    @Test
    void batchWithMissingSubjectIsRejected() {
        Metadata good = new Metadata();
        good.put(GrpcAuthInterceptor.AUTHORIZATION, "Bearer " + TOKEN);
        PublisherServiceGrpc.PublisherServiceBlockingStub stub =
            PublisherServiceGrpc.newBlockingStub(channel).withInterceptors(
                io.grpc.stub.MetadataUtils.newAttachHeadersInterceptor(good));

        CloudEventBatch batch = CloudEventBatch.newBuilder()
            .addEvents(protoEvent("topic-a", "m-1"))
            .addEvents(protoEvent("", "m-2"))
            .build();
        org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent resp =
            stub.batchPublish(batch);
        String code = resp.getAttributesMap().get("statuscode") == null ? ""
            : resp.getAttributesMap().get("statuscode").getCeString();
        assertNotEquals("0", code, "a batch with a missing subject must be rejected, got: " + resp);
    }

    private boolean awaitTopicSize(String topic, int expected) throws Exception {
        long deadline = System.currentTimeMillis() + 10_000;
        int seen = 0;
        while (System.currentTimeMillis() < deadline) {
            // Drain the topic queue each round so the count reflects total events delivered,
            // not the current queue depth (the poller may have consumed earlier rounds).
            List<org.apache.eventmesh.common.wire.EventMeshFrame> frames =
                storage.poll(topic, 0, -1, 100, 100L);
            seen += frames == null ? 0 : frames.size();
            if (seen >= expected) {
                return true;
            }
            Thread.sleep(50);
        }
        return false;
    }

    private static org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent protoEvent(
        String topic, String id) {
        return org.apache.eventmesh.common.protocol.grpc.cloudevents.CloudEvent.newBuilder()
            .setId(id).setSource("/it").setSpecVersion("1.0").setType("it.event")
            .putAttributes("subject", org.apache.eventmesh.common.protocol.grpc.cloudevents
                .CloudEvent.CloudEventAttributeValue.newBuilder().setCeString(topic).build())
            .setTextData("m")
            .build();
    }

    /** Same in-memory storage fixture the other runtime ITs use (queue-per-topic). */
    private static final class InMemoryStorage implements org.apache.eventmesh.api.storage.MeshStoragePlugin {

        private final java.util.concurrent.ConcurrentHashMap<String,
            java.util.Queue<io.cloudevents.CloudEvent>> queues =
            new java.util.concurrent.ConcurrentHashMap<>();

        @Override
        public void init(java.util.Properties properties) {
        }

        @Override
        public void send(String topic, org.apache.eventmesh.common.wire.EventMeshFrame frame,
            org.apache.eventmesh.api.SendCallback callback) {
            io.cloudevents.CloudEvent event = frame.toCloudEvent();
            queues.computeIfAbsent(topic, k -> new java.util.concurrent.ConcurrentLinkedQueue<>()).offer(event);
            org.apache.eventmesh.api.SendResult r = new org.apache.eventmesh.api.SendResult();
            r.setMessageId(event.getId());
            r.setTopic(topic);
            callback.onSuccess(r);
        }

        @Override
        public java.util.List<org.apache.eventmesh.common.wire.EventMeshFrame> poll(
            String topic, int partition, long startOffset, int maxEvents, long timeoutMs) {
            java.util.Queue<io.cloudevents.CloudEvent> q = queues.get(topic);
            if (q == null) {
                return new java.util.ArrayList<>();
            }
            java.util.List<org.apache.eventmesh.common.wire.EventMeshFrame> out = new java.util.ArrayList<>();
            io.cloudevents.CloudEvent e;
            while (out.size() < maxEvents && (e = q.poll()) != null) {
                out.add(org.apache.eventmesh.common.wire.EventMeshFrame.fromCloudEvent(e));
            }
            return out;
        }

        @Override
        public void assignPartitions(String topic, java.util.List<Integer> partitions) {
        }

        @Override
        public void commitOffset(String topic, int partition, long offset) {
        }

        @Override
        public boolean isStarted() {
            return true;
        }

        @Override
        public boolean isClosed() {
            return false;
        }

        @Override
        public void start() {
        }

        @Override
        public void shutdown() {
        }
    }
}
