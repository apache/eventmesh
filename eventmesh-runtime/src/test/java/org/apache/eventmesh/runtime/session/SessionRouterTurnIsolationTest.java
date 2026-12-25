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

package org.apache.eventmesh.runtime.session;

import static org.assertj.core.api.Assertions.assertThat;

import org.apache.eventmesh.api.storage.LiteTopicCapable;
import org.apache.eventmesh.common.stream.StreamChunk;
import org.apache.eventmesh.common.wire.WireCodecs;
import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.ingress.UniIngressService;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.storage.memory.MemoryMeshStoragePlugin;

import java.util.List;
import java.util.Properties;
import java.util.concurrent.TimeUnit;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

/**
 * #5688: one turn's cleanup must only drop its own sink. A newer turn may already have replaced the
 * session's sink (multi-turn: the client closes one SSE read and immediately starts the next), and
 * the old SSE handler's late {@code cancel}/{@code endTurn} must not remove it.
 */
class SessionRouterTurnIsolationTest {

    /** Memory storage plus the legacy lite marker so the runtime gate accepts it. */
    static class LiteMemoryStorage extends MemoryMeshStoragePlugin implements LiteTopicCapable {
    }

    private LiteMemoryStorage storage;
    private UniIngressService ingress;
    private SessionRouter router;
    private String sessionId;

    @BeforeEach
    void setUp() throws Exception {
        storage = new LiteMemoryStorage();
        storage.init(new Properties());
        storage.start();
        ingress = new UniIngressService(storage, new InMemoryOffsetStore());
        SessionRegistry registry = new SessionRegistry(new InMemoryMetaStore(), 30_000L);
        registry.registerAgent("a1", "agent-parent-0", List.of("m1"), 10);
        registry.markAgentReady("a1");
        sessionId = "a1:sid-1";
        registry.putSession(sessionId, "c1", "a1");
        router = new SessionRouter(ingress, registry, new AgentAnchoredStrategy("client-parent"),
            5_000L, 0L, null);
    }

    @AfterEach
    void tearDown() {
        router.shutdown();
        storage.shutdown();
    }

    private StreamChunk reply(String chunk) {
        return StreamChunk.builder().sessionId(sessionId).seq(0).chunk(chunk).done(true).build();
    }

    @Test
    void oldTurnCancelDoesNotRemoveNewerTurnSink() throws Exception {
        SessionRouter.StreamSink first = router.startStream(sessionId, "turn-1", null, 4_000L);
        SessionRouter.StreamSink second = router.startStream(sessionId, "turn-2", null, 4_000L);

        // Turn 1's SSE handler notices the disconnect and runs its cleanup.
        router.cancel(sessionId, first);

        assertThat(router.activeStreamCount()).isEqualTo(1);
        assertThat(second.isActive()).isTrue();

        ingress.publishLiteBytes("client-parent", "client.c1", WireCodecs.get().encode(reply("hello")))
            .get(2, TimeUnit.SECONDS);
        StreamChunk got = second.poll(2_000L);
        assertThat(got).isNotNull();
        assertThat(got.getChunk()).isEqualTo("hello");
        assertThat(got.isDone()).isTrue();
    }

    @Test
    void oldTurnEndTurnDoesNotRemoveNewerTurnSink() throws Exception {
        SessionRouter.StreamSink first = router.startStream(sessionId, "turn-1", null, 4_000L);
        final SessionRouter.StreamSink second = router.startStream(sessionId, "turn-2", null, 4_000L);

        router.endTurn(sessionId, first);

        assertThat(router.activeStreamCount()).isEqualTo(1);
        ingress.publishLiteBytes("client-parent", "client.c1", WireCodecs.get().encode(reply("world")))
            .get(2, TimeUnit.SECONDS);
        StreamChunk got = second.poll(2_000L);
        assertThat(got).isNotNull();
        assertThat(got.getChunk()).isEqualTo("world");
    }

    @Test
    void currentTurnCleanupRemovesItsSink() throws Exception {
        SessionRouter.StreamSink first = router.startStream(sessionId, "turn-1", null, 4_000L);
        SessionRouter.StreamSink second = router.startStream(sessionId, "turn-2", null, 4_000L);

        router.endTurn(sessionId, second);

        assertThat(router.activeStreamCount()).isZero();
        // The old sink's late cleanup is a harmless no-op.
        router.cancel(sessionId, first);
        assertThat(router.activeStreamCount()).isZero();
    }

    @Test
    void wholeSessionCancelStillDropsTheActiveTurn() throws Exception {
        router.startStream(sessionId, "turn-1", null, 4_000L);

        router.cancel(sessionId);

        assertThat(router.activeStreamCount()).isZero();
    }
}
