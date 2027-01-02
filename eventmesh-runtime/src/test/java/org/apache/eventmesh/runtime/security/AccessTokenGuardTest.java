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
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.util.Collections;
import java.util.HashMap;
import java.util.Map;
import java.util.Properties;

import org.junit.jupiter.api.Test;

import io.netty.handler.codec.http.DefaultFullHttpRequest;
import io.netty.handler.codec.http.HttpHeaderNames;
import io.netty.handler.codec.http.HttpMethod;
import io.netty.handler.codec.http.HttpRequest;
import io.netty.handler.codec.http.HttpVersion;

/** Admin fail-closed and HTTP traffic token gate behaviour. */
class AccessTokenGuardTest {

    private static Properties props(String... kv) {
        Properties p = new Properties();
        for (int i = 0; i < kv.length; i += 2) {
            p.setProperty(kv[i], kv[i + 1]);
        }
        return p;
    }

    private static Map<String, String> env(String... kv) {
        Map<String, String> m = new HashMap<>();
        for (int i = 0; i < kv.length; i += 2) {
            m.put(kv[i], kv[i + 1]);
        }
        return m;
    }

    private static HttpRequest request(String authorization) {
        DefaultFullHttpRequest request = new DefaultFullHttpRequest(HttpVersion.HTTP_1_1, HttpMethod.GET, "/");
        if (authorization != null) {
            request.headers().set(HttpHeaderNames.AUTHORIZATION, authorization);
        }
        return request;
    }

    @Test
    void adminIsLockedWithoutConfiguredToken() {
        AccessTokenGuard guard = AccessTokenGuard.forAdmin(props(), env());
        assertTrue(guard.isLocked());
        assertEquals(AccessTokenGuard.Result.LOCKED, guard.check(request(null)));
        assertEquals(AccessTokenGuard.Result.LOCKED, guard.check(request("Bearer anything")));
    }

    @Test
    void adminRequiresConfiguredBearerToken() {
        AccessTokenGuard guard = AccessTokenGuard.forAdmin(props(AccessTokenGuard.ADMIN_TOKEN_PROPERTY, "t0p"), env());
        assertFalse(guard.isLocked());
        assertEquals(AccessTokenGuard.Result.ALLOWED, guard.check(request("Bearer t0p")));
        assertEquals(AccessTokenGuard.Result.ALLOWED, guard.check(request("bearer t0p")));
        assertEquals(AccessTokenGuard.Result.ALLOWED, guard.check(request("t0p")));
        assertEquals(AccessTokenGuard.Result.UNAUTHORIZED, guard.check(request("Bearer wrong")));
        assertEquals(AccessTokenGuard.Result.UNAUTHORIZED, guard.check(request(null)));
        assertEquals(AccessTokenGuard.Result.UNAUTHORIZED, guard.check(request("")));
    }

    @Test
    void adminTokenFallsBackToEnvironment() {
        AccessTokenGuard guard = AccessTokenGuard.forAdmin(props(),
            env(AccessTokenGuard.ADMIN_TOKEN_ENV, "env-token"));
        assertEquals(AccessTokenGuard.Result.ALLOWED, guard.check(request("Bearer env-token")));
        assertEquals(AccessTokenGuard.Result.UNAUTHORIZED, guard.check(request("Bearer other")));
    }

    @Test
    void adminPropertyWinsOverEnvironment() {
        AccessTokenGuard guard = AccessTokenGuard.forAdmin(props(AccessTokenGuard.ADMIN_TOKEN_PROPERTY, "prop-token"),
            env(AccessTokenGuard.ADMIN_TOKEN_ENV, "env-token"));
        assertEquals(AccessTokenGuard.Result.ALLOWED, guard.check(request("Bearer prop-token")));
        assertEquals(AccessTokenGuard.Result.UNAUTHORIZED, guard.check(request("Bearer env-token")));
    }

    @Test
    void trafficWarnModeWithoutTokensKeepsLegacyBehaviour() {
        AccessTokenGuard guard = AccessTokenGuard.forTraffic(props());
        assertFalse(guard.isLocked());
        assertEquals(AccessTokenGuard.Result.ALLOWED, guard.check(request(null)));
        assertEquals(AccessTokenGuard.Result.ALLOWED, guard.check(request("Bearer anything")));
    }

    @Test
    void trafficDisabledModeAllowsAnonymous() {
        AccessTokenGuard guard = AccessTokenGuard.forTraffic(
            props(AccessTokenGuard.TRAFFIC_MODE_PROPERTY, "disabled"));
        assertEquals(AccessTokenGuard.Result.ALLOWED, guard.check(request(null)));
    }

    @Test
    void trafficRequiredModeWithoutTokensRefusesToStart() {
        assertThrows(IllegalStateException.class,
            () -> AccessTokenGuard.forTraffic(props(AccessTokenGuard.TRAFFIC_MODE_PROPERTY, "required")));
    }

    @Test
    void trafficTokensAreEnforcedInEveryMode() {
        for (String mode : new String[] {"warn", "required"}) {
            AccessTokenGuard guard = AccessTokenGuard.forTraffic(props(
                AccessTokenGuard.TRAFFIC_MODE_PROPERTY, mode,
                AccessTokenGuard.TRAFFIC_TOKENS_PROPERTY, " alpha , beta,,"));
            assertEquals(2, AccessTokenGuard.parseTokens(" alpha , beta,,").size());
            assertEquals(AccessTokenGuard.Result.ALLOWED, guard.check(request("Bearer alpha")), mode);
            assertEquals(AccessTokenGuard.Result.ALLOWED, guard.check(request("Bearer beta")), mode);
            assertEquals(AccessTokenGuard.Result.UNAUTHORIZED, guard.check(request("Bearer gamma")), mode);
            assertEquals(AccessTokenGuard.Result.UNAUTHORIZED, guard.check(request(null)), mode);
        }
    }

    @Test
    void unknownTrafficModeIsRejected() {
        assertThrows(IllegalArgumentException.class,
            () -> AccessTokenGuard.forTraffic(props(AccessTokenGuard.TRAFFIC_MODE_PROPERTY, "sometimes")));
    }

    @Test
    void bearerPrefixIsCaseInsensitiveAndStripped() {
        assertEquals("x", AccessTokenGuard.extractToken("Bearer x"));
        assertEquals("x", AccessTokenGuard.extractToken("bearer x"));
        assertEquals("x", AccessTokenGuard.extractToken("  BEARER   x  "));
        assertEquals("x", AccessTokenGuard.extractToken("x"));
        assertNull(AccessTokenGuard.extractToken("Bearer "));
        assertEquals(Collections.emptySet(), AccessTokenGuard.parseTokens(" , , "));
    }
}
