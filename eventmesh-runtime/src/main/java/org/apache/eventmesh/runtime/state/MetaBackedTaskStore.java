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

package org.apache.eventmesh.runtime.state;

import org.apache.eventmesh.runtime.cluster.MetaStore;
import org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException;

import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Base64;
import java.util.List;
import java.util.Map;
import java.util.UUID;
import java.util.concurrent.ThreadLocalRandom;
import java.util.function.LongSupplier;

import lombok.extern.slf4j.Slf4j;

/**
 * Production {@link TaskStore} backed by a cluster-shared {@link MetaStore}
 * (issue #5301 Sub-PR C, cluster-shared tier, reintroduces the A2A task model lost in #5274).
 *
 * <p>One record per {@code taskId} at key {@code /em/tasks/<taskId>}. The value is a
 * self-describing envelope:</p>
 * <pre>
 *   "v1|" + base64( taskId|agentId|clientId|status|epoch|createdMs|updatedMs|base64(input)|base64(output) )
 * </pre>
 *
 * <p>Each variable-width field is base64-encoded before joining so opaque caller input (JSON
 * payloads that may contain {@code '|'} or newlines) cannot corrupt the wire format. The
 * {@code taskEpoch} is an opaque incarnation identifier set at creation; status updates use
 * {@link MetaStore#tryAcquire} as a CAS to reject stale writers (issue #5291 idempotency-style
 * — an instance that restarted with a fresh boot epoch cannot accidentally overwrite a still-live
 * task's status from the previous instance).</p>
 *
 * <p>Note on cluster-shared semantics: every Runtime instance sees every task via
 * {@link MetaStore#getWithPrefix}. {@link #listByAgent} is local-filtered (a read fan-out); it
 * does not require a per-agent index because the A2A task volume is small relative to
 * subscriptions. If a follow-up needs an index, it can be added under {@code /em/idx/agent/}.</p>
 */
@Slf4j
public class MetaBackedTaskStore implements TaskStore {

    /** Meta key prefix for A2A tasks. Cluster-shared, namespace-stable. */
    public static final String PREFIX = "/em/tasks/";

    /** Wire-format version. Bump on any breaking change to the inner field set. */
    public static final String WIRE_VERSION = "v1";

    private final MetaStore meta;
    private final String owner = UUID.randomUUID().toString();
    private final long leaseMs;
    /** Time source for createdAtMs/updatedAtMs and the expiry cutoff. Injectable so expiry
     *  tests can advance time deterministically instead of sleeping against the wall clock. */
    private final LongSupplier clock;

    public MetaBackedTaskStore(MetaStore meta) {
        this(meta, System::currentTimeMillis);
    }

    /**
     * @param clock time source; tests inject a controllable one to avoid real sleeps
     */
    public MetaBackedTaskStore(MetaStore meta, LongSupplier clock) {
        this(meta, clock, 0);
    }

    public MetaBackedTaskStore(MetaStore meta, LongSupplier clock, long leaseMs) {
        if (leaseMs < 0) {
            throw new IllegalArgumentException("leaseMs cannot be negative");
        }
        this.meta = meta;
        this.clock = clock;
        this.leaseMs = leaseMs;
    }

    public long leaseDurationMs() {
        return leaseMs;
    }

    public record Lease(String owner, long expiresAt, long deadline, TaskRecord task) {
        private String serialize(TaskRecord record) {
            return "lease1|" + owner + "|" + expiresAt + "|" + deadline + "|" + encode(record);
        }
    }

    private static Lease lease(String value) {
        if (value == null || !value.startsWith("lease1|")) {
            return null;
        }
        String[] fields = value.split("[|]", 5);
        if (fields.length != 5 || !fields[4].startsWith(WIRE_VERSION + "|")) {
            throw new IllegalStateException("Malformed leased task");
        }
        return new Lease(fields[1], Long.parseLong(fields[2]), Long.parseLong(fields[3]), decode(fields[4]));
    }

    public List<Lease> refreshLeases() {
        List<Lease> held = new ArrayList<>();
        if (leaseMs == 0) {
            return held;
        }
        for (var entry : meta.getWithPrefix(PREFIX).entrySet()) {
            Lease current = lease(entry.getValue());
            if (current == null || current.task.status.isTerminal()) {
                continue;
            }
            long now = clock.getAsLong();
            if (!owner.equals(current.owner) && current.expiresAt > now) {
                continue;
            }
            Lease next = new Lease(owner, now + leaseMs, current.deadline, current.task);
            if (meta.tryAcquire(entry.getKey(), entry.getValue(), next.serialize(next.task))) {
                held.add(next);
            }
        }
        return held;
    }

    private static String key(String taskId) {
        return PREFIX + taskId;
    }

