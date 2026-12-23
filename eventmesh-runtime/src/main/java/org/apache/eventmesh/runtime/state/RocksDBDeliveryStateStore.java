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

import org.apache.eventmesh.runtime.state.DeliveryStateStore.Record;

import java.nio.charset.StandardCharsets;
import java.util.function.Consumer;

import org.rocksdb.FlushOptions;
import org.rocksdb.Options;
import org.rocksdb.RocksDB;
import org.rocksdb.RocksDBException;
import org.rocksdb.RocksIterator;
import org.rocksdb.WriteBatch;
import org.rocksdb.WriteOptions;

import lombok.extern.slf4j.Slf4j;

/**
 * Durable {@link DeliveryStateStore} backed by a local RocksDB instance (issue #5301 Sub-PR B).
 *
 * <p>Key = {@code deliveryId} (UTF-8). Value = a versioned record encoding the dispatch metadata
 * needed to replay an ACK on restart (#5481):</p>
 *
 * <pre>
 *   V2: "v2|{b64(deliveryId)}|{b64(topic)}|{partition}|{offset}|{b64(clientId)}
 *        |{attempt}|{nextAttemptAtMs}|{b64(event-bytes)}"   (UTF-8, fields Base64 of UTF-8/raw)
 *   V1 (legacy): "{deliveryId}|{topic}|{partition}|{offset}|{clientId}|{attempt}
 *                |{nextAttemptAtMs}|{b64-event-bytes}"       (US_ASCII, raw fields)
 * </pre>
 *
 * <p><b>#5481 encoding rationale.</b> The V1 ASCII pipe-joined format corrupted any non-ASCII
 * clientId into {@code ?}s (recovery then targeted a different, non-existent client) and a literal
 * {@code |} inside topic/clientId shifted every subsequent field and threw
 * {@code NumberFormatException} — one such poisoned record failed {@code recover()} and thus
 * startup, on every restart, forever. V2 Base64-encodes every string field (mirroring
 * {@code RocksDBTaskStore.encode}) so the byte space is unrestricted and the separator cannot
 * collide. V1 records are still decoded for compatibility; a V1 record that fails to decode is
 * quarantined (deleted from the store and counted) instead of failing the iteration — boot must
 * never fail on one bad record.</p>
 *
 * <p>Throughput target: 10K+ puts/s. The hot path is a single {@code db.put} per delivery;
 * {@code recover()} is a full scan but happens only on JVM start, not per-ACK.</p>
 */
@Slf4j
public class RocksDBDeliveryStateStore implements DeliveryStateStore {

    static {
        RocksDB.loadLibrary();
    }

    /** #5481: records written after this fix carry the {@code v2|} version marker. */
    static final String V2_PREFIX = "v2|";

    /** #5481: cumulative count of records that failed to decode and were quarantined. */
    private final java.util.concurrent.atomic.AtomicLong quarantinedRecords =
        new java.util.concurrent.atomic.AtomicLong();

    private static final byte[] RECEIPTS = {(byte) 0xff};
    private static final long RECEIPT_TTL_MS = java.time.Duration.ofHours(24).toMillis();
    private long nextSweep;
    private final RocksDB db;
    private volatile boolean closed = false;

    public RocksDBDeliveryStateStore(String path) {
        Options options = new Options().setCreateIfMissing(true);
        try {
            this.db = RocksDB.open(options, path);
        } catch (RocksDBException e) {
            throw new IllegalStateException("failed to open RocksDB delivery state store at " + path, e);
        }
        options.close();
    }

    @Override
    public synchronized boolean acceptForward(Record record) {
        if (closed) {
            throw new IllegalStateException("store is closed");
        }
        byte[] key = record.deliveryId.getBytes(StandardCharsets.UTF_8);
        byte[] receipt = receiptKey(record.deliveryId);
        long now = System.currentTimeMillis();
        try (WriteBatch batch = new WriteBatch(); WriteOptions writes = new WriteOptions().setSync(true)) {
            if (now >= nextSweep) {
                sweepReceipts(now);
                nextSweep = now + java.time.Duration.ofMinutes(10).toMillis();
            }
            if (db.get(receipt) != null || db.get(key) != null) {
                return false;
            }
            batch.put(key, encode(record));
            batch.put(receipt, java.nio.ByteBuffer.allocate(Long.BYTES).putLong(now + RECEIPT_TTL_MS).array());
            db.write(writes, batch);
            return true;
        } catch (RocksDBException failure) {
            throw new IllegalStateException("Could not persist handoff " + record.deliveryId, failure);
        }
    }

