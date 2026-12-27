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

package org.apache.eventmesh.runtime.meta;

/**
 * Neutral key-space contract for the control-plane {@link MetaStore} (issue #5710).
 *
 * <p>The generic store implementations ({@code NacosMetaStore}, {@code InMemoryMetaStore}) route
 * watches and enumerations by key prefix. They used to reach into the business registries that
 * own those prefixes ({@code a2a.MetaAgentCardRegistry.PREFIX},
 * {@code offset.MetaBackedConnectorOffsetBackend.PREFIX}), which closed package cycles between
 * {@code cluster} and {@code a2a}/{@code offset}. The prefixes now live here, in a package that
 * depends on no other runtime package; the owning registries keep their public constants as
 * aliases so existing callers and key formats are unchanged.</p>
 */
public final class MetaKeys {

    /** Agent-card registry prefix: {@code /em/agent-cards/<agentId>}. */
    public static final String AGENT_CARD_PREFIX = "/em/agent-cards/";

    /** Connector offset backend prefix: {@code /em/connector-offset/<connectorId>}. */
    public static final String CONNECTOR_OFFSET_PREFIX = "/em/connector-offset/";

    private MetaKeys() {
    }
}