    private static String b64(String s) {
        if (s == null) {
            return "";
        }
        return Base64.getEncoder().encodeToString(s.getBytes(StandardCharsets.UTF_8));
    }

    private static String b64Decode(String s) {
        if (s == null || s.isEmpty()) {
            return null;
        }
        return new String(Base64.getDecoder().decode(s), StandardCharsets.UTF_8);
    }

    private static String encode(TaskRecord r) {
        // The inner field set is joined by '|' and base64'd as a single blob; the outer envelope
        // is "v1|<base64>" so the version byte and the payload can be sliced unambiguously.
        StringBuilder inner = new StringBuilder(256);
        inner.append(b64(r.taskId)).append('|')
             .append(b64(r.agentId)).append('|')
             .append(b64(r.clientId)).append('|')
             .append(r.status.name()).append('|')
             .append(r.taskEpoch).append('|')
             .append(r.createdAtMs).append('|')
             .append(r.updatedAtMs).append('|')
             .append(b64(r.input)).append('|')
             .append(b64(r.output))
             .append('|').append(b64(r.contextId));
        String payload = Base64.getEncoder().encodeToString(
            inner.toString().getBytes(StandardCharsets.UTF_8));
        return WIRE_VERSION + "|" + payload;
    }

    private static TaskRecord decode(String value) {
        if (value == null) {
            return null;
        }
        Lease leased = lease(value);
        if (leased != null) {
            return leased.task;
        }
        int sep = value.indexOf('|');
        if (sep <= 0) {
            throw new IllegalStateException("malformed task wire value (no version): " + value);
        }
        String version = value.substring(0, sep);
        if (!WIRE_VERSION.equals(version)) {
            throw new IllegalStateException("unsupported task wire version: " + version);
        }
        String payload = new String(Base64.getDecoder().decode(value.substring(sep + 1)),
            StandardCharsets.UTF_8);
        List<String> parts = List.of(payload.split("[|]", 11));
        if (parts.size() != 9 && parts.size() != 10) {
            throw new IllegalStateException("Malformed v1 task record: expected 9 or 10 fields");
        }
        String taskId  = b64Decode(parts.get(0));
        String agentId = b64Decode(parts.get(1));
        String clientId = b64Decode(parts.get(2));
        Status status  = Status.valueOf(parts.get(3));
        long epoch     = Long.parseLong(parts.get(4));
        long created   = Long.parseLong(parts.get(5));
        long updated   = Long.parseLong(parts.get(6));
        String input   = b64Decode(parts.get(7));
        String output  = b64Decode(parts.get(8));
        String contextId = parts.size() == 10 ? b64Decode(parts.get(9)) : null;
        return new TaskRecord(taskId, agentId, clientId, status, created, updated, input, output, epoch, contextId);
    }

    @Override
    public TaskRecord createTask(String taskId, String agentId, String clientId, String input) {
        return createTask(taskId, agentId, clientId, input, null);
    }

    @Override
    public TaskRecord createTask(String taskId, String agentId, String clientId, String input,
                                 String contextId) {
        return createTask(taskId, agentId, clientId, input, contextId, 120_000L);
    }

    public TaskRecord createTask(String taskId, String agentId, String clientId, String input,
                                 String contextId, long timeoutMs) {
        if (taskId == null) {
            return null;
        }
        long now = clock.getAsLong();
        long epoch = ThreadLocalRandom.current().nextLong(1L, Long.MAX_VALUE);
        TaskRecord rec = new TaskRecord(taskId, agentId, clientId, Status.PENDING,
            now, now, input, null, epoch, contextId);
        String value = leaseMs == 0 ? encode(rec) : new Lease(owner, now + leaseMs, now + timeoutMs, rec).serialize(rec);
        MetaStore.CreateResult result = meta.createIfAbsent(key(taskId), value);
        if (result == MetaStore.CreateResult.FAILED) {
            // FAILED means the store could not confirm the create (outage / rejected write):
            // report it as unavailable, uniform with every other MetaStore read/write.
            throw new MetaStoreUnavailableException("Unable to persist task " + taskId);
        }
        if (result == MetaStore.CreateResult.EXISTS) {
            return null;
        }
        return rec;
    }

    @Override
    public TaskRecord getTask(String taskId) {
        if (taskId == null) {
            return null;
        }
        return decode(meta.get(key(taskId)));
    }

    @Override
    public boolean updateStatus(String taskId, long expectedTaskEpoch, Status newStatus, String output) {
        return updateStatusInternal(taskId, expectedTaskEpoch, null, newStatus, output);
    }