    private void sweepReceipts(long now) throws RocksDBException {
        try (RocksIterator entries = db.newIterator()) {
            for (entries.seek(RECEIPTS); entries.isValid(); entries.next()) {
                if (java.nio.ByteBuffer.wrap(entries.value()).getLong() <= now) {
                    db.delete(entries.key());
                }
            }
            entries.status();
        }
    }

    private static byte[] receiptKey(String deliveryId) {
        byte[] id = deliveryId.getBytes(StandardCharsets.UTF_8);
        return java.nio.ByteBuffer.allocate(id.length + 1).put(RECEIPTS).put(id).array();
    }

    @Override
    public void put(Record record) {
        if (closed) {
            throw new IllegalStateException("store is closed");
        }
        byte[] key = record.deliveryId.getBytes(StandardCharsets.UTF_8);
        byte[] value = encode(record);
        try {
            if (record.deliveryId.startsWith(OUTBOUND) && record.attempt == 1) {
                try (WriteOptions writes = new WriteOptions().setSync(true)) {
                    db.put(writes, key, value);
                }
            } else {
                db.put(key, value);
            }
        } catch (RocksDBException e) {
            throw new IllegalStateException("RocksDB put failed for " + record.deliveryId, e);
        }
    }

    @Override
    public boolean remove(String deliveryId) {
        if (closed) {
            throw new IllegalStateException("store is closed");
        }
        try {
            db.delete(deliveryId.getBytes(StandardCharsets.UTF_8));
            return true;
        } catch (RocksDBException e) {
            throw new IllegalStateException("RocksDB delete failed for " + deliveryId, e);
        }
    }

    @Override
    public Record get(String deliveryId) {
        try {
            byte[] value = db.get(deliveryId.getBytes(StandardCharsets.UTF_8));
            return value == null ? null : decode(value);
        } catch (RocksDBException e) {
            log.warn("RocksDB get failed for {}", deliveryId, e);
            return null;
        }
    }

    @Override
    public void iterate(Consumer<Record> visitor) {
        try (RocksIterator it = db.newIterator()) {
            for (it.seekToFirst(); it.isValid(); it.next()) {
                byte[] keyBytes = it.key();
                if (keyBytes.length > 0 && keyBytes[0] == RECEIPTS[0]) {
                    break;
                }
                Record record;
                try {
                    record = decode(it.value());
                } catch (RuntimeException e) {
                    // #5481: one corrupt record must never fail recover() (and thus startup) on
                    // every restart. Quarantine it — delete the record and count it — so the next
                    // boot starts clean, and continue the walk. The record's message is covered by
                    // the broker's redelivery bound (at-least-once).
                    String key = new String(keyBytes, StandardCharsets.UTF_8);
                    try {
                        db.delete(keyBytes);
                        quarantinedRecords.incrementAndGet();
                        log.warn("quarantined undecodable delivery-state record {}: {}", key, e.toString());
                    } catch (RocksDBException delEx) {
                        log.warn("quarantined record {} but delete failed: {}", key, delEx.toString());
                    }
                    continue;
                }
                visitor.accept(record);
            }
        }
    }

    /** #5481: diagnostic counter of quarantined (deleted, undecodable) records. */
    public long quarantinedRecordCount() {
        return quarantinedRecords.get();
    }

    @Override
    public int count() {
        int[] n = {0};
        try (RocksIterator it = db.newIterator()) {
            for (it.seekToFirst(); it.isValid(); it.next()) {
                byte[] key = it.key();
                if (key.length > 0 && key[0] == RECEIPTS[0]) {
                    break;
                }
                n[0]++;
            }
        }
        return n[0];
    }

    @Override
    public void flush() {
        try (FlushOptions flushOptions = new FlushOptions().setWaitForFlush(true)) {
            db.flush(flushOptions);
        } catch (RocksDBException e) {
            log.warn("RocksDB flush failed", e);
        }
    }

    @Override
    public void close() {
        if (closed) {
            return;
        }
        closed = true;
        db.close();
    }

