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

import org.apache.eventmesh.runtime.meta.MetaStoreUnavailableException;
import org.apache.eventmesh.runtime.ratelimit.RateLimitedException;
import org.apache.eventmesh.runtime.security.gate.QuotaExceededException;

/**
 * One translation of handler failures onto the edge error contract (issue #5711).
 *
 * <p>{@code UniHttpServer}'s top-level wrapper used to inline the mapping (quota → 429,
 * control-plane store down → 503, bad input → 400, anything else → 500). The mapping lives here
 * so every transport answers the same failure class with the same status and message prefix.</p>
 */
public final class EdgeErrors {

    private EdgeErrors() {
    }

    /** A translated failure: the contract code, the HTTP status and the client-facing message. */
    public record Translation(ErrorCode code, int httpStatus, String message) {
    }

    /**
     * Translate a handler failure. Mirrors the pre-split wrapper byte for byte: quota exhaustion
     * → 429 with its own message, control-plane store outage → 503, bad client input
     * ({@link IllegalArgumentException}) → 400, anything else → 500.
     */
    public static Translation translate(Throwable error) {
        if (error instanceof QuotaExceededException exhausted) {
            return new Translation(ErrorCode.RATE_LIMITED, 429, exhausted.getMessage());
        }
        if (error instanceof MetaStoreUnavailableException unavailable) {
            return new Translation(ErrorCode.UNAVAILABLE, 503,
                "control-plane store unavailable: " + unavailable.getMessage());
        }
        if (error instanceof IllegalArgumentException badInput) {
            return new Translation(ErrorCode.BAD_REQUEST, 400, "bad request: " + badInput.getMessage());
        }
        return new Translation(ErrorCode.INTERNAL, 500, "internal error: " + error);
    }

    /** True when {@code error} or any wrapped cause is a {@link RateLimitedException}. */
    public static boolean isRateLimited(Throwable error) {
        Throwable t = error;
        while (t != null) {
            if (t instanceof RateLimitedException) {
                return true;
            }
            t = t.getCause();
        }
        return false;
    }

    /** The 429 message for a publish future that was rejected by the topic rate limiter. */
    public static String rateLimitedMessage(Throwable error) {
        return "rate limited: " + error.getMessage();
    }
}
