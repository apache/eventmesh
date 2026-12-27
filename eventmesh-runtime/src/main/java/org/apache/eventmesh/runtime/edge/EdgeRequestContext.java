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

package org.apache.eventmesh.runtime.edge;

import org.apache.eventmesh.runtime.security.AclRule;
import org.apache.eventmesh.runtime.security.gate.RequestContext;

import java.util.Map;

/**
 * One builder for the {@link RequestContext} every transport hands to the security gate
 * (issue #5711).
 *
 * <p>The HTTP edge inferred the gate operation from the request path and set {@code source=http};
 * the WebSocket handshake always built a SUBSCRIBE context with {@code source=ws}; the gRPC
 * bridge had no context at all. The path-to-operation classification and the operation-to-ACL
 * mapping live here so all transports agree on the operation and the ACL action.</p>
 */
public final class EdgeRequestContext {

    private EdgeRequestContext() {
    }

    /**
     * Infer the gate operation from a request path: publish paths → PUBLISH, poll / subscribe /
     * stream paths → SUBSCRIBE, ack → ACK, the agent / session control plane → ADMIN. Any other
     * path defaults to PUBLISH (the pre-split behaviour).
     */
    public static RequestContext.Operation inferHttpOperation(String path) {
        String p = path == null ? "" : path;
        if (p.startsWith("/events/publish") || p.startsWith("/events/lite/publish")
                || p.startsWith("/events/reply") || p.startsWith("/eventmesh/publish")) {
            return RequestContext.Operation.PUBLISH;
        }
        if (p.startsWith("/events/poll") || p.startsWith("/events/subscribe")
                || p.startsWith("/events/unsubscribe") || p.startsWith("/events/stream")
                || p.startsWith("/events/lite/poll")
                || p.startsWith("/eventmesh/subscribe") || p.startsWith("/eventmesh/unsubscribe")) {
            return RequestContext.Operation.SUBSCRIBE;
        }
        if (p.startsWith("/events/ack")) {
            return RequestContext.Operation.ACK;
        }
        if (p.startsWith("/agent/") || p.startsWith("/session/")) {
            return RequestContext.Operation.ADMIN;
        }
        return RequestContext.Operation.PUBLISH;
    }

    /**
     * Map a gate operation onto the ACL rule action for the legacy {@code filterChain} path
     * (#5457) — the gate path gets it from {@code RequestContext.aclAction()}.
     */
    public static AclRule.Action aclActionFor(RequestContext.Operation operation) {
        if (operation == null) {
            return AclRule.Action.CONNECTOR;
        }
        switch (operation) {
            case PUBLISH:
                return AclRule.Action.PUBLISH;
            case SUBSCRIBE:
            case ACK:
                return AclRule.Action.SUBSCRIBE;
            case A2A:
                return AclRule.Action.REQUEST;
            case ADMIN:
                return AclRule.Action.ADMIN;
            case CONNECTOR:
            default:
                return AclRule.Action.CONNECTOR;
        }
    }

    /**
     * A {@link RequestContext.Builder} pre-filled with the transport-level fields (operation,
     * source, routing identity, credential, remote address and trace context). The caller adds
     * the resolved identity's principal / quota key / roles / scopes when it has one.
     */
    public static RequestContext.Builder builder(RequestContext.Operation operation, String source,
        String topic, String clientId, String tenantId, String credential, String remoteAddress,
        Map<String, String> traceContext) {
        return RequestContext.builder(operation)
            .topic(topic)
            .clientId(clientId)
            .tenantId(tenantId)
            .credential(credential)
            .remoteAddress(remoteAddress)
            .source(source)
            .traceContext(traceContext == null ? Map.of() : traceContext);
    }
}
