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

import org.rocksdb.Options;
import org.rocksdb.RocksDB;
import org.rocksdb.RocksDBException;
import org.rocksdb.RocksIterator;

import lombok.extern.slf4j.Slf4j;

/**
 * Durable {@link ConnectorOffsetBackend} backed by a local RocksDB instance (issue #5444).
 *
 * <p>Used in single-instance mode: checkpoints survive a Runtime restart, so a connector that
 * restarts with the Runtime resumes from its last committed position instead of replaying the
 * source from the beginning. It is <b>not</b> shared — a connector that fails over to another
 * Runtime instance needs {@link MetaBackedConnectorOffsetBackend}.</p>
 */
@Slf4j
public class RocksDbConnectorOffsetBackend implements ConnectorOffsetBackend {

    static {
        RocksDB.loadLibrary();
    }

    private final RocksDB db;

    /**
     * Open (or create) a connector-checkpoint store at {@code path}.
     *
     * @param path filesystem directory for the RocksDB instance
     */
    public RocksDbConnectorOffsetBackend(String path) {
        Options options = new Options().setCreateIfMissing(true);
        try {
            this.db = RocksDB.open(options, path);
        } catch (RocksDBException e) {
            // Same posture as RocksDBOffsetStore: refuse to start rather than serve from a
            // possibly-wiped store (an empty re-created DB would silently reset every connector
            // checkpoint and replay every source from the beginning).
            throw new IllegalStateException("failed to open RocksDB connector-offset store at " + path
                + "; if the data dir is corrupt, restore from backup or wipe it deliberately"
                + " (connector sources will replay from their earliest position)", e);
        }
        options.close();
    }

    @Override
    public String get(String connectorId) {
        if (connectorId == null) {
            return null;
        }
        try {
            byte[] value = db.get(connectorId.getBytes(StandardCharsets.UTF_8));
            return value == null ? null : new String(value, StandardCharsets.UTF_8);
        } catch (RocksDBException e) {
            log.warn("RocksDB connector-offset get failed for {}", connectorId, e);
            throw new IllegalStateException("connector offset read failed for " + connectorId, e);
        }
    }

    @Override
    public boolean put(String connectorId, String offset) {
        if (connectorId == null || offset == null) {
            return false;
        }
        try {
            db.put(connectorId.getBytes(StandardCharsets.UTF_8), offset.getBytes(StandardCharsets.UTF_8));
            return true;
        } catch (RocksDBException e) {
            log.warn("RocksDB connector-offset put failed for {}", connectorId, e);
            return false;
        }
    }

    @Override
    public Map<String, String> all() {
        Map<String, String> out = new HashMap<>();
        try (RocksIterator it = db.newIterator()) {
            for (it.seekToFirst(); it.isValid(); it.next()) {
                out.put(new String(it.key(), StandardCharsets.UTF_8),
                    new String(it.value(), StandardCharsets.UTF_8));
            }
        }
        return out;
    }

    @Override
    public void close() {
        db.close();
    }
}
