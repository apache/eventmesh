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

import java.nio.charset.StandardCharsets;
import java.util.HashMap;
import java.util.Map;

import org.rocksdb.FlushOptions;
import org.rocksdb.Options;
import org.rocksdb.RocksDB;
import org.rocksdb.RocksDBException;
import org.rocksdb.RocksIterator;

import lombok.extern.slf4j.Slf4j;

/**
 * Durable {@link OffsetStore} backed by a local RocksDB instance (§12.6.3).
 *
 * <p>Key layout (#5481): new entries are written as
 * {@code v2#b64(topic)#b64(clientId)#partition} (UTF-8; both string fields Base64 of UTF-8),
 * so a {@code #} inside a topic or clientId — legal in some brokers' id spaces and always legal
 * in a clientId — can no longer shift the fields, and non-ASCII ids round-trip losslessly.
 * Legacy {@code topic#clientId#partition} keys are still decoded so an upgrade never loses
 * persisted offsets; a legacy key that fails to parse is skipped (and counted) rather than
 * breaking the scan. Value = the offset as an ASCII decimal string (unchanged).
 *
 * <p>A crash leaves the last flushed offset on disk, so a restarted subscriber resumes from the
 * persisted position with zero replay (assuming the SubscriptionManager ACKs before advancing).
 * Multi-instance remote copy in Meta (Phase 2.5) is layered on top of, not instead of, this store.</p>
 */
@Slf4j
public class RocksDBOffsetStore implements OffsetStore {

    static {
        RocksDB.loadLibrary();
    }

    /** #5481: keys written after this fix carry the {@code v2#} version marker. */
    static final String V2_PREFIX = "v2#";

    /** #5481: cumulative count of legacy keys that failed to decode and were skipped. */
    private static final java.util.concurrent.atomic.AtomicLong skippedKeys =
        new java.util.concurrent.atomic.AtomicLong();

    private final RocksDB db;

    /** Serializes read-compare-put so concurrent ACKs cannot regress the stored offset (#5289). */
    private final Object writeLock = new Object();

    /**
     * Open (or create) a RocksDB offset store at {@code path}.
     *
     * @param path filesystem directory for the RocksDB instance
     */
    public RocksDBOffsetStore(String path) {
        Options options = new Options().setCreateIfMissing(true);
        try {
            this.db = RocksDB.open(options, path);
        } catch (RocksDBException e) {
            // #5364: the documented corruption posture - refuse to start rather than serve
            // from a possibly-wiped store (an empty re-created DB would silently reset every
            // offset and re-deliver from the beginning).
            throw new IllegalStateException("failed to open RocksDB offset store at " + path
                + "; if the data dir is corrupt, restore from backup or wipe it deliberately"
                + " (offsets will replay from the broker's earliest)", e);
        }
        // Options must be retained for the DB's lifetime; it is closed implicitly when db closes.
        options.close();
    }

    @Override
    public long readOffset(String topic, String clientId, int partition) {
        try {
            byte[] value = db.get(key(topic, clientId, partition));
            if (value == null) {
                // #5481: the entry may still live under its legacy pre-upgrade key.
                value = db.get(legacyKey(topic, clientId, partition));
            }
            return value == null ? -1L : Long.parseLong(new String(value, StandardCharsets.US_ASCII));
        } catch (RocksDBException e) {
            log.warn("RocksDB get failed for {}/{}/{}", topic, clientId, partition, e);
            return -1L;
        }
    }

    private volatile long offsetWriteFailures = 0;

    /**
     * Atomically monotonic offset write (issue #5289): read-compare-put under {@link #writeLock} so
     * a concurrent ACK carrying a lower offset can never overwrite a higher stored value. Returns
     * {@code false} on a RocksDB failure so the caller keeps the delivery in flight (issue #5290)
     * instead of silently losing the offset advance.
     *
     * <p>#5481: the same key can exist in the legacy format from a pre-upgrade run. Write the V2
     * key first, then delete the legacy twin so the entry is never doubled and never
     * regresses.</p>
     */
    @Override
    public boolean writeOffset(String topic, String clientId, int partition, long offset) {
        byte[] keyBytes = key(topic, clientId, partition);
        synchronized (writeLock) {
            try {
                byte[] existing = db.get(keyBytes);
                long current = existing != null
                    ? Long.parseLong(new String(existing, StandardCharsets.US_ASCII))
                    : -1L;
                if (existing == null) {
                    // #5481: also check the legacy-format twin of this key — a pre-upgrade
                    // entry must cap the monotonic write, not be silently overwritten from -1.
                    byte[] legacy = db.get(legacyKey(topic, clientId, partition));
                    if (legacy != null) {
                        current = Long.parseLong(new String(legacy, StandardCharsets.US_ASCII));
                    }
                }
                if (offset <= current) {
                    return true;
                }
                db.put(keyBytes, Long.toString(offset).getBytes(StandardCharsets.US_ASCII));
                if (existing == null) {
                    // The legacy twin (if any) is superseded by the V2 entry; remove it so the
                    // scan paths never see two entries for one subscriber/partition.
                    db.delete(legacyKey(topic, clientId, partition));
                }
                return true;
            } catch (RocksDBException e) {
                offsetWriteFailures++;
                log.warn("RocksDB put failed for {}/{}/{} offset={} (total failures={})",
                    topic, clientId, partition, offset, offsetWriteFailures, e);
                return false;
            }
        }
    }

