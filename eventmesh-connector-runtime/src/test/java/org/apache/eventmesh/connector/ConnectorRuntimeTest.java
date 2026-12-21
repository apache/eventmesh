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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.net.URI;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.Set;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

class ConnectorRuntimeTest {

    @Test
    void sourcePublishesAndCommitsAfterAccept() {
        FakeSource source = new FakeSource(Arrays.asList(event("e1"), event("e2")));
        FakeEndpoint endpoint = new FakeEndpoint();
        ConnectorRuntime runtime = new ConnectorRuntime(source, endpoint, "orders");

        assertEquals(2, runtime.runSourceOnce());
        assertEquals(2, endpoint.published.size());
        assertEquals("e2", source.lastCommitted.getId(), "commit advances to last accepted event");
    }

    @Test
    void sourceStopsAndCommitsPartialOnPublishFailure() {
        FakeSource source = new FakeSource(Arrays.asList(event("e1"), event("e2"), event("e3")));
        FakeEndpoint endpoint = new FakeEndpoint();
        endpoint.failOn = "e2"; // EventMesh rejects the second publish
        ConnectorRuntime runtime = new ConnectorRuntime(source, endpoint, "orders");

        assertEquals(1, runtime.runSourceOnce(), "publishing stops at first failure");
        assertEquals("e1", source.lastCommitted.getId(), "checkpoint only the accepted prefix");
    }

    @Test
    void sinkWritesAcksAndCommits() {
        FakeSink sink = new FakeSink();
        FakeEndpoint endpoint = new FakeEndpoint();
        endpoint.sinkBatch = Arrays.asList(
            new PollEntry("d-1", event("e1")), new PollEntry("d-2", event("e2")));
        ConnectorRuntime runtime = new ConnectorRuntime(sink, endpoint, "sink-1", 10, 0L);

        assertEquals(2, runtime.runSinkOnce());
        assertEquals(2, sink.putCount);
        assertEquals(2, sink.committedCount);
        assertTrue(endpoint.acked.contains("d-1") && endpoint.acked.contains("d-2"));
    }

    @Test
    void sinkFailureSkipsAckSoEventmeshRedelivers() {
        FakeSink sink = new FakeSink();
        sink.throwOnPut = true;
        FakeEndpoint endpoint = new FakeEndpoint();
        endpoint.sinkBatch = Arrays.asList(new PollEntry("d-1", event("e1")));
        ConnectorRuntime runtime = new ConnectorRuntime(sink, endpoint, "sink-1", 10, 0L);

        assertThrows(RuntimeException.class, runtime::runSinkOnce);
        assertTrue(endpoint.acked.isEmpty(), "no ACK on write failure → EventMesh redelivers");
        assertEquals(0, sink.committedCount);
    }

    private static CloudEvent event(String id) {
        return CloudEventBuilder.v1().withId(id).withSource(URI.create("src")).withType("t").build();
    }

    private static final class FakeSource implements SourceConnector {

        @Override
        public void init(Properties props) {
        }

        final List<CloudEvent> batch;
        CloudEvent lastCommitted;

        FakeSource(List<CloudEvent> batch) {
            this.batch = batch;
        }

        @Override
        public List<CloudEvent> poll() {
            return batch;
        }

        @Override
        public void commit(CloudEvent lastPublished) {
            lastCommitted = lastPublished;
        }
    }

    private static final class FakeSink implements SinkConnector {

        @Override
        public void init(Properties props) {
        }

        int putCount;
        int committedCount;
        boolean throwOnPut;

        @Override
        public void put(List<CloudEvent> events) {
            if (throwOnPut) {
                throw new RuntimeException("external system down");
            }
            putCount += events.size();
        }

        @Override
        public void commit(List<CloudEvent> written) {
            committedCount += written.size();
        }
    }

    private static final class FakeEndpoint implements EventMeshEndpoint {

        final List<CloudEvent> published = new ArrayList<>();
        final List<String> publishedTopics = new ArrayList<>();
        final List<String> attempted = new ArrayList<>();
        final Set<String> acked = new HashSet<>();
        String failOn;
        String throwOnPublish;
        String throwOnAck;
        boolean failDlqPublish;
        List<PollEntry> sinkBatch;

