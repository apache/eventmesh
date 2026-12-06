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

package org.apache.eventmesh.connector;

import java.util.Map;

/**
 * Runtime-managed offset store for connectors (§8.9). Each connector's last-committed position is
 * persisted as a {@code key → value} pair (key = the <b>connector id</b>, value = connector-specific
 * offset marker, e.g. CloudEvent id, Kafka partition+offset, binlog position).
 *
 * <p>Connectors with native offset (Kafka {@code commitSync}) can use that <em>and</em> the runtime
 * store for runtime-level tracking. Connectors without native offset (HTTP source, file source) use
 * the runtime store as their primary checkpoint.</p>
 */
public interface ConnectorOffsetStore {

    void put(String key, String value);

    String get(String key);

    Map<String, String> all();

    /**
     * Whether the backing store can currently be read (issue #5444).
     *
     * <p>{@link #get(String)} returning {@code null} means "no checkpoint yet". An <em>unreachable</em>
     * store must not be reported the same way, otherwise a connector would silently resume from its
     * own start position and replay the whole source. Implementations that talk to a remote service
     * override this and probe it; the runtime refuses to start a source when it returns
     * {@code false}.</p>
     */
    default boolean isAvailable() {
        return true;
    }

    void flush();

    void close();
}
