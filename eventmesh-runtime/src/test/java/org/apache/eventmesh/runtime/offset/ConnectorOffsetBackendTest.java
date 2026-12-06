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

package org.apache.eventmesh.runtime.offset;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.cluster.InMemoryMetaStore;
import org.apache.eventmesh.runtime.cluster.MetaStore;

import java.nio.file.Path;
import java.util.Map;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/**
 * Checkpoint backends for the remote connector offset store (issue #5444): durability across a
 * Runtime restart and visibility across Runtime instances.
 */
class ConnectorOffsetBackendTest {

    @Test
    void inMemoryBackendStoresAndLists() {
        ConnectorOffsetBackend backend = new InMemoryConnectorOffsetBackend();
        assertNull(backend.get("c1#source"), "absent checkpoint is null, not an error");
        assertTrue(backend.put("c1#source", "e-1"));
        assertEquals("e-1", backend.get("c1#source"));
        assertEquals(Map.of("c1#source", "e-1"), backend.all());
    }

    @Test
    void nullKeysAndValuesAreRejected() {
        ConnectorOffsetBackend backend = new InMemoryConnectorOffsetBackend();
        assertFalse(backend.put(null, "e-1"));
        assertFalse(backend.put("c1#source", null));
        assertNull(backend.get(null));
    }

    @Test
    void metaBackedBackendIsSharedAcrossRuntimeInstances() {
        // Two Runtime instances reading the same Meta: a connector rescheduled onto instance B must
        // find the checkpoint instance A wrote, otherwise it replays the source from scratch.
        MetaStore meta = new InMemoryMetaStore();
        ConnectorOffsetBackend instanceA = new MetaBackedConnectorOffsetBackend(meta);
        ConnectorOffsetBackend instanceB = new MetaBackedConnectorOffsetBackend(meta);

        assertTrue(instanceA.put("connector-a#source", "e-42"));
        assertEquals("e-42", instanceB.get("connector-a#source"), "instance B sees instance A's checkpoint");
        assertEquals(Map.of("connector-a#source", "e-42"), instanceB.all(), "listing strips the key prefix");
    }

    @Test
    void metaBackedBackendKeepsItsOwnKeyPrefix() {
        MetaStore meta = new InMemoryMetaStore();
        meta.put("/em/dlq/d-1", "orders_DLQ:7");
        ConnectorOffsetBackend backend = new MetaBackedConnectorOffsetBackend(meta);

        backend.put("c1#source", "e-1");

        assertEquals(1, backend.all().size(), "unrelated Meta keys are not listed as checkpoints");
        assertEquals("e-1", meta.get(MetaBackedConnectorOffsetBackend.PREFIX + "c1#source"));
    }

    @Test
    void rocksDbBackendSurvivesRestart(@TempDir Path tmp) {
        String path = tmp.resolve("connector-offsets").toString();

        RocksDbConnectorOffsetBackend first = new RocksDbConnectorOffsetBackend(path);
        assertTrue(first.put("connector-a#source", "e-1"));
        assertTrue(first.put("connector-b#source", "e-2"));
        first.close();

        RocksDbConnectorOffsetBackend second = new RocksDbConnectorOffsetBackend(path);
        try {
            assertEquals("e-1", second.get("connector-a#source"), "checkpoint survived the restart");
            assertEquals(2, second.all().size());
            assertNull(second.get("never-written"));
        } finally {
            second.close();
        }
    }
}