        @Override
        public boolean publish(String topic, CloudEvent event) {
            attempted.add(event.getId());
            if (topic != null && topic.endsWith("_DLQ")) {
                // Dead-letter publishes are configured separately: the poison event itself is
                // unpublishable on the source topic, but its DLQ copy must be able to succeed.
                if (failDlqPublish) {
                    return false;
                }
                published.add(event);
                publishedTopics.add(topic);
                return true;
            }
            if (throwOnPublish != null && throwOnPublish.equals(event.getId())) {
                throw new RuntimeException("simulated publish NPE for " + event.getId());
            }
            if (failOn != null && failOn.equals(event.getId())) {
                return false;
            }
            published.add(event);
            publishedTopics.add(topic);
            return true;
        }

        @Override
        public List<PollEntry> pollForSink(String sinkClientId, int maxEvents, long timeoutMs) {
            return sinkBatch;
        }

        @Override
        public boolean ack(String deliveryId) {
            if (throwOnAck != null && throwOnAck.equals(deliveryId)) {
                throw new RuntimeException("simulated ack NPE for " + deliveryId);
            }
            return acked.add(deliveryId);
        }
    }

    // ---- P0 hardening tests (issues #5231 / #5232 / #5233 follow-up) ----

    @Test
    void sourcePublishThrowsOnOneEventStopsBatchAndKeepsCheckpoint() {
        // #5442: publish throws a RuntimeException for an event in the middle of the batch.
        // The batch must stop there — e3 is never attempted — and the checkpoint must stay on the
        // last accepted event. Committing e3 would skip e2-bad forever on any source that
        // checkpoints through lastPublished, turning a transient error into permanent data loss.
        FakeSource source = new FakeSource(Arrays.asList(event("e1"), event("e2-bad"), event("e3")));
        FakeEndpoint endpoint = new FakeEndpoint();
        endpoint.throwOnPublish = "e2-bad";
        ConnectorRuntime runtime = new ConnectorRuntime(source, endpoint, "orders");

        assertEquals(1, runtime.runSourceOnce(), "only e1 is published");
        assertEquals(1, endpoint.published.size());
        assertEquals("e1", endpoint.published.get(0).getId());
        assertTrue(endpoint.attempted.contains("e2-bad"), "the failing event was attempted");
        assertFalse(endpoint.attempted.contains("e3"), "events after the failure are not attempted");
        assertEquals("e1", source.lastCommitted.getId(), "checkpoint never advances past the failed event");
        assertEquals(1, runtime.getSourcePublishFailures(), "the failure counter recorded the failure");
        assertEquals(0, runtime.getSourceQuarantinedCount(), "nothing is dead-lettered yet");
    }

    @Test
    void poisonEventIsDeadLetteredAfterRepeatedFailures() {
        // #5442 quarantine policy: after N consecutive failures on the same event id the event is
        // durably published to <topic>_DLQ. Only then may the checkpoint advance past it.
        FakeSource source = new FakeSource(Arrays.asList(event("e1"), event("e2-bad"), event("e3")));
        FakeEndpoint endpoint = new FakeEndpoint();
        endpoint.throwOnPublish = "e2-bad";
        ConnectorRuntime runtime = new ConnectorRuntime(source, endpoint, "orders");
        runtime.setMaxPublishFailuresBeforeQuarantine(2);

        assertEquals(1, runtime.runSourceOnce(), "first run stops at e2-bad (1/2 failures)");
        assertEquals("e1", source.lastCommitted.getId());
        assertEquals(1, runtime.getTrackedFailingEventCount(), "e2-bad is tracked as failing");

        assertEquals(2, runtime.runSourceOnce(), "second run: e1 republished, e2-bad dead-lettered, e3 published");
        assertEquals("e3", source.lastCommitted.getId(), "checkpoint advances only after the DLQ copy is durable");
        assertEquals(1, runtime.getSourceQuarantinedCount());
        assertEquals(2, runtime.getSourcePublishFailures());
        assertEquals(0, runtime.getTrackedFailingEventCount(), "tracking is cleared once disposed");
        assertTrue(endpoint.publishedTopics.contains("orders_DLQ"), "the poison event went to <topic>_DLQ");
        assertEquals(4, endpoint.published.size(), "e1 twice (re-poll), e2-bad (DLQ) and e3");
    }

