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

package org.apache.eventmesh.runtime.state;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.rocksdb.Options;
import org.rocksdb.RocksDB;

/**
 * Issue #5481: the RocksDB delivery-state store must round-trip records whose topic/clientId
 * contain non-ASCII characters, and legacy V1 (pipe-joined ASCII) records must still decode
 * after an upgrade — while a record that decodes under NEITHER format is quarantined
 * (deleted + counted) instead of failing the recovery walk (and thus boot) forever.
 */
class RocksDBDeliveryStateStoreEncodingTest {

    private static DeliveryStateStore.Record record(String deliveryId, String topic, String clientId) {
        return new DeliveryStateStore.Record(deliveryId, topic, 2, 1234L, clientId,
            3, 5678L, new byte[] {1, 2, 3});
    }

    @Test
    void nonAsciiTopicAndClientIdRoundTrip(@TempDir Path tmp) throws Exception {
        Path dbDir = Files.createDirectory(tmp.resolve("non-ascii"));
        RocksDBDeliveryStateStore store = new RocksDBDeliveryStateStore(dbDir.toString());
        // Accented Latin letters exercise the same multibyte-UTF-8 encode/decode path as CJK
        // while staying outside the CJK source-filter ranges (no unicode escapes needed).
        String topic = "café-über-TOPIC"; // non-ASCII topic (multibyte UTF-8)
        String clientId = "clént-01"; // non-ASCII clientId (multibyte UTF-8)
        store.put(record("d-1", topic, clientId));
        store.flush();

        DeliveryStateStore.Record got = store.get("d-1");
        assertNotNull(got);
        assertEquals(topic, got.topic, "non-ASCII topic must round-trip losslessly");
        assertEquals(clientId, got.clientId, "non-ASCII clientId must round-trip losslessly");
        store.close();

        // Survives a restart.
        RocksDBDeliveryStateStore reopened = new RocksDBDeliveryStateStore(dbDir.toString());
        DeliveryStateStore.Record again = reopened.get("d-1");
        assertNotNull(again);
        assertEquals(clientId, again.clientId, "non-ASCII clientId survives close/reopen");
        reopened.close();
    }

    @Test
    void pipeInsideTopicAndClientIdRoundTrip(@TempDir Path tmp) throws Exception {
        // '|' in a RocketMQ-legal topic or a clientId used to shift every field and throw
        // NumberFormatException on decode — poisoning recovery forever.
        Path dbDir = Files.createDirectory(tmp.resolve("pipe"));
        RocksDBDeliveryStateStore store = new RocksDBDeliveryStateStore(dbDir.toString());
        String topic = "a|b|c";
        String clientId = "cli|ent";
        store.put(record("d-2", topic, clientId));
        store.flush();

        DeliveryStateStore.Record got = store.get("d-2");
        assertNotNull(got);
        assertEquals("a|b|c", got.topic, "'|' inside the topic must not shift fields");
        assertEquals("cli|ent", got.clientId, "'|' inside the clientId must not shift fields");
        store.close();
    }

    @Test
    void legacyV1RecordStillDecodes(@TempDir Path tmp) throws Exception {
        Path dbDir = Files.createDirectory(tmp.resolve("legacy-v1"));
        // Hand-write a legacy V1 record: deliveryId|topic|partition|offset|clientId|attempt|next|b64
        String legacy = "d-old|topic-legacy|4|99|client-legacy|2|4242|AAEC";
        try (Options options = new Options().setCreateIfMissing(true); RocksDB raw = RocksDB.open(options, dbDir.toString())) {
            raw.put("d-old".getBytes(StandardCharsets.UTF_8), legacy.getBytes(StandardCharsets.US_ASCII));
        }
        RocksDBDeliveryStateStore store = new RocksDBDeliveryStateStore(dbDir.toString());
        DeliveryStateStore.Record got = store.get("d-old");
        assertNotNull(got, "legacy V1 record must still decode after the upgrade");
        assertEquals("topic-legacy", got.topic);
        assertEquals("client-legacy", got.clientId);
        assertEquals(4, got.partition);
        assertEquals(99L, got.offset);
        assertEquals(2, got.attempt);
        assertEquals(4242L, got.nextAttemptAtMs);
        store.close();
    }

    @Test
    void poisonedRecordIsQuarantinedNotFatal(@TempDir Path tmp) throws Exception {
        // #5481 acceptance: boot succeeds with a poisoned record. A record that decodes under
        // neither format used to fail recover() (thus startup) on EVERY restart, forever.
        Path dbDir = Files.createDirectory(tmp.resolve("poisoned"));
        // A V1-shaped record whose numeric fields are garbage + a healthy record.
        try (Options options = new Options().setCreateIfMissing(true); RocksDB raw = RocksDB.open(options, dbDir.toString())) {
            raw.put("d-poison".getBytes(StandardCharsets.UTF_8),
                "d-poison|bad|NOT-A-NUMBER|x|c|y|z|AAEC".getBytes(StandardCharsets.US_ASCII));
            raw.put("d-good".getBytes(StandardCharsets.UTF_8),
                "v2|ZC1nb29k|dG9waWMtZw==|0|5|Y2xpZW50LWc=|1|77|AAEC".getBytes(StandardCharsets.UTF_8));
        }
        RocksDBDeliveryStateStore store = new RocksDBDeliveryStateStore(dbDir.toString());
        java.util.List<DeliveryStateStore.Record> visited = new java.util.ArrayList<>();
        store.iterate(visited::add); // must NOT throw
        assertEquals(1, visited.size(), "only the healthy record is visited");
        assertEquals("d-good", visited.get(0).deliveryId);
        assertEquals(1, store.quarantinedRecordCount(), "the poisoned record was quarantined once");
        // Quarantined = deleted: a second pass starts clean (boot no longer fails every restart).
        java.util.List<DeliveryStateStore.Record> second = new java.util.ArrayList<>();
        store.iterate(second::add);
        assertEquals(1, second.size());
        assertNull(store.get("d-poison"), "the poisoned record is gone from the store");
        store.close();
    }
}
