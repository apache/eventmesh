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

import org.apache.eventmesh.common.wire.EventMeshFrame;

import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.Locale;
import java.util.Map;
import java.util.UUID;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentMap;

import javax.crypto.Mac;
import javax.crypto.spec.SecretKeySpec;

/**
 * Verifies an HMAC-SHA256 signature over a canonical projection of the frame (§13.4.4), so the
 * receiver can detect tampering and assert provenance. The signature travels in the
 * {@code emsignature} attribute (no hyphens — CloudEvents extension-name rules).
 *
 * <h2>Signature version 2 (issue #5456)</h2>
 * <p>Version 1 signed only {@code id|source|type}, which meant the payload could be replaced
 * freely while the signature still verified, the signature never expired (so a captured frame
 * could be replayed forever), and the unescaped {@code |} separator let content move across
 * field boundaries. Version 2 fixes all three:</p>
 * <ul>
 *   <li>the projection covers {@code id}, {@code source}, {@code type}, {@code subject},
 *       {@code time}, {@code datacontenttype} <b>and a SHA-256 digest of the payload bytes</b>;</li>
 *   <li>every field is length-prefixed, so no two distinct attribute sets can produce the same
 *       canonical string;</li>
 *   <li>a timestamp ({@code emsignaturets}) and a nonce ({@code emsignaturenonce}) are signed and
 *       required: a signature outside {@code eventmesh.security.signature.maxSkewMs} (default
 *       5 minutes) is rejected, and a nonce seen inside the window is rejected as a replay.</li>
 * </ul>
 *
 * <p>The version travels in {@code emsignatureversion}; a frame without it — a v1 signature — is
 * rejected. Producers should use {@link #signFrame(EventMeshFrame)}, which stamps the version,
 * timestamp, nonce and signature in one call.</p>
 */
public class SignatureVerifierFilter implements IngressFilter {

    /** Attribute carrying the hex-encoded HMAC-SHA256 signature. */
    public static final String EXT_SIGNATURE = "emsignature";
    /** Attribute carrying the signature scheme version. */
    public static final String EXT_SIGNATURE_VERSION = "emsignatureversion";
    /** Attribute carrying the signing timestamp (epoch millis), signed and window-checked. */
    public static final String EXT_SIGNATURE_TIMESTAMP = "emsignaturets";
    /** Attribute carrying the single-use nonce, signed and replay-checked. */
    public static final String EXT_SIGNATURE_NONCE = "emsignaturenonce";

    /** Current signature scheme version. */
    public static final String SIGNATURE_VERSION = "2";

    /** Default accepted clock skew / signature lifetime. */
    public static final long DEFAULT_MAX_SKEW_MS = 5 * 60 * 1000L;
    /** Upper bound on retained nonces; the cache is pruned when it is exceeded. */
    private static final int MAX_TRACKED_NONCES = 100_000;

    private final byte[] secret;
    private final long maxSkewMs;
    private final ConcurrentMap<String, Long> seenNonces = new ConcurrentHashMap<>();

    public SignatureVerifierFilter(String secret) {
        this(secret, Long.getLong("eventmesh.security.signature.maxSkewMs", DEFAULT_MAX_SKEW_MS));
    }

    public SignatureVerifierFilter(String secret, long maxSkewMs) {
        this.secret = secret.getBytes(StandardCharsets.UTF_8);
        this.maxSkewMs = maxSkewMs;
    }

    @Override
    public FilterVerdict check(EventMeshFrame frame, FilterContext ctx) {
        // The signature travels in the frame attributes under the same key the legacy CloudEvent
        // extension used, so a signed CE-JSON payload becomes a signed frame automatically after
        // the cloudevents FrameAdaptor round-trip.
        Map<String, String> attributes = frame.attributes();
        String provided = attributes.get(EXT_SIGNATURE);
        if (provided == null) {
            return FilterVerdict.deny(FilterVerdict.STATUS_UNAUTHENTICATED, "missing signature");
        }
        // #5456: a v1 signature covers neither the payload nor a timestamp, so it is not accepted.
        if (!SIGNATURE_VERSION.equals(attributes.get(EXT_SIGNATURE_VERSION))) {
            return FilterVerdict.deny(FilterVerdict.STATUS_UNAUTHENTICATED,
                "unsupported or missing signature version (expected " + SIGNATURE_VERSION + ")");
        }
        String timestamp = attributes.get(EXT_SIGNATURE_TIMESTAMP);
        String nonce = attributes.get(EXT_SIGNATURE_NONCE);
        if (timestamp == null || nonce == null || nonce.isEmpty()) {
            return FilterVerdict.deny(FilterVerdict.STATUS_UNAUTHENTICATED,
                "missing signature timestamp or nonce");
        }
        long signedAt;
        try {
            signedAt = Long.parseLong(timestamp);
        } catch (NumberFormatException e) {
            return FilterVerdict.deny(FilterVerdict.STATUS_UNAUTHENTICATED, "malformed signature timestamp");
        }
        long now = System.currentTimeMillis();
        if (Math.abs(now - signedAt) > maxSkewMs) {
            return FilterVerdict.deny(FilterVerdict.STATUS_UNAUTHENTICATED,
                "signature outside the accepted time window");
        }
        String expected = sign(canonical(frame));
        if (!constantTimeEquals(expected, provided)) {
            return FilterVerdict.deny(FilterVerdict.STATUS_UNAUTHENTICATED, "signature mismatch");
        }
        if (!registerNonce(nonce, now)) {
            return FilterVerdict.deny(FilterVerdict.STATUS_UNAUTHENTICATED, "replayed signature nonce");
        }
        return FilterVerdict.allow();
    }

