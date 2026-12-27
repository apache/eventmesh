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

import io.grpc.Status;

/**
 * Transport-neutral error contract (issue #5711): one code per failure class, projected onto the
 * HTTP status the HTTP edge answers with, a stable wire code for JSON error envelopes, and the
 * gRPC status the legacy bridge reports.
 *
 * <p>Before the split every transport invented its own mapping — HTTP answered raw integers,
 * WebSocket answered a bare {@code {"error": "..."}} with its own status choice, and the gRPC
 * interceptor produced a {@link Status#UNAUTHENTICATED} string. With this enum a failure class
 * has exactly one code across HTTP / SSE / WS / gRPC.</p>
 */
public enum ErrorCode {

    BAD_REQUEST(400, "bad_request", Status.Code.INVALID_ARGUMENT),
    UNAUTHORIZED(401, "unauthorized", Status.Code.UNAUTHENTICATED),
    FORBIDDEN(403, "forbidden", Status.Code.PERMISSION_DENIED),
    NOT_FOUND(404, "not_found", Status.Code.NOT_FOUND),
    METHOD_NOT_ALLOWED(405, "method_not_allowed", Status.Code.UNIMPLEMENTED),
    CONFLICT(409, "conflict", Status.Code.ABORTED),
    PAYLOAD_TOO_LARGE(413, "payload_too_large", Status.Code.RESOURCE_EXHAUSTED),
    RATE_LIMITED(429, "rate_limited", Status.Code.RESOURCE_EXHAUSTED),
    INTERNAL(500, "internal", Status.Code.INTERNAL),
    BAD_GATEWAY(502, "bad_gateway", Status.Code.UNAVAILABLE),
    UNAVAILABLE(503, "unavailable", Status.Code.UNAVAILABLE),
    DEADLINE_EXCEEDED(504, "deadline_exceeded", Status.Code.DEADLINE_EXCEEDED);

    private final int httpStatus;
    private final String wireCode;
    private final Status.Code grpcCode;

    ErrorCode(int httpStatus, String wireCode, Status.Code grpcCode) {
        this.httpStatus = httpStatus;
        this.wireCode = wireCode;
        this.grpcCode = grpcCode;
    }

    /** The HTTP status this failure class is answered with. */
    public int httpStatus() {
        return httpStatus;
    }

    /** The stable wire code for JSON error envelopes. */
    public String wireCode() {
        return wireCode;
    }

    /** The gRPC status code the legacy bridge maps this failure class to. */
    public Status.Code grpcCode() {
        return grpcCode;
    }

    /** A gRPC {@link Status} carrying this code and {@code description}. */
    public Status grpcStatus(String description) {
        Status status = Status.fromCode(grpcCode);
        return description == null ? status : status.withDescription(description);
    }

    /**
     * The code an HTTP status represents. Unknown statuses collapse to {@link #INTERNAL} so a
     * caller never has to handle a null code.
     */
    public static ErrorCode fromHttpStatus(int httpStatus) {
        for (ErrorCode code : values()) {
            if (code.httpStatus == httpStatus) {
                return code;
            }
        }
        return INTERNAL;
    }
}
