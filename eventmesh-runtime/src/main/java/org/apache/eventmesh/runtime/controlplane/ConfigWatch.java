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

package org.apache.eventmesh.runtime.controlplane;

import java.util.function.Consumer;

/**
 * Dynamic configuration facade (issue #5708) for single-key configuration documents such as the
 * rate-limit rules at {@link #RATE_LIMIT_RULES} ({@code DynamicConfigWatcher}).
 *
 * <p>Configuration values are unversioned documents: {@link ConfigChange#epoch()} is
 * {@link ControlPlaneEpoch#ZERO}. A watch is {@link ConsistencyLevel#EVENTUAL_WATCH} — it may
 * fire late or not at all during a backend outage, so a consumer that needs the current value
 * takes a {@link ConsistencyLevel#LINEARIZABLE_READ} {@link #value} snapshot and treats the
 * watch as a hint. {@link #cachedValue} exposes the last observed value as
 * {@link ConsistencyLevel#BEST_EFFORT_CACHE}.</p>
 */
public interface ConfigWatch {

    /** Key of the per-topic rate-limit rule document consumed by {@code DynamicConfigWatcher}. */
    String RATE_LIMIT_RULES = "/em/ratelimit/rules";

    /**
     * One configuration change notification.
     *
     * @param key     the configuration key
     * @param value   the new value, or {@code null} when {@code deleted}
     * @param deleted whether the key was removed
     * @param epoch   the record version ({@link ControlPlaneEpoch#ZERO}: unversioned)
     */
    @SuppressWarnings("checkstyle:MethodName")
    record ConfigChange(String key, String value, boolean deleted, ControlPlaneEpoch epoch) {
    }

    /** A watch handle; closing it is idempotent. */
    interface Registration extends AutoCloseable {

        @Override
        void close();
    }

    /**
     * Watch one configuration key.
     *
     * @param key      the configuration key
     * @param listener notified on every change of {@code key}
     * @return the watch handle
     */
    @Consistency(ConsistencyLevel.EVENTUAL_WATCH)
    Registration watch(String key, Consumer<ConfigChange> listener);

    /**
     * @return the current document, or {@code null} when the key is absent
     */
    @Consistency(ConsistencyLevel.LINEARIZABLE_READ)
    String value(String key);

    /**
     * @return the last value observed by this facade's watch-maintained cache, or {@code null}
     *         when no value has been observed
     */
    @Consistency(ConsistencyLevel.BEST_EFFORT_CACHE)
    String cachedValue(String key);
}
