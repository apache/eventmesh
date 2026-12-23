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
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.net.URI;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Properties;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

/**
 * Checkpoint keying and start-up semantics of the runtime-managed connector offset (issue #5444).
 */
class ConnectorCheckpointKeyingTest {

    @Test
    void twoConnectorsOnTheSameTopicKeepSeparateCheckpoints() {
        InMemoryOffsetStore store = new InMemoryOffsetStore();
        FakeEndpoint endpoint = new FakeEndpoint();

        ConnectorRuntime a = sourceRuntime(endpoint, "orders", "connector-a", store, "a-1");
        ConnectorRuntime b = sourceRuntime(endpoint, "orders", "connector-b", store, "b-1");

        a.runSourceOnce();
        b.runSourceOnce();

        assertEquals("a-1", store.get("connector-a#source"));
        assertEquals("b-1", store.get("connector-b#source"));
        assertNull(store.get("orders"), "the target topic is no longer the checkpoint key");
    }

    @Test
    void sourcePartitionIsPartOfTheCheckpointKey() {
        InMemoryOffsetStore store = new InMemoryOffsetStore();
        ConnectorRuntime p0 = sourceRuntime(new FakeEndpoint(), "orders", "connector-a", store);
        p0.setSourcePartition("0");
        ConnectorRuntime p1 = sourceRuntime(new FakeEndpoint(), "orders", "connector-a", store);
        p1.setSourcePartition("1");

        p0.runSourceOnce();
        p1.runSourceOnce();

        assertEquals("a-1", store.get("connector-a#source#0"));
        assertEquals("a-1", store.get("connector-a#source#1"));
    }

    @Test
    void sinkCheckpointIsScopedByConnectorId() {
        final InMemoryOffsetStore store = new InMemoryOffsetStore();
        FakeEndpoint endpoint = new FakeEndpoint();
        endpoint.sinkBatch = List.of(new PollEntry("d-1", event("s-1")));
        ConnectorRuntime runtime = new ConnectorRuntime(new FakeSink(), endpoint, "sink-1", 10, 0L);
        assertNull(runtime.sourceCheckpointMode());
        runtime.setConnectorId("connector-s");
        runtime.setOffsetStore(store);

        runtime.runSinkOnce();

        assertEquals("d-1", store.get("connector-s#sink"));
    }

    @Test
    void startRefusesWhenTheCheckpointStoreIsUnavailable() {
        // An unreachable store must never be read as "this connector has no checkpoint": the
        // source would resume from its own start position and replay everything.
        ConnectorRuntime runtime = sourceRuntime(new FakeEndpoint(), "orders", "connector-a",
            new UnavailableOffsetStore());

        IllegalStateException e = assertThrows(IllegalStateException.class, runtime::start);
        assertTrue(e.getMessage().contains("unavailable"), e.getMessage());
        assertFalse(runtime.isRunning(), "a refused start must not leave the runtime running");
    }

    @Test
    void successfulProbeDoesNotMaskARealCheckpointFailure() throws Exception {
        var server = com.sun.net.httpserver.HttpServer.create(new java.net.InetSocketAddress("127.0.0.1", 0), 0);
        server.createContext("/connector/offset", exchange -> {
            String query = exchange.getRequestURI().getQuery();
            boolean probe = query != null && query.endsWith("__availability_probe__");
            exchange.sendResponseHeaders(probe ? 200 : 503, -1);
            exchange.close();
        });
        server.start();
        try {
            RemoteOffsetStore store = new RemoteOffsetStore("http://127.0.0.1:" + server.getAddress().getPort());
            assertTrue(store.isAvailable());
            FakeEndpoint endpoint = new FakeEndpoint();
            ConnectorRuntime runtime = sourceRuntime(endpoint, "orders", "file", store, "one");
            assertThrows(IllegalStateException.class, runtime::start);
            assertFalse(runtime.isRunning());
            assertTrue(endpoint.published.isEmpty());
            assertThrows(IllegalStateException.class, () -> store.put("file#source", "42"));
        } finally {
            server.stop(0);
        }
    }

    @Test
    void startWithoutCheckpointCanBeForcedExplicitly() {
        ConnectorRuntime runtime = sourceRuntime(new FakeEndpoint(), "orders", "connector-a",
            new UnavailableOffsetStore());
        runtime.setAllowStartWithoutCheckpoint(true);
        try {
            runtime.start();
            assertTrue(runtime.isRunning());
        } finally {
            runtime.stop();
        }
    }

    @Test
    void supportedResumeReceivesTheStoredCheckpoint() {
        InMemoryOffsetStore store = new InMemoryOffsetStore();
        store.put("connector-a#source", "e-99");
        ResumableSource source = new ResumableSource(true);
        ConnectorRuntime runtime = new ConnectorRuntime(source, new FakeEndpoint(), "orders");
        assertEquals(SourceConnector.CheckpointMode.RUNTIME_RESUME, runtime.sourceCheckpointMode());
        runtime.setConnectorId("connector-a");
        runtime.setOffsetStore(store);
        try {
            runtime.start();
            assertEquals("e-99", source.resumedFrom);
        } finally {
            runtime.stop();
        }
    }

