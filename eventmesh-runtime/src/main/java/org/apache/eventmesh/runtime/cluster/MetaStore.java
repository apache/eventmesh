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

package org.apache.eventmesh.runtime.cluster;

import java.util.Map;

/**
 * The control-plane store (§13.2 / §15.5) — the single source of truth for the uni runtime.
 *
 * <p>Replaces the legacy Registry: it holds instance heartbeats, partition-assignment tables,
 * cluster-wide subscription views, clientId→instance routing, offset remote replicas, and dynamic
 * rules. The production implementation adapts {@code eventmesh-meta} (MetaService, nacos/etcd/…);
 * tests use {@link InMemoryMetaStore}. Callers must not assume values survive a Meta outage — the
 * runtime degrades to self-allocated state (§13.2.9).</p>
 *
 * <p><b>Read contract (issue #5707):</b> a read never reports an unreachable store as "absent".
 * {@link #get(String)} returns {@code null} only when the store confirms the key does not exist;
 * {@link #getWithPrefix(String)} returns only the entries the store confirmed. When the backing
 * store cannot answer, both throw {@link MetaStoreUnavailableException}, uniformly for every key
 * space and every implementation.</p>
 */
public interface MetaStore {

    /**
     * Watch a key prefix; the listener fires on every {@code put} or {@code delete} under it.
     */
    void watch(String prefix, MetaListener listener);

    /** An idempotent cancellation handle for one watch, independent of the shared store. */
    interface Registration extends AutoCloseable {
        @Override
        void close();
    }

    default Registration subscribe(String prefix, MetaListener listener) {
        var target = new java.util.concurrent.atomic.AtomicReference<>(listener);
        MetaListener forwarding = (key, value, deleted) -> {
            MetaListener current = target.get();
            if (current != null) {
                current.onChange(key, value, deleted);
            }
        };
        watch(prefix, forwarding);
        return () -> {
            if (target.getAndSet(null) != null) {
                unwatch(prefix, forwarding);
            }
        };
    }

    default void unwatch(String prefix, MetaListener listener) {
    }

    void put(String key, String value);

    /**
     * @return true if the key was absent and is now set (atomic compare-and-set)
     */
    boolean putIfAbsent(String key, String value);

    enum CreateResult {
        CREATED, EXISTS, FAILED
    }

    default CreateResult createIfAbsent(String key, String value) {
        return putIfAbsent(key, value) ? CreateResult.CREATED : CreateResult.EXISTS;
    }

    /**
     * @return the value, or {@code null} only when the store confirms the key does not exist
     * @throws MetaStoreUnavailableException when the backing store cannot answer
     */
    String get(String key);

    /**
     * All key→value entries whose key starts with {@code prefix}.
     *
     * @return the entries the store confirmed; never an empty map to mean "unavailable"
     * @throws MetaStoreUnavailableException when the backing store cannot answer
     */
    Map<String, String> getWithPrefix(String prefix);

    /**
     * @return true if the key existed and was removed
     */
    boolean delete(String key);

    default boolean deleteIfValue(String key, String expectedValue) {
        return false;
    }

    /**
     * Atomic compare-and-set on a single key (§13.2.8④ fencing). Succeeds only when the current
     * value equals {@code expectedOldValue} (or {@code expectedOldValue} is null and the key is
     * absent); on success the key is set to {@code newValue} and {@code true} is returned.
     *
     * <p>On a false return the caller must re-read with {@link #get(String)} and decide whether
     * to retry, fence itself, or give up. The Nacos ConfigService implementation uses
     * {@code publishConfigCas(..., casMd5)}; the in-memory implementation uses
     * {@code AtomicReference.compareAndSet}.</p>
     *
     * @param key              target key
     * @param expectedOldValue the value we expect to find (null = key absent)
     * @param newValue         the value to install if the expectation holds
     * @return true on success, false on expectation mismatch or backend failure
     * @throws MetaStoreUnavailableException when the backing store cannot answer (the Nacos
     *         implementation throws for assignment keys; other keys report a failed CAS as false)
     */
    boolean tryAcquire(String key, String expectedOldValue, String newValue);
}
