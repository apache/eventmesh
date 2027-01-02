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

import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.util.Collections;
import java.util.LinkedHashSet;
import java.util.Locale;
import java.util.Map;
import java.util.Properties;
import java.util.Set;

import io.netty.handler.codec.http.HttpHeaderNames;
import io.netty.handler.codec.http.HttpRequest;

import lombok.extern.slf4j.Slf4j;

/**
 * Bearer-token authentication for the 1.12 runtime admin and HTTP traffic planes.
 *
 * <p>Until this guard existed both planes accepted every request (admin server on port 10106:
 * client management, topic management, configuration dump; HTTP traffic server: publish/subscribe/
 * ack). The guard mirrors the configuration names and behaviour of the 2.0 runtime so the same
 * deployment settings work on both lines:</p>
 *
 * <ul>
 *   <li><b>Admin plane</b> — {@code -Deventmesh.admin.token=<secret>} (or environment variable
 *       {@code EVENTMESH_ADMIN_TOKEN}). Fail-closed: without a configured token every admin request
 *       is answered with <b>503</b> ({@link Result#LOCKED}); a missing or wrong token with
 *       <b>401</b>.</li>
 *   <li><b>HTTP traffic plane</b> — {@code -Deventmesh.security.tokens=<tok1,tok2>} and
 *       {@code -Deventmesh.security.mode=warn|required|disabled} (default {@code warn}). Once
 *       tokens are configured, every request must carry {@code Authorization: Bearer <token>}
 *       (or the bare token). Without tokens: {@code warn} keeps the legacy unauthenticated
 *       behaviour and logs one warning at startup; {@code required} refuses to start; {@code
 *       disabled} stays silent.</li>
 * </ul>
 *
 * <p>Tokens are compared in constant time with {@link MessageDigest#isEqual(byte[], byte[])},
 * without short-circuiting across the configured token list.</p>
 */
@Slf4j
public final class AccessTokenGuard {

    /** Outcome of evaluating a request against the guard. */
    public enum Result {
        /** Request may proceed. */
        ALLOWED,
        /** A token is configured but the request carries a missing or wrong one → 401. */
        UNAUTHORIZED,
        /** No token is configured and the plane is fail-closed → 503. */
        LOCKED
    }

    public static final String TRAFFIC_TOKENS_PROPERTY = "eventmesh.security.tokens";
    public static final String TRAFFIC_MODE_PROPERTY = "eventmesh.security.mode";
    public static final String ADMIN_TOKEN_PROPERTY = "eventmesh.admin.token";
    public static final String ADMIN_TOKEN_ENV = "EVENTMESH_ADMIN_TOKEN";

    private static final String BEARER_PREFIX = "bearer ";

    private final Set<String> tokens;
    private final boolean failClosed;
    private final String scope;

    private AccessTokenGuard(final Set<String> tokens, final boolean failClosed, final String scope) {
        this.tokens = tokens;
        this.failClosed = failClosed;
        this.scope = scope;
    }

    /** Admin plane guard from the process environment / system properties. */
    public static AccessTokenGuard forAdmin() {
        return forAdmin(System.getProperties(), System.getenv());
    }

    static AccessTokenGuard forAdmin(final Properties props, final Map<String, String> env) {
        String raw = props.getProperty(ADMIN_TOKEN_PROPERTY, "");
        if (raw.trim().isEmpty()) {
            raw = env.getOrDefault(ADMIN_TOKEN_ENV, "");
        }
        Set<String> configured = raw.trim().isEmpty()
            ? Collections.emptySet()
            : Collections.singleton(raw.trim());
        if (configured.isEmpty()) {
            log.warn("No {} / {} configured: the admin HTTP server (port 10106) is locked (503) until an"
                + " admin token is set; requests with a wrong token get 401", ADMIN_TOKEN_PROPERTY, ADMIN_TOKEN_ENV);
        }
        return new AccessTokenGuard(configured, true, "admin");
    }

    /** HTTP traffic plane guard from the process environment / system properties. */
    public static AccessTokenGuard forTraffic() {
        return forTraffic(System.getProperties());
    }

    static AccessTokenGuard forTraffic(final Properties props) {
        String mode = props.getProperty(TRAFFIC_MODE_PROPERTY, "warn").trim().toLowerCase(Locale.ROOT);
        if ("disabled".equals(mode)) {
            return new AccessTokenGuard(Collections.emptySet(), false, "http-traffic");
        }
        if (!"warn".equals(mode) && !"required".equals(mode)) {
            throw new IllegalArgumentException(TRAFFIC_MODE_PROPERTY + " must be one of warn, required, disabled; got '"
                + mode + "'");
        }
        Set<String> configured = parseTokens(props.getProperty(TRAFFIC_TOKENS_PROPERTY, ""));
        boolean required = "required".equals(mode);
        if (configured.isEmpty()) {
            if (required) {
                throw new IllegalStateException(TRAFFIC_MODE_PROPERTY + "=required needs " + TRAFFIC_TOKENS_PROPERTY
                    + "=<comma-separated tokens>; refusing to start an unauthenticated HTTP traffic plane");
            }
            log.warn("HTTP traffic plane has no {} configured ({}={}): requests are accepted without authentication;"
                + " set a token or {}=required to enforce authentication",
                TRAFFIC_TOKENS_PROPERTY, TRAFFIC_MODE_PROPERTY, mode, TRAFFIC_MODE_PROPERTY);
        } else {
            log.info("HTTP traffic bearer-token authentication enabled ({} token(s) configured)", configured.size());
        }
        return new AccessTokenGuard(configured, false, "http-traffic");
    }

    public Result check(final HttpRequest request) {
        return check(request == null ? null : request.headers().get(HttpHeaderNames.AUTHORIZATION));
    }

    public Result check(final String authorizationHeader) {
        if (tokens.isEmpty()) {
            return failClosed ? Result.LOCKED : Result.ALLOWED;
        }
        return isAuthorized(authorizationHeader) ? Result.ALLOWED : Result.UNAUTHORIZED;
    }

    /** True when this plane has no credential configured and denies every request. */
    public boolean isLocked() {
        return failClosed && tokens.isEmpty();
    }

    public String scope() {
        return scope;
    }

    boolean isAuthorized(final String authorizationHeader) {
        String presented = extractToken(authorizationHeader);
        if (presented == null) {
            return false;
        }
        byte[] candidate = presented.getBytes(StandardCharsets.UTF_8);
        boolean matched = false;
        for (String token : tokens) {
            // No early exit: every configured token is compared in constant time.
            matched |= MessageDigest.isEqual(candidate, token.getBytes(StandardCharsets.UTF_8));
        }
        return matched;
    }

    /** Accepts both {@code Authorization: Bearer <token>} and the bare {@code Authorization: <token>}. */
    static String extractToken(final String authorizationHeader) {
        if (authorizationHeader == null) {
            return null;
        }
        String value = authorizationHeader.trim();
        if (value.equalsIgnoreCase("Bearer")) {
            return null;
        }
        if (value.regionMatches(true, 0, BEARER_PREFIX, 0, BEARER_PREFIX.length())) {
            value = value.substring(BEARER_PREFIX.length()).trim();
        }
        return value.isEmpty() ? null : value;
    }

    static Set<String> parseTokens(final String csv) {
        if (csv == null || csv.trim().isEmpty()) {
            return Collections.emptySet();
        }
        Set<String> parsed = new LinkedHashSet<>();
        for (String part : csv.split(",")) {
            String token = part.trim();
            if (!token.isEmpty()) {
                parsed.add(token);
            }
        }
        return Collections.unmodifiableSet(parsed);
    }
}