    @Test
    void unsupportedResumeIsReportedNotSilentlyIgnored() {
        InMemoryOffsetStore store = new InMemoryOffsetStore();
        store.put("connector-a#source", "e-99");
        ResumableSource source = new ResumableSource(false);
        ConnectorRuntime runtime = new ConnectorRuntime(source, new FakeEndpoint(), "orders");
        assertEquals(SourceConnector.CheckpointMode.REPLAY_ONLY, runtime.sourceCheckpointMode());
        runtime.setConnectorId("connector-a");
        runtime.setOffsetStore(store);
        try {
            runtime.start();
            assertNull(source.resumedFrom, "a connector that cannot seek must not be handed a checkpoint");
        } finally {
            runtime.stop();
        }
    }

    @Test
    void checkpointModeContract() {
        for (SourceConnector.CheckpointMode mode : SourceConnector.CheckpointMode.values()) {
            InMemoryOffsetStore store = new InMemoryOffsetStore();
            store.put("connector-a#source", "e-99");
            ResumableSource source = new ResumableSource(false) {
                @Override
                public CheckpointMode checkpointMode() {
                    return mode;
                }
            };
            ConnectorRuntime runtime = new ConnectorRuntime(source, new FakeEndpoint(), "orders");
            runtime.setConnectorId("connector-a");
            runtime.setOffsetStore(store);
            try {
                runtime.start();
                assertEquals(mode, runtime.sourceCheckpointMode());
                assertEquals(mode == SourceConnector.CheckpointMode.RUNTIME_RESUME ? "e-99" : null, source.resumedFrom);
            } finally {
                runtime.stop();
            }
        }
    }

    // ---- fakes ----

    private static ConnectorRuntime sourceRuntime(FakeEndpoint endpoint, String topic, String id,
        ConnectorOffsetStore store) {
        return sourceRuntime(endpoint, topic, id, store, "a-1");
    }

    private static ConnectorRuntime sourceRuntime(FakeEndpoint endpoint, String topic, String id,
        ConnectorOffsetStore store, String eventId) {
        ConnectorRuntime runtime = new ConnectorRuntime(new FakeSource(eventId), endpoint, topic);
        runtime.setConnectorId(id);
        runtime.setOffsetStore(store);
        return runtime;
    }

    private static CloudEvent event(String id) {
        return CloudEventBuilder.v1().withId(id).withSource(URI.create("src")).withType("t").build();
    }

    private static final class FakeSource implements SourceConnector {

        private final String eventId;

        FakeSource(String eventId) {
            this.eventId = eventId;
        }

        @Override
        public void init(Properties props) {
        }

        @Override
        public List<CloudEvent> poll() {
            return List.of(event(eventId));
        }

        @Override
        public void commit(CloudEvent lastPublished) {
        }
    }

    private static class ResumableSource implements SourceConnector {

        private final boolean supportsResume;
        String resumedFrom;

        ResumableSource(boolean supportsResume) {
            this.supportsResume = supportsResume;
        }

        @Override
        public void init(Properties props) {
        }

        @Override
        public boolean supportsResume() {
            return supportsResume;
        }

        @Override
        public void resume(String lastOffset) {
            this.resumedFrom = lastOffset;
        }

        @Override
        public List<CloudEvent> poll() {
            return Collections.emptyList();
        }

        @Override
        public void commit(CloudEvent lastPublished) {
        }
    }

    private static final class FakeSink implements SinkConnector {

        @Override
        public void init(Properties props) {
        }

        @Override
        public void put(List<CloudEvent> events) {
        }

        @Override
        public void commit(List<CloudEvent> written) {
        }
    }

    private static final class FakeEndpoint implements EventMeshEndpoint {

        final List<CloudEvent> published = new ArrayList<>();
        List<PollEntry> sinkBatch = Collections.emptyList();

        @Override
        public boolean publish(String topic, CloudEvent event) {
            published.add(event);
            return true;
        }

        @Override
        public List<PollEntry> pollForSink(String sinkClientId, int maxEvents, long timeoutMs) {
            return sinkBatch;
        }

        @Override
        public boolean ack(String deliveryId) {
            return true;
        }
    }

    /** A store whose backend is unreachable — reads must not be mistaken for "no checkpoint". */
    private static final class UnavailableOffsetStore implements ConnectorOffsetStore {

        @Override
        public void put(String key, String value) {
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
        public boolean isAvailable() {
            return false;
        }

        @Override
        public void flush() {
        }

        @Override
        public void close() {
        }
    }
}
