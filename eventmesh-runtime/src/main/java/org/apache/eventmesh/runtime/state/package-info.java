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
 * DeliveryStateStore, SessionStore, DeadLetterStore, TaskStore (issue #5301).
 *
 * <p>Depends on: common.internal, common.wire, runtime.meta, runtime.model (issue #5710). The
 * neutral value objects ({@code Delivery}, {@code AgentRecord}, {@code AgentBinding},
 * {@code SessionMeta}) live in {@code org.apache.eventmesh.runtime.model}, and the
 * control-plane key-value contract lives in {@code org.apache.eventmesh.runtime.meta}.</p>
 *
 * <p>Policy: Public interface consumed by delivery, controlplane, session, http. Store backends
 * live in state.internal (planned).</p>
 *
 * <p><b>Policy (issue #5297 acceptance):</b></p>
 * <ul>
 *   <li>Depends on: common.internal, common.wire, runtime.meta, runtime.model.</li>
 *   <li>Public interface consumed by delivery. Store backends live in
 *   {@code state.internal} (planned when a third backend is needed).</li>
 * </ul>
 *
 * <p>Marked {@link org.apache.eventmesh.common.Internal @Internal} as a
 * whole package; public types must carry {@link org.apache.eventmesh.common.Public @Public}.
 */
@org.apache.eventmesh.common.Internal
package org.apache.eventmesh.runtime.state;