    @Test
    void deadLetterPublishFailureKeepsCheckpointBeforeTheEvent() {
        // Fail-closed: if the DLQ publish itself does not succeed there is no durable disposition,
        // so the batch stops and the checkpoint must not move past the poison event.
        FakeSource source = new FakeSource(Arrays.asList(event("e1"), event("e2-bad"), event("e3")));
        FakeEndpoint endpoint = new FakeEndpoint();
        endpoint.throwOnPublish = "e2-bad";
        endpoint.failDlqPublish = true;
        ConnectorRuntime runtime = new ConnectorRuntime(source, endpoint, "orders");
        runtime.setMaxPublishFailuresBeforeQuarantine(1);

        assertEquals(1, runtime.runSourceOnce());
        assertEquals("e1", source.lastCommitted.getId(), "no disposition → checkpoint stays at e1");
        assertEquals(0, runtime.getSourceQuarantinedCount());
        assertFalse(endpoint.attempted.contains("e3"));
    }

    @Test
    void quarantineDisabledNeverAdvancesPastTheFailedEvent() {
        FakeSource source = new FakeSource(Arrays.asList(event("e1"), event("e2-bad"), event("e3")));
        FakeEndpoint endpoint = new FakeEndpoint();
        endpoint.throwOnPublish = "e2-bad";
        ConnectorRuntime runtime = new ConnectorRuntime(source, endpoint, "orders");
        runtime.setQuarantineEnabled(false);
        runtime.setMaxPublishFailuresBeforeQuarantine(1);

        for (int i = 0; i < 3; i++) {
            assertEquals(1, runtime.runSourceOnce());
            assertEquals("e1", source.lastCommitted.getId());
        }
        assertEquals(0, runtime.getSourceQuarantinedCount());
        assertFalse(endpoint.publishedTopics.contains("orders_DLQ"));
    }

    @Test
    void successfulPublishClearsTrackedFailures() {
        FakeSource source = new FakeSource(Arrays.asList(event("e1")));
        FakeEndpoint endpoint = new FakeEndpoint();
        endpoint.failOn = "e1";
        ConnectorRuntime runtime = new ConnectorRuntime(source, endpoint, "orders");
        runtime.setQuarantineEnabled(false);

        runtime.runSourceOnce();
        assertEquals(1, runtime.getTrackedFailingEventCount());

        endpoint.failOn = null;
        assertEquals(1, runtime.runSourceOnce());
        assertEquals(0, runtime.getTrackedFailingEventCount(), "a successful publish clears the counter");
    }

    @Test
    void maxPublishFailuresBeforeQuarantineRejectsNonPositive() {
        ConnectorRuntime runtime = new ConnectorRuntime(new FakeSource(new ArrayList<>()), new FakeEndpoint(), "orders");
        assertThrows(IllegalArgumentException.class, () -> runtime.setMaxPublishFailuresBeforeQuarantine(0));
    }

    @Test
    void managerStatusExposesPublishFailuresAndQuarantine() {
        // #5442: operators must be able to alert on unpublishable / dead-lettered events.
        FakeSource source = new FakeSource(Arrays.asList(event("e1"), event("e2-bad")));
        FakeEndpoint endpoint = new FakeEndpoint();
        endpoint.throwOnPublish = "e2-bad";
        ConnectorRuntime runtime = new ConnectorRuntime(source, endpoint, "orders");
        runtime.setQuarantineEnabled(false);
        runtime.runSourceOnce();

        ConnectorManager manager = new ConnectorManager(endpoint, new InMemoryOffsetStore());
        manager.add("c1", runtime);
        Map<String, Object> status = manager.status().get(0);

        assertEquals(1L, status.get("sourcePublishFailures"));
        assertEquals(0L, status.get("sourceQuarantined"));
        assertEquals(1, status.get("trackedFailingEvents"));
    }