    /**
     * Stamp a frame with the version, a fresh timestamp, a fresh nonce and the matching signature.
     * This is the producer-side counterpart of {@link #check}.
     *
     * @param frame the frame to sign
     * @return a copy carrying the signature attributes
     */
    public EventMeshFrame signFrame(EventMeshFrame frame) {
        EventMeshFrame stamped = frame
            .withAttribute(EXT_SIGNATURE_VERSION, SIGNATURE_VERSION)
            .withAttribute(EXT_SIGNATURE_TIMESTAMP, Long.toString(System.currentTimeMillis()))
            .withAttribute(EXT_SIGNATURE_NONCE, UUID.randomUUID().toString());
        return stamped.withAttribute(EXT_SIGNATURE, sign(canonical(stamped)));
    }

    /**
     * Compute the signature over {@code message} — also used by clients/tests to produce the value
     * placed in the {@code emsignature} extension/attribute.
     */
    public String sign(String message) {
        try {
            Mac mac = Mac.getInstance("HmacSHA256");
            mac.init(new SecretKeySpec(secret, "HmacSHA256"));
            byte[] raw = mac.doFinal(message.getBytes(StandardCharsets.UTF_8));
            return toHex(raw);
        } catch (Exception e) {
            throw new IllegalStateException("HMAC-SHA256 unavailable", e);
        }
    }

    /**
     * Version-2 canonical projection: length-prefixed attributes plus a SHA-256 digest of the
     * payload, so no two distinct frames share a canonical string and no field can be swapped.
     */
    static String canonical(EventMeshFrame frame) {
        Map<String, String> a = frame.attributes();
        StringBuilder sb = new StringBuilder(128);
        sb.append(SIGNATURE_VERSION).append('\n');
        appendField(sb, a.get("id"));
        appendField(sb, a.get("source"));
        appendField(sb, a.get("type"));
        appendField(sb, a.get("subject"));
        appendField(sb, a.get("time"));
        appendField(sb, a.get("datacontenttype"));
        appendField(sb, a.get(EXT_SIGNATURE_TIMESTAMP));
        appendField(sb, a.get(EXT_SIGNATURE_NONCE));
        appendField(sb, payloadDigest(frame));
        return sb.toString();
    }

    private static void appendField(StringBuilder sb, String value) {
        String v = value == null ? "" : value;
        sb.append(v.length()).append(':').append(v);
    }

    /** Hex SHA-256 of the payload bytes, so the body is covered without copying it inline. */
    private static String payloadDigest(EventMeshFrame frame) {
        byte[] data = frame.data();
        if (data == null) {
            return "";
        }
        try {
            return toHex(MessageDigest.getInstance("SHA-256").digest(data));
        } catch (NoSuchAlgorithmException e) {
            throw new IllegalStateException("SHA-256 unavailable", e);
        }
    }

    /** Record a nonce; returns false when it was already used inside the accepted window. */
    private boolean registerNonce(String nonce, long now) {
        if (seenNonces.size() > MAX_TRACKED_NONCES) {
            long cutoff = now - maxSkewMs;
            seenNonces.entrySet().removeIf(e -> e.getValue() < cutoff);
        }
        Long previous = seenNonces.putIfAbsent(nonce, now);
        return previous == null || now - previous > maxSkewMs;
    }

    private static String toHex(byte[] bytes) {
        StringBuilder sb = new StringBuilder(bytes.length * 2);
        for (byte b : bytes) {
            sb.append(String.format(Locale.ROOT, "%02x", b & 0xff));
        }
        return sb.toString();
    }

    private static boolean constantTimeEquals(String a, String b) {
        if (a.length() != b.length()) {
            return false;
        }
        int diff = 0;
        for (int i = 0; i < a.length(); i++) {
            diff |= a.charAt(i) ^ b.charAt(i);
        }
        return diff == 0;
    }
}
