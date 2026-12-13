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

import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;

import javax.crypto.Mac;
import javax.crypto.spec.SecretKeySpec;

/**
 * Receiver-side verification for EventMesh webhook pushes (issue #5484 item 4): the signature
 * covers {@code timestamp + "." + body}, so a receiver that also checks the timestamp's freshness
 * (tolerance window) and remembers recent delivery ids can detect and reject replays.
 *
 * <pre>
 *   WebHookSignatureVerifier verifier = new WebHookSignatureVerifier(secret, 5 * 60_000L);
 *   if (!verifier.verify(body, timestampHeader, signatureHeader)) {
 *       respond 401; // stale timestamp OR tampered body/timestamp/signature
 *   }
 * </pre>
 *
 * <p>All comparisons are constant-time. A null/blank header fails closed. This class is
 * stateless; replay <em>dedup</em> (remembering delivery ids) stays the receiver's job — the
 * {@code X-Em-Delivery-Id} header carries the id to dedup on.</p>
 */
public final class WebHookSignatureVerifier {

    private final byte[] secret;
    /** Allowed clock skew + staleness, in millis (both directions of the comparison). */
    private final long toleranceMs;

    public WebHookSignatureVerifier(String secret, long toleranceMs) {
        this.secret = secret.getBytes(StandardCharsets.UTF_8);
        this.toleranceMs = toleranceMs;
    }

    /**
     * Verify one delivery: the MAC must cover {@code ts + "." + body} and the timestamp must be
     * within {@code [now - tolerance, now + tolerance]}.
     *
     * @param body      the raw request body bytes
     * @param timestamp the {@code X-Em-Timestamp} header value (epoch-millis)
     * @param signature the {@code X-Em-Signature} header value (hex)
     * @return true only when both the signature and the freshness check pass
     */
    public boolean verify(byte[] body, String timestamp, String signature) {
        if (body == null || timestamp == null || timestamp.isBlank() || signature == null || signature.isBlank()) {
            return false;
        }
        long ts;
        try {
            ts = Long.parseLong(timestamp.trim());
        } catch (NumberFormatException e) {
            return false;
        }
        long now = System.currentTimeMillis();
        if (Math.abs(now - ts) > toleranceMs) {
            // Stale or future-dated: even a valid signature over an old POST is a replay
            // candidate — reject it.
            return false;
        }
        byte[] tsBytes = Long.toString(ts).getBytes(StandardCharsets.UTF_8);
        byte[] message = new byte[tsBytes.length + 1 + body.length];
        message[tsBytes.length] = '.';
        System.arraycopy(tsBytes, 0, message, 0, tsBytes.length);
        System.arraycopy(body, 0, message, tsBytes.length + 1, body.length);
        byte[] expected;
        try {
            Mac mac = Mac.getInstance("HmacSHA256");
            mac.init(new SecretKeySpec(secret, "HmacSHA256"));
            expected = mac.doFinal(message);
        } catch (Exception e) {
            throw new IllegalStateException("HmacSHA256 unavailable", e);
        }
        return MessageDigest.isEqual(expected, hex(signature.trim()));
    }

    private static byte[] hex(String value) {
        if (value.length() % 2 != 0) {
            return new byte[0];
        }
        byte[] out = new byte[value.length() / 2];
        for (int i = 0; i < out.length; i++) {
            int hi = Character.digit(value.charAt(i * 2), 16);
            int lo = Character.digit(value.charAt(i * 2 + 1), 16);
            if (hi < 0 || lo < 0) {
                return new byte[0];
            }
            out[i] = (byte) ((hi << 4) | lo);
        }
        return out;
    }
}
