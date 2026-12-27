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
 * Neutral control-plane key-value contract shared by the runtime packages (issue #5710).
 *
 * <p>Holds {@link org.apache.eventmesh.runtime.meta.MetaStore}, its listener and failure
 * exception, and the {@link org.apache.eventmesh.runtime.meta.MetaKeys} key-space constants.
 * The package depends on no other {@code org.apache.eventmesh.runtime} package, so every
 * higher layer (cluster, state, offset, session, a2a, controlplane, ...) can depend on it
 * without closing a package cycle.
 *
 * <p>Marked {@link org.apache.eventmesh.common.Internal @Internal} as a
 * whole package; public types must carry {@link org.apache.eventmesh.common.Public @Public}.
 */
@org.apache.eventmesh.common.Internal
package org.apache.eventmesh.runtime.meta;
