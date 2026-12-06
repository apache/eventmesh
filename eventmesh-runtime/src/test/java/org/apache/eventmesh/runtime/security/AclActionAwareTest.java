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

package org.apache.eventmesh.runtime.security;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.security.gate.AuditSink;
import org.apache.eventmesh.runtime.security.gate.GateDecision;
import org.apache.eventmesh.runtime.security.gate.QuotaManager;
import org.apache.eventmesh.runtime.security.gate.RequestContext;
import org.apache.eventmesh.runtime.security.gate.SecurityGate;

import java.util.List;
import java.util.Map;

import org.junit.jupiter.api.Test;

/**
 * Issue #5457: ACL rules must be action-aware. A publish grant must not imply subscribe, a
 * subscribe deny must not block publish, and an action-less request must be denied.
 */
class AclActionAwareTest {

    private static EventMeshFrame frame() {
        return EventMeshFrame.event(Map.of("id", "e-1", "source", "svc", "type", "t"), new byte[0]);
    }

    private static FilterContext ctx(AclRule.Action action) {
        return new FilterContext("orders", "client-1", "tenantA", "tok", "127.0.0.1", action);
    }

    private static SecurityGate gate(AclFilter acl) {
        return new SecurityGate(new FilterChain(acl), QuotaManager.unlimited(), AuditSink.disabled());
    }

    private static RequestContext request(RequestContext.Operation op) {
        return RequestContext.builder(op).tenantId("tenantA").topic("orders").source("test").build();
    }

    @Test
    void publishGrantDoesNotImplySubscribe() {
        AclFilter acl = new AclFilter(List.of(
            new AclRule("tenantA", "orders", AclRule.Action.PUBLISH, AclRule.Effect.ALLOW, 10)));

        assertTrue(acl.check(frame(), ctx(AclRule.Action.PUBLISH)).isAllowed(),
            "the granted action must be allowed");
        assertFalse(acl.check(frame(), ctx(AclRule.Action.SUBSCRIBE)).isAllowed(),
            "a publish-only grant must not allow subscribing");
        assertFalse(acl.check(frame(), ctx(AclRule.Action.REQUEST)).isAllowed(),
            "a publish-only grant must not allow an A2A request");
    }

    @Test
    void subscribeDenyDoesNotBlockPublish() {
        AclFilter acl = new AclFilter(List.of(
            new AclRule("tenantA", "orders", AclRule.Action.SUBSCRIBE, AclRule.Effect.DENY, 10),
            new AclRule("tenantA", "orders", AclRule.Action.PUBLISH, AclRule.Effect.ALLOW, 5)));

        assertFalse(acl.check(frame(), ctx(AclRule.Action.SUBSCRIBE)).isAllowed(),
            "the denied action must be refused");
        assertTrue(acl.check(frame(), ctx(AclRule.Action.PUBLISH)).isAllowed(),
            "a subscribe deny must not block publishing");
    }

    @Test
    void anyActionStillMatchesEveryRequest() {
        AclFilter acl = new AclFilter(List.of(
            new AclRule("tenantA", "orders", AclRule.Action.ANY, AclRule.Effect.ALLOW, 10)));

        assertTrue(acl.check(frame(), ctx(AclRule.Action.PUBLISH)).isAllowed());
        assertTrue(acl.check(frame(), ctx(AclRule.Action.SUBSCRIBE)).isAllowed());
        assertTrue(acl.check(frame(), ctx(AclRule.Action.ADMIN)).isAllowed());
    }

    @Test
    void requestWithoutAnActionIsDenied() {
        AclFilter acl = new AclFilter(List.of(
            new AclRule("*", "*", AclRule.Action.ANY, AclRule.Effect.ALLOW, 10)));

        FilterVerdict verdict = acl.check(frame(),
            new FilterContext("orders", "client-1", "tenantA", "tok", "127.0.0.1"));
        assertFalse(verdict.isAllowed(),
            "an action-less request must not match every rule — it must be denied");
        assertEquals(FilterVerdict.STATUS_FORBIDDEN, verdict.getRejectStatus());
    }

    @Test
    void gateEndToEndEnforcesTheAction() {
        AclFilter acl = new AclFilter(List.of(
            new AclRule("tenantA", "orders", AclRule.Action.PUBLISH, AclRule.Effect.ALLOW, 10)));
        SecurityGate gate = gate(acl);

        GateDecision publish = gate.check(request(RequestContext.Operation.PUBLISH), frame());
        assertTrue(publish.isAllowed(), "the granted publish must pass the gate");

        GateDecision subscribe = gate.check(request(RequestContext.Operation.SUBSCRIBE), frame());
        assertFalse(subscribe.isAllowed(), "a publish grant must not let a subscribe through the gate");
        assertEquals(403, subscribe.getRejectStatus());
    }

    @Test
    void adminOperationNeedsAnExplicitAdminRule() {
        AclFilter acl = new AclFilter(List.of(
            new AclRule("tenantA", "orders", AclRule.Action.PUBLISH, AclRule.Effect.ALLOW, 10)));
        SecurityGate gate = gate(acl);

        GateDecision admin = gate.check(request(RequestContext.Operation.ADMIN), frame());
        assertFalse(admin.isAllowed(),
            "an ADMIN request must not match a publish rule — it needs an explicit ADMIN rule");
    }
}
