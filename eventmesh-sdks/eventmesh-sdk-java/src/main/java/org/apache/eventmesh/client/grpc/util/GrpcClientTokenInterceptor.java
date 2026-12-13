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

package org.apache.eventmesh.client.grpc.util;

import java.nio.charset.StandardCharsets;

import io.grpc.CallOptions;
import io.grpc.Channel;
import io.grpc.ClientCall;
import io.grpc.ClientInterceptor;
import io.grpc.ClientInterceptors;
import io.grpc.ForwardingClientCall;
import io.grpc.Metadata;
import io.grpc.MethodDescriptor;

/**
 * #5484: attaches {@code Authorization: Bearer <token>} to every gRPC call the SDK makes, so the
 * legacy bridge's server-side auth interceptor accepts it. Null/empty token = a pass-through
 * interceptor (dev servers without a token keep working).
 */
public final class GrpcClientTokenInterceptor implements ClientInterceptor {

    private static final Metadata.Key<String> AUTHORIZATION =
        Metadata.Key.of("Authorization", Metadata.ASCII_STRING_MARSHALLER);

    private final String token;

    public GrpcClientTokenInterceptor(String token) {
        this.token = token;
    }

    /** Wrap the channel with the token interceptor, or return it unchanged when token is empty. */
    public static io.grpc.Channel on(io.grpc.Channel channel, String token) {
        if (token == null || token.isEmpty()) {
            return channel;
        }
        return ClientInterceptors.intercept(channel, new GrpcClientTokenInterceptor(token));
    }

    @Override
    public <ReqT, RespT> ClientCall<ReqT, RespT> interceptCall(
        MethodDescriptor<ReqT, RespT> method, CallOptions callOptions, Channel next) {
        ClientCall<ReqT, RespT> call = next.newCall(method, callOptions);
        return new ForwardingClientCall.SimpleForwardingClientCall<ReqT, RespT>(call) {

            @Override
            public void start(Listener<RespT> responseListener, Metadata headers) {
                headers.put(AUTHORIZATION, "Bearer " + token);
                super.start(responseListener, headers);
            }
        };
    }

    static boolean tokenPresent(String token) {
        return token != null && !token.isEmpty()
            && StandardCharsets.UTF_8.newEncoder().canEncode(token);
    }
}
