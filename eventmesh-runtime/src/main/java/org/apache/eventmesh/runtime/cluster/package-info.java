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
 * Cluster membership / heartbeat / partition ownership (issue #5288).
 *
 * <p>Depends on: common.protocol, common.wire, runtime.contract, runtime.meta, runtime.metrics,
 * runtime.model, runtime.offset, runtime.ratelimit, runtime.subscription. The meta store
 * contract lives in {@code runtime.meta}, the rate-limit snapshot sink in
 * {@code runtime.ratelimit} and the shared egress contracts in {@code runtime.contract}
 * (issue #5710) -- this package no longer depends on ingress or delivery.</p>
 *
 * <p>Policy: Public API consumed by runtime.push/ratelimit; internal coordination lives in
 * cluster.internal subpackages (none yet -- to be added when cluster grows).
 *
 * <p>Marked {@link org.apache.eventmesh.common.Internal @Internal} as a
 * whole package; public types must carry {@link org.apache.eventmesh.common.Public @Public}.
 */
@org.apache.eventmesh.common.Internal
package org.apache.eventmesh.runtime.cluster;
