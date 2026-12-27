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

import org.apache.eventmesh.runtime.state.TaskStore.Status;
import org.apache.eventmesh.runtime.state.TaskStore.TaskRecord;

import java.util.List;

/**
 * Task ledger facade (issue #5708) over the {@code /em/tasks/<taskId>} key space, reusing the
 * {@code MetaBackedTaskStore} wire format and state machine.
 *
 * <p>Every task carries a {@link ControlPlaneEpoch}: {@code epoch} is the task's incarnation
 * ({@code taskEpoch}, set at creation and never reset) and {@code generation} is its last-update
 * timestamp. {@link #transition} accepts only the epoch the caller observed, so a stale writer
 * that read an older status cannot overwrite a newer one even though the store's own CAS only
 * fences on the raw record.</p>
 */
public interface TaskLedger {

    /**
     * A task record together with the version it was read at.
     *
     * @param task  the persisted task record
     * @param epoch {@code (taskEpoch, updatedAtMs)}
     */
    @SuppressWarnings("checkstyle:MethodName")
    record VersionedTask(TaskRecord task, ControlPlaneEpoch epoch) {
    }

    /**
     * Create a task in {@link Status#PENDING}.
     *
     * @return the created task, or {@code null} when a task with this id already exists
     * @throws org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException when the store
     *         cannot confirm the create
     */
    @Consistency(ConsistencyLevel.STRONG_CAS)
    VersionedTask create(String taskId, String agentId, String clientId, String input, String contextId);

    /**
     * @return the task at its current version, or {@code null} when absent
     */
    @Consistency(ConsistencyLevel.LINEARIZABLE_READ)
    VersionedTask task(String taskId);

    /**
     * @return every task of {@code agentId}, optionally filtered by {@code statusFilter}
     *         ({@code null} = any status)
     */
    @Consistency(ConsistencyLevel.EVENTUAL_READ)
    List<VersionedTask> tasksForAgent(String agentId, Status statusFilter);

    /**
     * @return every task created by {@code clientId}, optionally filtered by {@code statusFilter}
     *         ({@code null} = any status)
     */
    @Consistency(ConsistencyLevel.EVENTUAL_READ)
    List<VersionedTask> tasksForClient(String clientId, Status statusFilter);

    /**
     * Transition a task to {@code newStatus} only if it is still at {@code expected}.
     *
     * @return true on success; false when the task is absent, its version moved past
     *         {@code expected}, or the transition is invalid
     */
    @Consistency(ConsistencyLevel.STRONG_CAS)
    boolean transition(String taskId, ControlPlaneEpoch expected, Status newStatus, String output);
}
