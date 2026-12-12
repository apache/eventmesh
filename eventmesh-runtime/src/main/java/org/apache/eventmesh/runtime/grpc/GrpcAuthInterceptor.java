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

package org.apache.eventmesh.runtime.grpc;

import io.grpc.Metadata;
import io.grpc.ServerCall;
import io.grpc.ServerCallHandler;
import io.grpc.ServerInterceptor;
import io.grpc.Status;

/**
 * Issue #5484 item 1: the legacy SDK gRPC bridge previously bound {@code ServerBuilder.forPort}
 * with no interceptor, so every method (publish, subscribe, unsubscribe, heartbeat, stream) was
 * callable unauthenticated. This interceptor requires {@code Authorization: Bearer <token>} on
 * every call, constant-time-compared against the configured token (same pattern as the admin
 * token guard #5364 and the A2A gateway #5405).
 *
 * <p>Rejections surface as {@link Status#UNAUTHENTICATED} (the SDK shows a failed future with
 * that status); the legacy code contract has no error envelope for "the call never reached the
 * service impl", so gRPC status codes are the only correct channel here. For reference, the
 * legacy ACL violation code is {@code StatusCode#EVENTMESH_ACL_ERR} ("20").</p>
 */
public class GrpcAuthInterceptor implements ServerInterceptor {

    /** Bearer token presented via {@code Authorization: Bearer <token>} metadata. */
    static final Metadata.Key<String> AUTHORIZATION =
        Metadata.Key.of("Authorization", Metadata.ASCII_STRING_MARSHALLER);

    private final String token;

    public GrpcAuthInterceptor(String token) {
        this.token = token;
    }

    @Override
    public <ReqT, RespT> ServerCall.Listener<ReqT> interceptCall(
        ServerCall<ReqT, RespT> call, Metadata headers, ServerCallHandler<ReqT, RespT> next) {
        String presented = bearer(headers);
        if (presented == null
            || !java.security.MessageDigest.isEqual(
                presented.getBytes(java.nio.charset.StandardCharsets.UTF_8),
                token.getBytes(java.nio.charset.StandardCharsets.UTF_8))) {
            call.close(Status.UNAUTHENTICATED
                    .withDescription("legacy gRPC bridge requires Authorization: Bearer <eventmesh.grpc.token>"),
                new Metadata());
            return new ServerCall.Listener<ReqT>() {
            };
        }
        return next.startCall(call, headers);
    }

    /** {@code "Bearer x"} -> {@code "x"}; anything else -> null (missing/malformed). */
    private static String bearer(Metadata headers) {
        String header = headers.get(AUTHORIZATION);
        if (header == null || !header.startsWith("Bearer ")) {
            return null;
        }
        String presented = header.substring("Bearer ".length());
        return presented.isEmpty() ? null : presented;
    }
}
