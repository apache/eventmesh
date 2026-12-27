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

import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;

/**
 * The shared bearer-credential comparison for the runtime's transport adapters (issue #5711).
 *
 * <p>HTTP control-plane auth (#5454), the internal forward token (#5453) and the legacy gRPC
 * interceptor (#5484) each implemented "is this header {@code Bearer <secret>}" — the HTTP paths
 * constant-time, the gRPC path by extracting the token and comparing separately. One helper so
 * every edge compares the same way.</p>
 */
public final class EdgeAuth {

    /** The scheme prefix of an {@code Authorization: Bearer <token>} header. */
    public static final String BEARER_PREFIX = "Bearer ";

    private EdgeAuth() {
    }

    /**
     * Length-independent, content constant-time comparison (#5446 pattern). {@code null} never
     * matches.
     */
    public static boolean constantTimeEquals(String expected, String actual) {
        if (expected == null || actual == null) {
            return false;
        }
        return MessageDigest.isEqual(
            expected.getBytes(StandardCharsets.UTF_8), actual.getBytes(StandardCharsets.UTF_8));
    }

    /**
     * True when {@code authorizationHeader} is exactly {@code "Bearer " + expectedToken}.
     * An unset/empty expected token never matches (the endpoint must fail closed itself).
     */
    public static boolean bearerMatches(String expectedToken, String authorizationHeader) {
        if (expectedToken == null || expectedToken.isEmpty() || authorizationHeader == null) {
            return false;
        }
        return constantTimeEquals(BEARER_PREFIX + expectedToken, authorizationHeader);
    }

    /**
     * The token of an {@code Authorization: Bearer <token>} header, or {@code null} when the
     * header is missing, uses another scheme, or carries an empty token.
     */
    public static String bearerToken(String authorizationHeader) {
        if (authorizationHeader == null || !authorizationHeader.startsWith(BEARER_PREFIX)) {
            return null;
        }
        String token = authorizationHeader.substring(BEARER_PREFIX.length());
        return token.isEmpty() ? null : token;
    }
}
