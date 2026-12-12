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
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Map;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.rocksdb.Options;
import org.rocksdb.RocksDB;

/**
 * Issue #5481: the RocksDB offset-store key {@code topic#clientId#partition} corrupted any id
 * containing {@code #} and any non-ASCII id. New entries are written as
 * {@code v2#b64(topic)#b64(clientId)#partition}; legacy keys are still read (upgrade-safe);
 * the read APIs keep returning the legacy-shape {@code clientId#partition} sub-keys so the
 * {@code __mqcursor__} filters keep working.
 */
class RocksDBOffsetStoreEncodingTest {

    @Test
    void nonAsciiAndHashIdsRoundTrip(@TempDir Path tmp) throws Exception {
        Path dbDir = Files.createDirectory(tmp.resolve("offsets"));
        RocksDBOffsetStore store = new RocksDBOffsetStore(dbDir.toString());
        // '#' AND non-ASCII in one topic: accented Latin letters exercise the same
        // multibyte-UTF-8 key-encoding path as CJK while staying outside the CJK
        // source-filter ranges (and need no unicode escapes).
        String topic = "café-commande_#é#déjà";
        String clientId = "clé#01";
        assertTrue(store.writeOffset(topic, clientId, 3, 111L));
        store.flush();

        assertEquals(111L, store.readOffset(topic, clientId, 3),
            "non-ASCII + '#' ids must round-trip losslessly");
        // Monotonic write under the same exotic key.
        assertTrue(store.writeOffset(topic, clientId, 3, 222L));
        assertEquals(222L, store.readOffset(topic, clientId, 3));
        // A regressive write is a no-op (#5289 unchanged).
        assertTrue(store.writeOffset(topic, clientId, 3, 100L));
        assertEquals(222L, store.readOffset(topic, clientId, 3));
        store.close();

        // Survives restart.
        RocksDBOffsetStore reopened = new RocksDBOffsetStore(dbDir.toString());
        assertEquals(222L, reopened.readOffset(topic, clientId, 3));
        assertTrue(reopened.readAllTopics().contains(topic),
            "readAllTopics decodes the V2 topic field");
        reopened.close();
    }

    @Test
    void legacyKeyStillReadAndMigrated(@TempDir Path tmp) throws Exception {
        Path dbDir = Files.createDirectory(tmp.resolve("legacy"));
        // Hand-write a legacy key: topic#clientId#partition -> offset value.
        try (Options options = new Options().setCreateIfMissing(true); RocksDB raw = RocksDB.open(options, dbDir.toString())) {
            raw.put("orders#client-1#0".getBytes(StandardCharsets.UTF_8),
                "42".getBytes(StandardCharsets.US_ASCII));
        }
        RocksDBOffsetStore store = new RocksDBOffsetStore(dbDir.toString());
        assertEquals(42L, store.readOffset("orders", "client-1", 0),
            "a legacy-format key is still readable after the upgrade");

        // A fresh write must respect the legacy value (monotonic from 42, not from -1)…
        assertTrue(store.writeOffset("orders", "client-1", 0, 50L));
        assertEquals(50L, store.readOffset("orders", "client-1", 0));
        // …a lower write is still capped by the migrated value…
        assertTrue(store.writeOffset("orders", "client-1", 0, 45L));
        assertEquals(50L, store.readOffset("orders", "client-1", 0),
            "the legacy offset caps the monotonic write, not silently resets from -1");

        // readAllOffsets/readAllTopics surface legacy entries with legacy-shape sub-keys.
        assertTrue(store.readAllTopics().contains("orders"));
        Map<String, Long> all = store.readAllOffsets("orders");
        assertEquals(Long.valueOf(50L), all.get("client-1#0"),
            "readAllOffsets sub-keys keep the legacy clientId#partition shape");
        store.close();
    }

    @Test
    void mqCursorSubKeyShapePreserved(@TempDir Path tmp) throws Exception {
        // The restart alignment path filters readAllOffsets keys by the reserved
        // "__mqcursor__#" prefix — the V2 sub-key must decode back to that exact plain shape.
        Path dbDir = Files.createDirectory(tmp.resolve("cursor"));
        RocksDBOffsetStore store = new RocksDBOffsetStore(dbDir.toString());
        String cursorClient = org.apache.eventmesh.runtime.delivery.ReliableDispatcher.MQ_CURSOR_CLIENT;
        assertTrue(store.writeOffset("orders", cursorClient, 7, 900L));
        Map<String, Long> all = store.readAllOffsets("orders");
        assertEquals(Long.valueOf(900L), all.get(cursorClient + "#7"),
            "the __mqcursor__ sub-key must round-trip in its plain legacy shape");
        store.close();
    }
}