    @Test
    void sourceNullEventInBatchStopsBatchWithoutAdvancingCheckpoint() {
        // Defensive: if source.poll() returns a list containing null entries (a buggy source impl),
        // the runtime must not NPE — and must not commit past the null entry either, because a null
        // has no id and therefore cannot be dead-lettered.
        List<CloudEvent> batch = new ArrayList<>();
        batch.add(event("e1"));
        batch.add(null);
        batch.add(event("e3"));
        FakeSource source = new FakeSource(batch);
        FakeEndpoint endpoint = new FakeEndpoint();
        ConnectorRuntime runtime = new ConnectorRuntime(source, endpoint, "orders");

        assertEquals(1, runtime.runSourceOnce());
        assertEquals("e1", source.lastCommitted.getId());
        assertEquals(1, runtime.getSourcePublishFailures(), "null event counted as a failure");
    }

    @Test
    void sourceOffsetPutFailureDoesNotFailBatch() {
        // offsetStore.put throws (e.g. RocksDB IO error, Meta CAS lost). The published count and
        // the source commit must still succeed — we lose the runtime-managed offset but the
        // event is already on EventMesh (at-least-once).
        FakeSource source = new FakeSource(Arrays.asList(event("e1"), event("e2")));
        FakeEndpoint endpoint = new FakeEndpoint();
        ConnectorRuntime runtime = new ConnectorRuntime(source, endpoint, "orders");
        runtime.setOffsetStore(new ConnectorOffsetStore() {

            @Override
            public void put(String key, String value) {
                throw new RuntimeException("offset store down");
            }

            @Override
            public String get(String key) {
                return null;
            }

            @Override
            public Map<String, String> all() {
                return new HashMap<>();
            }

            @Override
            public void flush() {
            }

            @Override
            public void close() {
            }
        });

        assertEquals(2, runtime.runSourceOnce(), "publish+commit succeed despite offset store failure");
        assertEquals("e2", source.lastCommitted.getId());
    }

    @Test
    void sinkAckThrowsOnOneDeliveryDoesNotLoseOthers() {
        // Per-delivery ACK isolation: if one ACK throws, the other deliveries in the same batch
        // still get acked. EventMesh will time out the un-ACKed delivery and redeliver; the sink
        // must dedup by event id.
        FakeSink sink = new FakeSink();
        FakeEndpoint endpoint = new FakeEndpoint();
        endpoint.throwOnAck = "d-2";
        endpoint.sinkBatch = Arrays.asList(
            new PollEntry("d-1", event("e1")),
            new PollEntry("d-2", event("e2")),
            new PollEntry("d-3", event("e3")));
        ConnectorRuntime runtime = new ConnectorRuntime(sink, endpoint, "sink-1", 10, 0L);

        assertEquals(3, runtime.runSinkOnce(), "all 3 events written");
        assertEquals(2, endpoint.acked.size(), "d-1 + d-3 acked; d-2 lost to be redelivered");
        assertTrue(endpoint.acked.contains("d-1"));
        assertTrue(endpoint.acked.contains("d-3"));
    }

    @Test
    void sharedHttpEndpointAcknowledgesEachPollingClient() throws Exception {
        var server = com.sun.net.httpserver.HttpServer.create(new java.net.InetSocketAddress("127.0.0.1", 0), 0);
        var mapper = new com.fasterxml.jackson.databind.ObjectMapper();
        List<String> receipts = new java.util.concurrent.CopyOnWriteArrayList<>();
        server.createContext("/events/ack", exchange -> {
            var body = mapper.readTree(exchange.getRequestBody());
            receipts.add(body.path("clientId").asText() + "/" + body.path("deliveryId").asText());
            exchange.sendResponseHeaders(200, -1);
            exchange.close();
        });
        server.start();
        try {
            var endpoint = new EventMeshHttpEndpoint("http://127.0.0.1:" + server.getAddress().getPort()) {
                @Override
                public List<PollEntry> pollForSink(String sinkClientId, int maxEvents, long timeoutMs) {
                    return List.of(new PollEntry("delivery-" + sinkClientId, event("event-" + sinkClientId)));
                }
            };
            for (String client : List.of("alpha", "beta")) {
                new ConnectorRuntime(new FakeSink(), endpoint, client, 1, 100).runSinkOnce();
            }
            assertEquals(List.of("alpha/delivery-alpha", "beta/delivery-beta"), receipts);
        } finally {
            server.stop(0);
        }
    }
}
