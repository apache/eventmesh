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

/**
 * Consistency levels for control-plane operations (issue #5708, Phase 1 roadmap §9.3).
 *
 * <p>Each level is a contract for how an operation behaves under concurrent updates and backend
 * failures. Every operation on a {@link ControlPlaneStore} facade declares exactly one level via
 * {@link Consistency}, so callers can reason about correctness without reading the backend
 * implementation, and the control-plane contract tests can verify the same semantics on every
 * backend ({@code InMemoryMetaStore}, {@code NacosMetaStore}, …).</p>
 */
public enum ConsistencyLevel {

    /**
     * Atomic compare-and-set: the write succeeds only when the current stored value equals the
     * expected value (or the key is absent when the expected value is {@code null}). On conflict
     * the operation fails and the caller must re-read and decide whether to retry, fence itself,
     * or give up. Used for partition ownership, task-status transitions and generation counters
     * so a stale writer can never blind-overwrite a newer one.
     *
     * <p>Contract: of two concurrent CAS writes to the same key, exactly one succeeds; the loser
     * observes failure and finds the winner's value on re-read. A backend that cannot perform an
     * atomic CAS must fail the operation, never fall back to last-writer-wins.</p>
     */
    STRONG_CAS,

    /**
     * Linearizable point read: a successful read of one key observes every write that completed
     * before the read started, across all instances of the backend. Used for fences and
     * correctness-critical lookups (a partition's current owner, a task record, a checkpoint).
     *
     * <p>Contract: a value returned is confirmed state — {@code null} means the store confirmed
     * absence. When the backing store cannot answer, the read throws
     * {@link org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException}; it never
     * reports an outage as "absent".</p>
     */
    LINEARIZABLE_READ,

    /**
     * Eventual enumeration: a backend-backed prefix scan. Each returned entry is store-confirmed,
     * and the scan converges after writes stop, but it is not a single atomic snapshot: concurrent
     * writes may appear partially or fall between search pages. Used for {@code list*} and live
     * lease filtering.
     *
     * <p>Contract: errors are reported, never translated into an empty result; callers must not
     * derive fencing decisions from the completeness of a scan.</p>
     */
    EVENTUAL_READ,

    /**
     * Eventual watch: change notifications for a key are delivered after commit, but may be
     * delayed, coalesced, or dropped during a backend outage. Used for cache maintenance where
     * the watch is a hint and the authoritative state is rebuilt with an authoritative read or
     * enumeration after reconnection.
     *
     * <p>Contract: no ordering guarantee between concurrent writes and no guarantee that every
     * individual notification survives an outage. A live watcher with a healthy backend observes
     * a subsequent committed write eventually.</p>
     */
    EVENTUAL_WATCH,

    /**
     * Best-effort cache: the operation is served from a local, watch-maintained snapshot that may
     * lag the store indefinitely if no notification arrives. Used for high-frequency lookups
     * (dynamic configuration, routing targets, agent cards) where staleness is acceptable.
     *
     * <p>Contract: the result may be stale, and a backend outage does not fail the call. The
     * result must never be used for fencing, lease, or ownership decisions.</p>
     */
    BEST_EFFORT_CACHE,

    /**
     * Unconditional (last-writer-wins) write: the backend acknowledges the write; concurrent
     * writers are ordered by the backend and there is no fencing. The freshness observed by a
     * later read is exactly the backend's own read consistency — immediate for
     * {@code InMemoryMetaStore}, subject to the backend's propagation path for Nacos. Used for
     * owner-scoped heartbeats and idempotent re-writes where a lost race is harmless.
     *
     * <p>Contract: after the call returns successfully, the write is durable in the store; a
     * failed write throws (it is never silently swallowed). Callers that must prevent a stale
     * writer from winning use a {@link #STRONG_CAS} operation instead.</p>
     */
    LAST_WRITER_WINS
}
