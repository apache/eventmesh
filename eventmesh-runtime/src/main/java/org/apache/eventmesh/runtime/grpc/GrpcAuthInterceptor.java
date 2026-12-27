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

import org.apache.eventmesh.runtime.edge.EdgeAuth;
import org.apache.eventmesh.runtime.edge.ErrorCode;
import org.apache.eventmesh.runtime.metrics.UniMetrics;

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
    private final UniMetrics metrics;

    public GrpcAuthInterceptor(String token) {
        this(token, null);
    }

    /**
     * @param metrics optional edge metrics recorder; when present, every rejected call is counted
     *                in {@code eventmesh_edge_auth_rejected_count} (#5711)
     */
    public GrpcAuthInterceptor(String token, UniMetrics metrics) {
        this.token = token;
        this.metrics = metrics;
    }

    @Override
    public <ReqT, RespT> ServerCall.Listener<ReqT> interceptCall(
        ServerCall<ReqT, RespT> call, Metadata headers, ServerCallHandler<ReqT, RespT> next) {
        // #5711: the same edge bearer extraction/comparison the HTTP edge uses.
        String presented = EdgeAuth.bearerToken(headers.get(AUTHORIZATION));
        if (!EdgeAuth.constantTimeEquals(token, presented)) {
            if (metrics != null) {
                metrics.incEdgeAuthRejected();
            }
            call.close(ErrorCode.UNAUTHORIZED.grpcStatus(
                    "legacy gRPC bridge requires Authorization: Bearer <eventmesh.grpc.token>"),
                new Metadata());
            return new ServerCall.Listener<ReqT>() {
            };
        }
        return next.startCall(call, headers);
    }
}
