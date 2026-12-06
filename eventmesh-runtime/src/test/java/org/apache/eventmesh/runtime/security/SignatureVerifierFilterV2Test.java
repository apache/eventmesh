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
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.common.wire.EventMeshFrame;

import java.nio.charset.StandardCharsets;
import java.util.Map;

import org.junit.jupiter.api.Test;

/**
 * Issue #5456: the signature must cover the payload, must be unambiguous, and must not be
 * replayable.
 */
class SignatureVerifierFilterV2Test {

    private static final FilterContext CTX = new FilterContext("orders", "client-1", "tenantA", "tok", "127.0.0.1");

    private static EventMeshFrame frame(String id, String source, String type, String payload) {
        return EventMeshFrame.event(
            Map.of("id", id, "source", source, "type", type),
            payload == null ? new byte[0] : payload.getBytes(StandardCharsets.UTF_8));
    }

    @Test
    void tamperedPayloadIsRejected() {
        SignatureVerifierFilter verifier = new SignatureVerifierFilter("shared-secret");
        EventMeshFrame signed = verifier.signFrame(frame("e-1", "svc", "order.created", "{\"amount\":1}"));

        assertTrue(verifier.check(signed, CTX).isAllowed(), "the untampered frame must verify");

        // v1 signed only id|source|type, so swapping the body kept the signature valid.
        EventMeshFrame tampered = signed.withAttribute("id", "e-1")
            .withAttribute("source", "svc")
            .withAttribute("type", "order.created");
        EventMeshFrame withNewBody = EventMeshFrame.event(tampered.attributes(),
            "{\"amount\":1000000}".getBytes(StandardCharsets.UTF_8));
        assertFalse(verifier.check(withNewBody, CTX).isAllowed(),
            "a payload swap must invalidate the signature");
    }

    @Test
    void tamperedSubjectIsRejected() {
        SignatureVerifierFilter verifier = new SignatureVerifierFilter("shared-secret");
        EventMeshFrame signed = verifier.signFrame(
            EventMeshFrame.event(Map.of("id", "e-1", "source", "svc", "type", "t", "subject", "alice"),
                "body".getBytes(StandardCharsets.UTF_8)));

        EventMeshFrame tampered = signed.withAttribute("subject", "mallory");
        assertFalse(verifier.check(tampered, CTX).isAllowed(), "subject must be covered by the signature");
    }

    @Test
    void delimiterAmbiguityIsGone() {
        SignatureVerifierFilter verifier = new SignatureVerifierFilter("shared-secret");
        // v1 concatenated with '|' and no escaping, so these two distinct frames shared a signature.
        String first = SignatureVerifierFilter.canonical(frame("a|b", "c", "t", null));
        String second = SignatureVerifierFilter.canonical(frame("a", "b|c", "t", null));
        assertNotEquals(first, second, "length-prefixed fields must not collide across boundaries");
    }

    @Test
    void replayOfTheSameFrameIsRejected() {
        SignatureVerifierFilter verifier = new SignatureVerifierFilter("shared-secret");
        EventMeshFrame signed = verifier.signFrame(frame("e-1", "svc", "t", "body"));

        assertTrue(verifier.check(signed, CTX).isAllowed(), "the first presentation must verify");
        assertFalse(verifier.check(signed, CTX).isAllowed(), "the same nonce must not be accepted twice");
    }

    @Test
    void expiredSignatureIsRejected() {
        SignatureVerifierFilter verifier = new SignatureVerifierFilter("shared-secret", 1000L);
        EventMeshFrame signed = verifier.signFrame(frame("e-1", "svc", "t", "body"))
            .withAttribute(SignatureVerifierFilter.EXT_SIGNATURE_TIMESTAMP,
                Long.toString(System.currentTimeMillis() - 60_000L));

        FilterVerdict verdict = verifier.check(signed, CTX);
        assertFalse(verdict.isAllowed(), "a signature outside the window must be rejected");
        assertEquals(FilterVerdict.STATUS_UNAUTHENTICATED, verdict.getRejectStatus());
    }

    @Test
    void legacyV1SignatureIsRejected() {
        SignatureVerifierFilter verifier = new SignatureVerifierFilter("shared-secret");
        EventMeshFrame legacy = frame("e-1", "svc", "t", "body")
            .withAttribute(SignatureVerifierFilter.EXT_SIGNATURE, verifier.sign("e-1|svc|t"));

        FilterVerdict verdict = verifier.check(legacy, CTX);
        assertFalse(verdict.isAllowed(), "a v1 signature covers neither the payload nor a timestamp");
        assertTrue(verdict.getReason().contains("signature version"), verdict.getReason());
    }

    @Test
    void missingNonceOrTimestampIsRejected() {
        SignatureVerifierFilter verifier = new SignatureVerifierFilter("shared-secret");
        EventMeshFrame signed = verifier.signFrame(frame("e-1", "svc", "t", "body"));

        assertFalse(verifier.check(signed.withAttribute(SignatureVerifierFilter.EXT_SIGNATURE_NONCE, ""), CTX)
            .isAllowed(), "an empty nonce must be rejected");
        assertFalse(verifier.check(
            signed.withAttribute(SignatureVerifierFilter.EXT_SIGNATURE_TIMESTAMP, "not-a-number"), CTX)
            .isAllowed(), "a malformed timestamp must be rejected");
    }

    @Test
    void payloadDigestIsStableForEmptyPayloads() {
        SignatureVerifierFilter verifier = new SignatureVerifierFilter("shared-secret");
        EventMeshFrame signed = verifier.signFrame(frame("e-1", "svc", "t", null));
        assertTrue(verifier.check(signed, CTX).isAllowed(), "an empty payload must still verify");
    }
}
