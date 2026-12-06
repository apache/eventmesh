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
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.wire.EventMeshFrame;
import org.apache.eventmesh.runtime.security.gate.GateDecision;
import org.apache.eventmesh.runtime.security.gate.RequestContext;

import java.util.Collections;
import java.util.Properties;

import org.junit.jupiter.api.Test;

/** Configuration → {@link SecurityProfile} (issue #5452). */
class SecurityProfileTest {

    private static Properties props(String... kv) {
        Properties p = new Properties();
        for (int i = 0; i < kv.length; i += 2) {
            p.setProperty(kv[i], kv[i + 1]);
        }
        return p;
    }

    private static GateDecision decide(SecurityProfile profile, String credential, String clientId) {
        RequestContext rc = RequestContext.builder(RequestContext.Operation.PUBLISH)
            .topic("orders")
            .clientId(clientId)
            .credential(credential)
            .remoteAddress("127.0.0.1")
            .source("http")
            .traceContext(Collections.emptyMap())
            .build();
        return profile.gate().check(rc, EventMeshFrame.event(Collections.emptyMap(), new byte[0]));
    }

    @Test
    void noTokensMeansNoGateAndAWarning() {
        SecurityProfile profile = SecurityProfile.from(props());
        assertEquals(SecurityProfile.Mode.WARN, profile.mode());
        assertFalse(profile.isConfigured());
        assertNull(profile.gate());
    }

    @Test
    void requiredModeRefusesToStartWithoutTokens() {
        IllegalStateException e = assertThrows(IllegalStateException.class,
            () -> SecurityProfile.from(props("eventmesh.security.mode", "required")));
        assertTrue(e.getMessage().contains("eventmesh.security.tokens"), e.getMessage());
    }

    @Test
    void disabledModeInstallsNothing() {
        SecurityProfile profile = SecurityProfile.from(props(
            "eventmesh.security.mode", "disabled",
            "eventmesh.security.tokens", "t1"));
        assertFalse(profile.isConfigured());
    }

    @Test
    void unknownModeIsRejected() {
        assertThrows(IllegalArgumentException.class,
            () -> SecurityProfile.from(props("eventmesh.security.mode", "yolo")));
    }

    @Test
    void tokensGateEveryRequest() {
        SecurityProfile profile = SecurityProfile.from(props(
            "eventmesh.security.mode", "required",
            "eventmesh.security.tokens", "s3cret"));

        assertTrue(profile.isConfigured());
        assertFalse(decide(profile, null, "c1").isAllowed(), "missing credential");
        assertFalse(decide(profile, "wrong", "c1").isAllowed(), "wrong credential");
        assertTrue(decide(profile, "s3cret", "c1").isAllowed(), "raw token");
        assertTrue(decide(profile, "Bearer s3cret", "c1").isAllowed(), "bearer spelling");
    }

    @Test
    void aclRulesAreParsedAndDefaultDeny() {
        SecurityProfile profile = SecurityProfile.from(props(
            "eventmesh.security.mode", "required",
            "eventmesh.security.tokens", "t1",
            "eventmesh.security.acl.rules", "ALLOW:clientA:orders:PUBLISH;DENY:*:internal.*:ANY:100"));

        assertNotNull(profile.gate());
        assertTrue(decide(profile, "t1", "clientA").isAllowed(), "explicit allow");
        assertFalse(decide(profile, "t1", "clientB").isAllowed(), "no matching rule → default deny");
    }

    @Test
    void malformedAclRuleIsRejected() {
        assertThrows(IllegalArgumentException.class, () -> SecurityProfile.from(props(
            "eventmesh.security.tokens", "t1",
            "eventmesh.security.acl.rules", "ALLOW:only-two")));
    }

    @Test
    void quotaAndAuditAreWiredWhenEnabled() {
        SecurityProfile profile = SecurityProfile.from(props(
            "eventmesh.security.mode", "required",
            "eventmesh.security.tokens", "t1",
            "eventmesh.security.quota.enabled", "true",
            "eventmesh.security.quota.throughput", "1",
            "eventmesh.security.audit", "true"));

        assertTrue(profile.summary().contains("TenantQuotaManager"), profile.summary());
        assertTrue(profile.summary().contains("LoggingAuditSink"), profile.summary());
        // window throughput of 1: the second request from the same quota key is rejected
        assertTrue(decide(profile, "t1", "c1").isAllowed());
        assertFalse(decide(profile, "t1", "c1").isAllowed(), "quota exhausted");
    }
}
