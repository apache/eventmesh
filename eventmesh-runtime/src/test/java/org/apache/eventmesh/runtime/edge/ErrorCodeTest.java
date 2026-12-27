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
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertSame;

import org.junit.jupiter.api.Test;

import io.grpc.Status;

/**
 * Issue #5711: the transport-neutral error contract maps one failure class onto the HTTP status,
 * the stable wire code and the gRPC status.
 */
class ErrorCodeTest {

    @Test
    void everyCodeCarriesItsProjection() {
        assertProjection(ErrorCode.BAD_REQUEST, 400, "bad_request", Status.Code.INVALID_ARGUMENT);
        assertProjection(ErrorCode.UNAUTHORIZED, 401, "unauthorized", Status.Code.UNAUTHENTICATED);
        assertProjection(ErrorCode.FORBIDDEN, 403, "forbidden", Status.Code.PERMISSION_DENIED);
        assertProjection(ErrorCode.NOT_FOUND, 404, "not_found", Status.Code.NOT_FOUND);
        assertProjection(ErrorCode.METHOD_NOT_ALLOWED, 405, "method_not_allowed", Status.Code.UNIMPLEMENTED);
        assertProjection(ErrorCode.CONFLICT, 409, "conflict", Status.Code.ABORTED);
        assertProjection(ErrorCode.PAYLOAD_TOO_LARGE, 413, "payload_too_large", Status.Code.RESOURCE_EXHAUSTED);
        assertProjection(ErrorCode.RATE_LIMITED, 429, "rate_limited", Status.Code.RESOURCE_EXHAUSTED);
        assertProjection(ErrorCode.INTERNAL, 500, "internal", Status.Code.INTERNAL);
        assertProjection(ErrorCode.BAD_GATEWAY, 502, "bad_gateway", Status.Code.UNAVAILABLE);
        assertProjection(ErrorCode.UNAVAILABLE, 503, "unavailable", Status.Code.UNAVAILABLE);
        assertProjection(ErrorCode.DEADLINE_EXCEEDED, 504, "deadline_exceeded", Status.Code.DEADLINE_EXCEEDED);
    }

    private static void assertProjection(ErrorCode code, int httpStatus, String wireCode, Status.Code grpcCode) {
        assertEquals(httpStatus, code.httpStatus());
        assertEquals(wireCode, code.wireCode());
        assertEquals(grpcCode, code.grpcCode());
    }

    @Test
    void grpcStatusCarriesTheCodeAndDescription() {
        Status status = ErrorCode.UNAUTHORIZED.grpcStatus("missing bearer token");
        assertEquals(Status.Code.UNAUTHENTICATED, status.getCode());
        assertEquals("missing bearer token", status.getDescription());
        Status bare = ErrorCode.CONFLICT.grpcStatus(null);
        assertEquals(Status.Code.ABORTED, bare.getCode());
        assertNull(bare.getDescription());
    }

    @Test
    void fromHttpStatusRoundTripsKnownAndCollapsesUnknown() {
        for (ErrorCode code : ErrorCode.values()) {
            assertSame(code, ErrorCode.fromHttpStatus(code.httpStatus()));
        }
        assertSame(ErrorCode.INTERNAL, ErrorCode.fromHttpStatus(418));
        assertSame(ErrorCode.INTERNAL, ErrorCode.fromHttpStatus(0));
    }
}
