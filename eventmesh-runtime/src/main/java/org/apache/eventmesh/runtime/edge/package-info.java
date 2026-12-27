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

/**
 * The unified ingress/egress contract shared by the runtime's transport adapters (issue #5711).
 *
 * <p>HTTP, SSE, WebSocket and the legacy gRPC bridge used to carry their own error mapping,
 * credential comparison, trace extraction and ACK handling. This package holds the single
 * implementation of those seams: {@link org.apache.eventmesh.runtime.edge.ErrorCode} and
 * {@link org.apache.eventmesh.runtime.edge.EdgeErrors} (HTTP status, wire code and gRPC status),
 * {@link org.apache.eventmesh.runtime.edge.EdgeAuth} (constant-time bearer checks),
 * {@link org.apache.eventmesh.runtime.edge.EdgeTraceContext} (W3C trace propagation) and
 * {@link org.apache.eventmesh.runtime.edge.AckStateMachine} (delivery ACK outcomes).</p>
 *
 * <p>Depends on: runtime.ingress, runtime.delivery, runtime.meta, runtime.ratelimit and
 * runtime.security — a leaf the transports depend on, never the reverse, so it introduces no
 * package cycle ({@code ruleRuntimePackagesAcyclic}).</p>
 *
 * <p>Marked {@link org.apache.eventmesh.common.Internal @Internal} as a
 * whole package; public types must carry {@link org.apache.eventmesh.common.Public @Public}.
 */
@org.apache.eventmesh.common.Internal
package org.apache.eventmesh.runtime.edge;
