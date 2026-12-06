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

import java.util.HashMap;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Process-local {@link ConnectorOffsetBackend} — the default when nothing is wired, and the
 * behaviour the Runtime had before issue #5444.
 *
 * <p><b>No durability, no sharing:</b> every checkpoint is lost when this JVM exits and is
 * invisible to other Runtime instances. Production wiring installs a durable backend instead
 * (see {@code EventMeshApplication}); this class exists for tests and for deployments that
 * explicitly accept replay-after-restart.</p>
 */
public class InMemoryConnectorOffsetBackend implements ConnectorOffsetBackend {

    private final ConcurrentHashMap<String, String> table = new ConcurrentHashMap<>();

    @Override
    public String get(String connectorId) {
        return connectorId == null ? null : table.get(connectorId);
    }

    @Override
    public boolean put(String connectorId, String offset) {
        if (connectorId == null || offset == null) {
            return false;
        }
        table.put(connectorId, offset);
        return true;
    }

    @Override
    public Map<String, String> all() {
        return new HashMap<>(table);
    }

    @Override
    public void close() {
        table.clear();
    }
}