    /**
     * #5481 V2 encoding: every string field is Base64(UTF-8) — non-ASCII clients/topics round-trip
     * losslessly and the {@code |} separator can never appear inside a field. Written as UTF-8
     * (Base64 is ASCII, so the byte space is identical).
     */
    private static byte[] encode(Record r) {
        java.util.Base64.Encoder b64 = java.util.Base64.getEncoder();
        return (V2_PREFIX
            + b64.encodeToString(r.deliveryId.getBytes(StandardCharsets.UTF_8)) + "|"
            + b64.encodeToString(r.topic.getBytes(StandardCharsets.UTF_8)) + "|"
            + r.partition + "|"
            + r.offset + "|"
            + b64.encodeToString(r.clientId.getBytes(StandardCharsets.UTF_8)) + "|"
            + r.attempt + "|"
            + r.nextAttemptAtMs + "|"
            + b64.encodeToString(r.encodedEvent))
            .getBytes(StandardCharsets.UTF_8);
    }

    /**
     * Decodes both the V2 (Base64 fields, {@code v2|} marker) and the legacy V1 (raw
     * pipe-joined ASCII) formats. A malformed V2 record throws; {@link #iterate} quarantines
     * the record so one bad byte never blocks recovery/boot.
     */
    private static Record decode(byte[] value) {
        String s = new String(value, StandardCharsets.UTF_8);
        if (s.startsWith(V2_PREFIX)) {
            return decodeV2(s);
        }
        return decodeLegacyV1(s);
    }

    private static Record decodeV2(String s) {
        // v2|b64(deliveryId)|b64(topic)|partition|offset|b64(clientId)|attempt|nextAttemptAtMs|b64(event)
        java.util.Base64.Decoder b64 = java.util.Base64.getDecoder();
        String[] parts = s.split("\\|", 9);
        if (parts.length != 9) {
            throw new IllegalArgumentException("malformed V2 delivery record (fields=" + parts.length + ")");
        }
        String deliveryId = utf8(b64, parts[1]);
        String topic = utf8(b64, parts[2]);
        int partition = Integer.parseInt(parts[3]);
        long offset = Long.parseLong(parts[4]);
        String clientId = utf8(b64, parts[5]);
        int attempt = Integer.parseInt(parts[6]);
        long nextAttemptAtMs = Long.parseLong(parts[7]);
        byte[] encodedEvent = b64.decode(parts[8]);
        return new Record(deliveryId, topic, partition, offset, clientId, attempt, nextAttemptAtMs, encodedEvent);
    }

    private static String utf8(java.util.Base64.Decoder b64, String field) {
        return new String(b64.decode(field), StandardCharsets.UTF_8);
    }

    /**
     * #5481: legacy V1 records (raw ASCII fields) are still readable so an upgrade never
     * strands in-flight deliveries. V1 clients with non-ASCII ids were already corrupted at
     * write time (stored as {@code ?}s) — that damage is unfixable, and the record decodes
     * with whatever the broker redelivery bound covers. A V1 record whose fields fail to
     * parse (e.g. a literal {@code |} in the old topic) throws, and {@link #iterate}
     * quarantines it.
     */
    private static Record decodeLegacyV1(String s) {
        // deliveryId|topic|partition|offset|clientId|attempt|nextAttemptAtMs|b64
        // The base64 payload never contains '|', so the last '|' is the b64 boundary.
        int p1 = s.indexOf('|');
        int p2 = s.indexOf('|', p1 + 1);
        int p3 = s.indexOf('|', p2 + 1);
        int p4 = s.indexOf('|', p3 + 1);
        int p5 = s.indexOf('|', p4 + 1);
        int p6 = s.indexOf('|', p5 + 1);
        int p7 = s.indexOf('|', p6 + 1);
        String deliveryId = s.substring(0, p1);
        String topic = s.substring(p1 + 1, p2);
        int partition = Integer.parseInt(s.substring(p2 + 1, p3));
        long offset = Long.parseLong(s.substring(p3 + 1, p4));
        String clientId = s.substring(p4 + 1, p5);
        int attempt = Integer.parseInt(s.substring(p5 + 1, p6));
        long nextAttemptAtMs = Long.parseLong(s.substring(p6 + 1, p7));
        byte[] encodedEvent = java.util.Base64.getDecoder().decode(s.substring(p7 + 1));
        return new Record(deliveryId, topic, partition, offset, clientId, attempt, nextAttemptAtMs, encodedEvent);
    }
}
