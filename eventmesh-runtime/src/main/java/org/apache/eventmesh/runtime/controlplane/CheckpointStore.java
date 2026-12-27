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

package org.apache.eventmesh.runtime.controlplane;

import java.util.Map;

/**
 * Connector checkpoint facade (issue #5708) over the {@code /em/connector-offset/<connectorId>}
 * key space, shared with {@code MetaBackedConnectorOffsetBackend}.
 *
 * <p>The stored value is the bare offset string, so the record carries no stored version:
 * {@link Checkpoint#epoch()} is {@link ControlPlaneEpoch#ZERO} and {@link #compareAndSet}
 * conditions on the raw offset value instead.</p>
 */
public interface CheckpointStore {

    /**
     * One connector checkpoint.
     *
     * @param connectorId the stable connector id
     * @param offset      the persisted offset
     * @param epoch       the record version ({@link ControlPlaneEpoch#ZERO}: unversioned)
     */
    @SuppressWarnings("checkstyle:MethodName")
    record Checkpoint(String connectorId, String offset, ControlPlaneEpoch epoch) {
    }

    /**
     * @return the checkpoint, or {@code null} when the connector has never checkpointed
     */
    @Consistency(ConsistencyLevel.LINEARIZABLE_READ)
    Checkpoint checkpoint(String connectorId);

    /**
     * @return every checkpoint, keyed by connector id
     */
    @Consistency(ConsistencyLevel.EVENTUAL_READ)
    Map<String, Checkpoint> checkpoints();

    /**
     * Persist {@code offset} unconditionally (the existing connector writer path).
     *
     * @return the stored checkpoint
     */
    @Consistency(ConsistencyLevel.LAST_WRITER_WINS)
    Checkpoint put(String connectorId, String offset);

    /**
     * Advance the checkpoint only if it still holds {@code expectedOffset} ({@code null} = no
     * checkpoint yet).
     *
     * @return true only when the stored offset matched and was replaced
     */
    @Consistency(ConsistencyLevel.STRONG_CAS)
    boolean compareAndSet(String connectorId, String expectedOffset, String newOffset);
}
