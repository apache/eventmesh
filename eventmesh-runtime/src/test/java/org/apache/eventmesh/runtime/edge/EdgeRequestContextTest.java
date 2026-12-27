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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.security.AclRule;
import org.apache.eventmesh.runtime.security.gate.RequestContext;

import java.util.Map;

import org.junit.jupiter.api.Test;

/**
 * Issue #5711: all transports infer the gate operation and build the gate context the same way.
 */
class EdgeRequestContextTest {

    @Test
    void publishPathsMapToPublish() {
        assertEquals(RequestContext.Operation.PUBLISH, EdgeRequestContext.inferHttpOperation("/events/publish"));
        assertEquals(RequestContext.Operation.PUBLISH, EdgeRequestContext.inferHttpOperation("/events/lite/publish"));
        assertEquals(RequestContext.Operation.PUBLISH, EdgeRequestContext.inferHttpOperation("/events/reply"));
        assertEquals(RequestContext.Operation.PUBLISH, EdgeRequestContext.inferHttpOperation("/eventmesh/publish"));
    }

    @Test
    void subscribeAndPollPathsMapToSubscribe() {
        assertEquals(RequestContext.Operation.SUBSCRIBE, EdgeRequestContext.inferHttpOperation("/events/poll"));
        assertEquals(RequestContext.Operation.SUBSCRIBE, EdgeRequestContext.inferHttpOperation("/events/subscribe"));
        assertEquals(RequestContext.Operation.SUBSCRIBE, EdgeRequestContext.inferHttpOperation("/events/unsubscribe"));
        assertEquals(RequestContext.Operation.SUBSCRIBE, EdgeRequestContext.inferHttpOperation("/events/stream"));
        assertEquals(RequestContext.Operation.SUBSCRIBE, EdgeRequestContext.inferHttpOperation("/events/lite/poll"));
        assertEquals(RequestContext.Operation.SUBSCRIBE, EdgeRequestContext.inferHttpOperation("/eventmesh/subscribe"));
        assertEquals(RequestContext.Operation.SUBSCRIBE, EdgeRequestContext.inferHttpOperation("/eventmesh/unsubscribe"));
    }

    @Test
    void ackAgentAndSessionPathsMapToTheirOperations() {
        assertEquals(RequestContext.Operation.ACK, EdgeRequestContext.inferHttpOperation("/events/ack"));
        assertEquals(RequestContext.Operation.ADMIN, EdgeRequestContext.inferHttpOperation("/agent/register"));
        assertEquals(RequestContext.Operation.ADMIN, EdgeRequestContext.inferHttpOperation("/session/open"));
    }

    @Test
    void unknownOrNullPathDefaultsToPublish() {
        assertEquals(RequestContext.Operation.PUBLISH, EdgeRequestContext.inferHttpOperation("/other"));
        assertEquals(RequestContext.Operation.PUBLISH, EdgeRequestContext.inferHttpOperation(null));
    }

    @Test
    void aclActionMirrorsTheRequestContextMapping() {
        assertEquals(AclRule.Action.PUBLISH, EdgeRequestContext.aclActionFor(RequestContext.Operation.PUBLISH));
        assertEquals(AclRule.Action.SUBSCRIBE, EdgeRequestContext.aclActionFor(RequestContext.Operation.SUBSCRIBE));
        assertEquals(AclRule.Action.SUBSCRIBE, EdgeRequestContext.aclActionFor(RequestContext.Operation.ACK));
        assertEquals(AclRule.Action.REQUEST, EdgeRequestContext.aclActionFor(RequestContext.Operation.A2A));
        assertEquals(AclRule.Action.ADMIN, EdgeRequestContext.aclActionFor(RequestContext.Operation.ADMIN));
        assertEquals(AclRule.Action.CONNECTOR, EdgeRequestContext.aclActionFor(RequestContext.Operation.CONNECTOR));
        assertEquals(AclRule.Action.CONNECTOR, EdgeRequestContext.aclActionFor(null));
    }

    @Test
    void builderPrefillsTransportFieldsAndToleratesNullTrace() {
        Map<String, String> trace = Map.of("traceparent", "00-abc-def-01");
        RequestContext context = EdgeRequestContext.builder(
                RequestContext.Operation.PUBLISH, "ws", "orders", "client-1", "tenant-a",
                "Bearer token", "127.0.0.1", trace)
            .build();
        assertEquals(RequestContext.Operation.PUBLISH, context.getOperation());
        assertEquals("ws", context.getSource());
        assertEquals("orders", context.getTopic());
        assertEquals("client-1", context.getClientId());
        assertEquals("tenant-a", context.getTenantId());
        assertEquals("Bearer token", context.getCredential());
        assertEquals("127.0.0.1", context.getRemoteAddress());
        assertEquals(trace, context.getTraceContext());
        assertEquals("tenant-a", context.getPrincipal(), "principal falls back to tenantId");
        assertEquals("tenant-a", context.getQuotaKey(), "quotaKey falls back to tenantId");

        RequestContext noTrace = EdgeRequestContext.builder(
                RequestContext.Operation.SUBSCRIBE, "http", null, "client-2", null, null, null, null)
            .build();
        assertTrue(noTrace.getTraceContext().isEmpty());
        assertNull(noTrace.getTopic());
        assertEquals("client-2", noTrace.getPrincipal());
    }
}
