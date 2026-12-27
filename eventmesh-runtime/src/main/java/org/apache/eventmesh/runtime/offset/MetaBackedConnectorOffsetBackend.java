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

import org.apache.eventmesh.runtime.meta.MetaStore;

import java.util.HashMap;
import java.util.Map;

import lombok.extern.slf4j.Slf4j;

/**
 * Cluster-shared, durable {@link ConnectorOffsetBackend} backed by the control-plane
 * {@link MetaStore} (issue #5444).
 *
 * <p>One record per connector at {@code /em/connector-offset/<connectorId>}. Because Meta is the
 * cluster's source of truth, a connector that is rescheduled onto another Runtime instance — or
 * whose Runtime restarts — still reads the same checkpoint, which is what makes connector failover
 * at-least-once instead of replay-from-scratch.</p>
 *
 * <p>{@link #close()} does not close the underlying {@link MetaStore}; it is owned by the Runtime
 * and outlives this wrapper.</p>
 */
@Slf4j
public class MetaBackedConnectorOffsetBackend implements ConnectorOffsetBackend {

    /** Meta key prefix for connector checkpoints. Cluster-shared, namespace-stable. */
    public static final String PREFIX = org.apache.eventmesh.runtime.meta.MetaKeys.CONNECTOR_OFFSET_PREFIX;

    private final MetaStore meta;

    public MetaBackedConnectorOffsetBackend(MetaStore meta) {
        this.meta = meta;
    }

    private static String key(String connectorId) {
        return PREFIX + connectorId;
    }

    @Override
    public String get(String connectorId) {
        if (connectorId == null) {
            return null;
        }
        try {
            return meta.get(key(connectorId));
        } catch (RuntimeException e) {
            // A Meta outage is not "no checkpoint": surface it instead of letting the caller
            // resume from scratch and replay the whole source. MetaStoreUnavailableException
            // (issue #5707) already tells "absent" from "unavailable" at the store boundary.
            log.warn("connector offset read failed for {}: {}", connectorId, e.toString());
            throw e;
        }
    }

    @Override
    public boolean put(String connectorId, String offset) {
        if (connectorId == null || offset == null) {
            return false;
        }
        try {
            meta.put(key(connectorId), offset);
            return true;
        } catch (org.apache.eventmesh.runtime.meta.MetaStoreUnavailableException unavailable) {
            // A Meta outage is not a rejected checkpoint: surface it so callers (and the admin
            // HTTP surface) report 503 instead of a generic write failure.
            log.warn("connector offset write failed for {}: {}", connectorId, unavailable.toString());
            throw unavailable;
        } catch (RuntimeException e) {
            log.warn("connector offset write failed for {}: {}", connectorId, e.toString());
            return false;
        }
    }

    @Override
    public Map<String, String> all() {
        Map<String, String> out = new HashMap<>();
        for (Map.Entry<String, String> e : meta.getWithPrefix(PREFIX).entrySet()) {
            String k = e.getKey();
            out.put(k.startsWith(PREFIX) ? k.substring(PREFIX.length()) : k, e.getValue());
        }
        return out;
    }

    @Override
    public void close() {
        // Do NOT close the underlying MetaStore — it is owned by the Runtime.
    }
}
