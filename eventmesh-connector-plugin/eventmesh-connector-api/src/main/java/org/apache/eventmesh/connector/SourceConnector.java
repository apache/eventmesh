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

import java.util.List;
import java.util.Properties;

import io.cloudevents.CloudEvent;

/**
 * Source-side connector: pulls CloudEvents from an external system (MySQL binlog, a source MQ, an
 * HTTP feed, …) for the {@code ConnectorRuntime} to publish into EventMesh over HTTP (§8).
 *
 * <p>Implementations own their own offset (e.g. binlog position); {@link #commit(CloudEvent)} is the
 * at-least-once checkpoint — only called after EventMesh has accepted the publish.</p>
 */
public interface SourceConnector {

    enum CheckpointMode {
        RUNTIME_RESUME, CONNECTOR_NATIVE, BROKER_ACK_ON_POLL, REPLAY_ONLY
    }

    default CheckpointMode checkpointMode() {
        return supportsResume() ? CheckpointMode.RUNTIME_RESUME : CheckpointMode.REPLAY_ONLY;
    }

    /** Initialize with config properties (bootstrap, topic, credentials…). */
    void init(Properties props);

    /**
     * Resume from a runtime-managed offset (the last-committed marker). Connectors with native
     * offset (Kafka commitSync) may ignore this; connectors without native offset use it to seek.
     */
    default void resume(String lastOffset) {
        // no-op by default — connectors override if they support runtime-managed offset
    }

    /**
     * Whether {@link #resume(String)} actually repositions this connector (issue #5444).
     *
     * <p>The runtime-managed checkpoint is only meaningful for connectors that can seek with it.
     * The default is {@code false} so the runtime can report "the stored checkpoint will be
     * ignored and this source will replay from its own start position" instead of implying that
     * recovery works. Connectors that implement {@code resume} must override this to {@code true}.</p>
     */
    default boolean supportsResume() {
        return false;
    }

    /** Pull the next batch from the external system (empty list when nothing ready). */
    List<CloudEvent> poll();

    /**
     * Checkpoint the source offset up to and including {@code lastPublished}.
     */
    void commit(CloudEvent lastPublished);
}