    /**
     * Update a task's status only if it is still at the exact generation observed by the caller.
     *
     * <p>The generation is the task's previous {@code updatedAtMs}. Checking it in the same
     * read-and-CAS path as the incarnation prevents a stale writer from overwriting a status that
     * moved between the writer's read and its update, even when both writes happen in the same
     * millisecond.</p>
     *
     * @param taskId           the task id
     * @param expectedTaskEpoch the task incarnation observed by the caller
     * @param expectedGeneration the task update generation observed by the caller
     * @param newStatus        the next status
     * @param output           the task output
     * @return true when the task was at the expected incarnation and generation and was updated
     */
    public boolean updateStatus(String taskId, long expectedTaskEpoch, long expectedGeneration, Status newStatus,
        String output) {
        return updateStatusInternal(taskId, expectedTaskEpoch, expectedGeneration, newStatus, output);
    }

    private boolean updateStatusInternal(String taskId, long expectedTaskEpoch, Long expectedGeneration,
        Status newStatus, String output) {
        if (taskId == null || newStatus == null) {
            return false;
        }
        String currentEncoded = meta.get(key(taskId));
        Lease current = lease(currentEncoded);
        long now = clock.getAsLong();
        if (current != null && (current.expiresAt <= now || !owner.equals(current.owner))) {
            return false;
        }
        TaskRecord cur = current == null ? decode(currentEncoded) : current.task;
        if (cur == null || cur.taskEpoch != expectedTaskEpoch
            || expectedGeneration != null && cur.updatedAtMs != expectedGeneration
            || !TaskStore.isValidTransition(cur.status, newStatus)) {
            return false;
        }
        if (cur.updatedAtMs == Long.MAX_VALUE) {
            return false;
        }
        long nextUpdatedAt = Math.max(now, cur.updatedAtMs + 1L);
        TaskRecord next = new TaskRecord(cur.taskId, cur.agentId, cur.clientId, newStatus,
            cur.createdAtMs, nextUpdatedAt, cur.input, output, cur.taskEpoch, cur.contextId);
        return meta.tryAcquire(key(taskId), currentEncoded, current == null ? encode(next) : current.serialize(next));
    }

    @Override
    public List<TaskRecord> listByAgent(String agentId, Status statusFilter) {
        if (agentId == null) {
            return List.of();
        }
        Map<String, String> all = meta.getWithPrefix(PREFIX);
        List<TaskRecord> out = new ArrayList<>();
        for (String value : all.values()) {
            TaskRecord r = decode(value);
            if (r != null && agentId.equals(r.agentId)
                && (statusFilter == null || r.status == statusFilter)) {
                out.add(r);
            }
        }
        return out;
    }

    @Override
    public List<TaskRecord> listByClient(String clientId, Status statusFilter) {
        // #5483: the gateway lists tasks by submitter (record clientId = gatewayId), mirroring
        // listByAgent's local-filtered read fan-out.
        if (clientId == null) {
            return List.of();
        }
        Map<String, String> all = meta.getWithPrefix(PREFIX);
        List<TaskRecord> out = new ArrayList<>();
        for (String value : all.values()) {
            TaskRecord r = decode(value);
            if (r != null && clientId.equals(r.clientId)
                && (statusFilter == null || r.status == statusFilter)) {
                out.add(r);
            }
        }
        return out;
    }

    /**
     * All persisted tasks under {@link #PREFIX}, decoded (any agent, client or status). Used by
     * the control-plane facade's task enumeration (issue #5708).
     *
     * @return every stored task record
     */
    public List<TaskRecord> listAllTasks() {
        Map<String, String> all = meta.getWithPrefix(PREFIX);
        List<TaskRecord> out = new ArrayList<>();
        for (String value : all.values()) {
            TaskRecord r = decode(value);
            if (r != null) {
                out.add(r);
            }
        }
        return out;
    }

    @Override
    public List<String> expireStale(long olderThanMs) {
        return expire(olderThanMs, false);
    }

    @Override
    public List<String> expireTerminal(long olderThanMs) {
        return expire(olderThanMs, true);
    }

    private List<String> expire(long olderThanMs, boolean terminalOnly) {
        long deadline = clock.getAsLong() - olderThanMs;
        List<String> expired = new ArrayList<>();
        Map<String, String> all = meta.getWithPrefix(PREFIX);
        for (Map.Entry<String, String> e : all.entrySet()) {
            TaskRecord r = decode(e.getValue());
            if (r != null && r.updatedAtMs < deadline && (!terminalOnly || r.status.isTerminal())) {
                if (meta.deleteIfValue(e.getKey(), e.getValue())) {
                    expired.add(r.taskId);
                }
            }
        }
        return expired;
    }

    @Override
    public void flush() {
        // Meta is the source of truth; no buffered writes here.
    }

    @Override
    public void close() {
        // Do NOT close the underlying MetaStore.
    }
}