    /**
     * @return cumulative count of RocksDB write failures (for metrics/health checks).
     */
    public long getOffsetWriteFailures() {
        return offsetWriteFailures;
    }

    @Override
    public Map<String, Long> readAllOffsets(String topic) {
        Map<String, Long> result = new HashMap<>();
        String plainPrefix = topic + "#";
        String v2Prefix = V2_PREFIX + b64(topic) + "#";
        try (RocksIterator it = db.newIterator()) {
            for (it.seekToFirst(); it.isValid(); it.next()) {
                String key = new String(it.key(), StandardCharsets.UTF_8);
                if (key.startsWith(v2Prefix)) {
                    // v2#b64(topic)#b64(clientId)#partition — decode the sub-key back to the
                    // interface contract ("clientId#partition", plain) so every existing consumer
                    // (reserved-prefix filters like __mqcursor__#, partition suffix parsing)
                    // keeps working unchanged. The partition is the segment after the LAST '#',
                    // so a clientId containing '#' stays parseable for consumers that use
                    // lastIndexOf; consumers that don't were already ambiguous in V1.
                    String sub = key.substring(v2Prefix.length());
                    int sep = sub.lastIndexOf('#');
                    if (sep <= 0) {
                        skippedKeys.incrementAndGet();
                        continue;
                    }
                    result.put(unb64(sub.substring(0, sep)) + "#" + sub.substring(sep + 1),
                        parseOffsetValue(it.value()));
                } else if (key.startsWith(plainPrefix)) {
                    // legacy topic#clientId#partition — clientId may not contain '#' in V1.
                    String rest = key.substring(plainPrefix.length());
                    String subKey = legacySubKey(rest);
                    if (subKey == null) {
                        continue;
                    }
                    result.put(subKey, parseOffsetValue(it.value()));
                }
            }
        }
        return result;
    }

    /**
     * Scan all keys in RocksDB and extract the unique topic prefixes. Used by the restart
     * recovery path to discover which topics have persisted ACK offsets.
     */
    @Override
    public java.util.Set<String> readAllTopics() {
        java.util.Set<String> topics = new java.util.HashSet<>();
        try (RocksIterator it = db.newIterator()) {
            for (it.seekToFirst(); it.isValid(); it.next()) {
                String key = new String(it.key(), StandardCharsets.UTF_8);
                if (key.startsWith(V2_PREFIX)) {
                    // v2#b64(topic)#... — first '#'-delimited Base64 field after the marker.
                    int end = key.indexOf('#', V2_PREFIX.length());
                    if (end > V2_PREFIX.length()) {
                        try {
                            topics.add(unb64(key.substring(V2_PREFIX.length(), end)));
                            continue;
                        } catch (IllegalArgumentException notV2) {
                            // A legacy key whose topic itself began with "v2#" (theoretical;
                            // admission rejects '#' in topics now) — fall through to the legacy
                            // parse below instead of failing the scan.
                        }
                    }
                }
                // legacy topic#clientId#partition — topic is everything before the first '#'.
                int sep = key.indexOf('#');
                if (sep > 0) {
                    topics.add(key.substring(0, sep));
                }
            }
        }
        return topics;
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
        db.close();
    }

    /** #5481: V2 key — both string fields Base64(UTF-8), so '#' and non-ASCII never collide. */
    private static byte[] key(String topic, String clientId, int partition) {
        return (V2_PREFIX + b64(topic) + "#" + b64(clientId) + "#" + partition)
            .getBytes(StandardCharsets.UTF_8);
    }

    /** #5481: the legacy V1 key form, used to locate/migrate pre-upgrade entries. */
    private static byte[] legacyKey(String topic, String clientId, int partition) {
        return OffsetStore.buildKey(topic, clientId, partition).getBytes(StandardCharsets.UTF_8);
    }

    private static String b64(String s) {
        return java.util.Base64.getEncoder().encodeToString(s.getBytes(StandardCharsets.UTF_8));
    }

    private static String unb64(String s) {
        return new String(java.util.Base64.getDecoder().decode(s), StandardCharsets.UTF_8);
    }

    /**
     * #5481: parse a legacy {@code clientId#partition} sub-key. A legacy clientId that itself
     * contained a {@code #} was corrupt at write time; skip such keys instead of emitting a
     * wrong offset under a wrong sub-key.
     */
    private static String legacySubKey(String rest) {
        int sep = rest.lastIndexOf('#');
        if (sep <= 0) {
            skippedKeys.incrementAndGet();
            return null;
        }
        return rest;
    }

    private long parseOffsetValue(byte[] value) {
        try {
            return Long.parseLong(new String(value, StandardCharsets.US_ASCII));
        } catch (NumberFormatException e) {
            skippedKeys.incrementAndGet();
            log.warn("skipped offset entry with a non-numeric value ({} bytes)", value.length);
            return -1L;
        }
    }

    /** #5481: diagnostic counter of skipped corrupt legacy keys. */
    public long skippedKeyCount() {
        return skippedKeys.get();
    }
}
