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

import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.assertThatThrownBy;

import org.apache.eventmesh.api.storage.LiteTopicCapable;
import org.apache.eventmesh.api.storage.StorageCapabilities;
import org.apache.eventmesh.common.stream.StreamChunk;
import org.apache.eventmesh.common.wire.WireCodecs;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;
import org.apache.eventmesh.storage.kafka.storage.KafkaMeshStoragePlugin;
import org.apache.eventmesh.storage.memory.MemoryMeshStoragePlugin;

import java.util.Properties;
import java.util.concurrent.TimeUnit;

import org.junit.jupiter.api.Test;

/**
 * #5689: the runtime lite gate must agree with the plugin's declared capability. Memory declares
 * {@link StorageCapabilities.LiteTopic} (which now extends the historical {@link LiteTopicCapable}),
 * so the runtime accepts it; a plugin without either marker is still rejected.
 */
class LiteCapabilityGateTest {

    @Test
    void declaredLiteTopicCapabilitySatisfiesRuntimeGate() throws Exception {
        MemoryMeshStoragePlugin memory = new MemoryMeshStoragePlugin();
        memory.init(new Properties());
        memory.start();
        try {
            UniIngressService ingress = new UniIngressService(memory, new InMemoryOffsetStore());

            assertThat(memory).isInstanceOf(StorageCapabilities.LiteTopic.class);
            assertThat(memory).isInstanceOf(LiteTopicCapable.class);
            assertThat(ingress.isLiteCapable()).isTrue();

            ingress.createLiteTopic("parent", "lite", 1);
            StreamChunk chunk = StreamChunk.builder().sessionId("s1").seq(0).chunk("hi").done(true).build();
            ingress.publishLiteBytes("parent", "lite", WireCodecs.get().encode(chunk))
                .get(2, TimeUnit.SECONDS);
            assertThat(ingress.pollLiteBytes("parent", "lite", 10, 100L)).hasSize(1);
        } finally {
            memory.shutdown();
        }
    }

    @Test
    void pluginWithoutLiteMarkerIsStillRejected() {
        KafkaMeshStoragePlugin kafka = new KafkaMeshStoragePlugin();
        UniIngressService ingress = new UniIngressService(kafka, new InMemoryOffsetStore());

        assertThat(kafka).isNotInstanceOf(LiteTopicCapable.class);
        assertThat(ingress.isLiteCapable()).isFalse();
        assertThatThrownBy(() -> ingress.createLiteTopic("parent", "lite", 1))
            .isInstanceOf(UnsupportedOperationException.class);
        assertThatThrownBy(() -> ingress.publishLiteBytes("parent", "lite", new byte[] {1}).get(1, TimeUnit.SECONDS))
            .hasRootCauseInstanceOf(UnsupportedOperationException.class);
    }
}
