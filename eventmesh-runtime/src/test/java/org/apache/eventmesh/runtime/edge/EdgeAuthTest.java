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
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.junit.jupiter.api.Test;

/**
 * Issue #5711: the shared bearer-credential comparison for the runtime's transport adapters.
 */
class EdgeAuthTest {

    @Test
    void constantTimeEqualsNeverMatchesNull() {
        assertTrue(EdgeAuth.constantTimeEquals("secret", "secret"));
        assertFalse(EdgeAuth.constantTimeEquals("secret", "secreT"));
        assertFalse(EdgeAuth.constantTimeEquals("secret", "secret2"));
        assertFalse(EdgeAuth.constantTimeEquals("secret", null));
        assertFalse(EdgeAuth.constantTimeEquals(null, "secret"));
        assertFalse(EdgeAuth.constantTimeEquals(null, null));
        assertTrue(EdgeAuth.constantTimeEquals("", ""));
    }

    @Test
    void bearerMatchesRequiresExactBearerHeader() {
        assertTrue(EdgeAuth.bearerMatches("token", "Bearer token"));
        assertFalse(EdgeAuth.bearerMatches("token", "Bearer other"));
        assertFalse(EdgeAuth.bearerMatches("token", "token"));
        assertFalse(EdgeAuth.bearerMatches("token", "bearer token"));
        assertFalse(EdgeAuth.bearerMatches("token", null));
        assertFalse(EdgeAuth.bearerMatches(null, "Bearer token"));
        assertFalse(EdgeAuth.bearerMatches("", "Bearer "));
        assertFalse(EdgeAuth.bearerMatches("", "Bearer "), "an empty expected token never matches");
    }

    @Test
    void bearerTokenExtractsOnlyNonEmptyBearerTokens() {
        assertEquals("token", EdgeAuth.bearerToken("Bearer token"));
        assertEquals("a b", EdgeAuth.bearerToken("Bearer a b"));
        assertNull(EdgeAuth.bearerToken("Bearer "));
        assertNull(EdgeAuth.bearerToken("Basic dXNlcjpwYXNz"));
        assertNull(EdgeAuth.bearerToken("token"));
        assertNull(EdgeAuth.bearerToken(null));
    }
}
