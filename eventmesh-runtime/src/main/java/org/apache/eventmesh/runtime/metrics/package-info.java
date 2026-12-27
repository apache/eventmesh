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
 * Runtime metrics and load metering (Micrometer + Prometheus).
 *
 * <p>Depends on: common.metrics only -- no other {@code org.apache.eventmesh.runtime} package.
 * Neutral like {@code meta}/model/contract (issue #5710): {@code LoadMeter} lives here so
 * cluster, ingress, http and boot can share it without depending on ingress.</p>
 *
 * <p>Policy: Pure observability -- no other runtime sub-package should depend on it other than via MetricsConstants.
 *
 * <p>Marked {@link org.apache.eventmesh.common.Internal @Internal} as a
 * whole package; public types must carry {@link org.apache.eventmesh.common.Public @Public}.
 */
@org.apache.eventmesh.common.Internal
package org.apache.eventmesh.runtime.metrics;
