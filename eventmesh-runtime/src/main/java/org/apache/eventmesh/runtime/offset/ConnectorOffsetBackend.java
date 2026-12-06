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

import java.util.Map;

/**
 * Backing store for the connector checkpoints the Connector Runtime keeps on the Runtime side
 * (§8.9, issue #5444).
 *
 * <p>Keys are <b>stable connector ids</b> (plus an optional source partition), never the target
 * EventMesh topic — two connectors publishing into the same topic must not share a checkpoint.</p>
 *
 * <p>Implementations differ in their durability and sharing guarantees, and the choice is a
 * deployment decision, not an implementation detail:</p>
 * <ul>
 *   <li>{@link RocksDbConnectorOffsetBackend} — durable across restarts, single instance.</li>
 *   <li>{@link MetaBackedConnectorOffsetBackend} — durable <em>and</em> cluster-shared, so a
 *       connector that fails over to another Runtime instance still finds its checkpoint.</li>
 *   <li>{@link InMemoryConnectorOffsetBackend} — process-local; offsets are lost on restart.
 *       Tests and explicitly non-durable deployments only.</li>
 * </ul>
 */
public interface ConnectorOffsetBackend {

    /**
     * @return the stored checkpoint, or {@code null} when this connector has never checkpointed
     */
    String get(String connectorId);

    /**
     * Persist the checkpoint.
     *
     * @return {@code true} when the write reached the backing store; {@code false} on a backend
     *         failure — the caller must surface it rather than assume the checkpoint advanced
     */
    boolean put(String connectorId, String offset);

    /**
     * All stored checkpoints, keyed by connector id. Backs the {@code /connector/offset} listing
     * and the Connector Runtime's {@code /offsets} admin view.
     */
    Map<String, String> all();

    /** Release resources. After close the backend must not be used. */
    void close();
}
