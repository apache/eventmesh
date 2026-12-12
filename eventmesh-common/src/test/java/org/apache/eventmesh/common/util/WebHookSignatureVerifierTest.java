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

package org.apache.eventmesh.common.util;

import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.nio.charset.StandardCharsets;
import java.util.Locale;

import javax.crypto.Mac;
import javax.crypto.spec.SecretKeySpec;

import org.junit.jupiter.api.Test;

/**
 * Issue #5484 item 4 acceptance: a replayed or stale timestamp is detectable. The receiver
 * recomputes the MAC over {@code ts + "." + body} and enforces a tolerance window — an old
 * delivery (even with a valid signature) is rejected, and a tampered timestamp breaks the MAC.
 */
class WebHookSignatureVerifierTest {

    private static final String SECRET = "s3cret";

    private static String sign(byte[] body, long ts) throws Exception {
        Mac mac = Mac.getInstance("HmacSHA256");
        mac.init(new SecretKeySpec(SECRET.getBytes(StandardCharsets.UTF_8), "HmacSHA256"));
        byte[] tsBytes = Long.toString(ts).getBytes(StandardCharsets.UTF_8);
        byte[] message = new byte[tsBytes.length + 1 + body.length];
        message[tsBytes.length] = '.';
        System.arraycopy(tsBytes, 0, message, 0, tsBytes.length);
        System.arraycopy(body, 0, message, tsBytes.length + 1, body.length);
        byte[] macBytes = mac.doFinal(message);
        StringBuilder hex = new StringBuilder(macBytes.length * 2);
        for (byte b : macBytes) {
            hex.append(String.format(Locale.ROOT, "%02x", b & 0xff));
        }
        return hex.toString();
    }

    @Test
    void freshSignatureWithinToleranceVerifies() throws Exception {
        byte[] body = "payload".getBytes(StandardCharsets.UTF_8);
        long now = System.currentTimeMillis();
        String sig = sign(body, now);
        assertTrue(new WebHookSignatureVerifier(SECRET, 60_000L).verify(body, Long.toString(now), sig),
            "a fresh, correctly-signed delivery must verify");
    }

    @Test
    void staleTimestampIsRejectedEvenWithAValidSignature() throws Exception {
        byte[] body = "payload".getBytes(StandardCharsets.UTF_8);
        long old = System.currentTimeMillis() - 30 * 60_000L; // 30 minutes ago
        String sig = sign(body, old);
        assertFalse(new WebHookSignatureVerifier(SECRET, 60_000L).verify(body, Long.toString(old), sig),
            "a delivery older than the tolerance window is a replay candidate — must be rejected");
    }

    @Test
    void tamperedTimestampBreaksTheMac() throws Exception {
        byte[] body = "payload".getBytes(StandardCharsets.UTF_8);
        long now = System.currentTimeMillis();
        String realSig = sign(body, now);
        // The receiver computes over ts + "." + body; a shifted ts in the header changes the
        // message, so the same signature no longer matches.
        assertFalse(new WebHookSignatureVerifier(SECRET, 60_000L)
            .verify(body, Long.toString(now - 60_000L), realSig),
            "a timestamp altered after signing must break verification");
    }

    @Test
    void garbageHeadersFailClosed() {
        WebHookSignatureVerifier verifier = new WebHookSignatureVerifier(SECRET, 60_000L);
        byte[] body = "x".getBytes(StandardCharsets.UTF_8);
        assertFalse(verifier.verify(body, "not-a-number", "00"));
        assertFalse(verifier.verify(body, null, "00"));
        assertFalse(verifier.verify(null, "1", "00"));
        assertFalse(verifier.verify(body, "1", "zz"));
    }
}
