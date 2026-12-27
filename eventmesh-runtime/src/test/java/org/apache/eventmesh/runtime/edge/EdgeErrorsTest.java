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
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.meta.MetaStoreUnavailableException;
import org.apache.eventmesh.runtime.ratelimit.RateLimitedException;
import org.apache.eventmesh.runtime.security.gate.QuotaExceededException;

import java.util.concurrent.CompletionException;

import org.junit.jupiter.api.Test;

/**
 * Issue #5711: one translation of handler failures onto the edge error contract. The messages
 * mirror the pre-split HTTP wrapper byte for byte.
 */
class EdgeErrorsTest {

    @Test
    void quotaExhaustionBecomesRateLimited() {
        EdgeErrors.Translation t = EdgeErrors.translate(new QuotaExceededException("tenant quota exhausted"));
        assertEquals(ErrorCode.RATE_LIMITED, t.code());
        assertEquals(429, t.httpStatus());
        assertEquals("tenant quota exhausted", t.message());
    }

    @Test
    void metaStoreOutageBecomesUnavailable() {
        EdgeErrors.Translation t =
            EdgeErrors.translate(new MetaStoreUnavailableException("meta down", new IllegalStateException("io")));
        assertEquals(ErrorCode.UNAVAILABLE, t.code());
        assertEquals(503, t.httpStatus());
        assertEquals("control-plane store unavailable: meta down", t.message());
    }

    @Test
    void badClientInputBecomesBadRequest() {
        EdgeErrors.Translation t = EdgeErrors.translate(new IllegalArgumentException("topic is required"));
        assertEquals(ErrorCode.BAD_REQUEST, t.code());
        assertEquals(400, t.httpStatus());
        assertEquals("bad request: topic is required", t.message());
    }

    @Test
    void anythingElseBecomesInternal() {
        RuntimeException boom = new IllegalStateException("kaboom");
        EdgeErrors.Translation t = EdgeErrors.translate(boom);
        assertEquals(ErrorCode.INTERNAL, t.code());
        assertEquals(500, t.httpStatus());
        assertEquals("internal error: " + boom, t.message());
    }

    @Test
    void rateLimitRecognisesWrappedCauses() {
        RateLimitedException direct = new RateLimitedException("orders");
        CompletionException wrapped = new CompletionException(new IllegalStateException(direct));
        assertTrue(EdgeErrors.isRateLimited(direct));
        assertTrue(EdgeErrors.isRateLimited(wrapped));
        assertFalse(EdgeErrors.isRateLimited(new IllegalStateException("other")));
        assertFalse(EdgeErrors.isRateLimited(null));
    }

    @Test
    void rateLimitedMessageCarriesTheCauseText() {
        CompletionException wrapped = new CompletionException(new RateLimitedException("orders"));
        assertEquals("rate limited: " + wrapped.getMessage(), EdgeErrors.rateLimitedMessage(wrapped));
    }
}
