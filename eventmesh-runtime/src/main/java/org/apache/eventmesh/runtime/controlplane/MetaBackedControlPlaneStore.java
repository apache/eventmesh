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

import org.apache.eventmesh.runtime.cluster.ClusterMembership;
import org.apache.eventmesh.runtime.cluster.ClusterSub;
import org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore;
import org.apache.eventmesh.runtime.cluster.ClusterSubscriptionStore.SubscriptionKey;
import org.apache.eventmesh.runtime.cluster.MetaListener;
import org.apache.eventmesh.runtime.cluster.MetaStore;
import org.apache.eventmesh.runtime.cluster.MetaStoreUnavailableException;
import org.apache.eventmesh.runtime.controlplane.MembershipLeaseStore.MembershipLease;
import org.apache.eventmesh.runtime.offset.MetaBackedConnectorOffsetBackend;
import org.apache.eventmesh.runtime.session.AgentRecord;
import org.apache.eventmesh.runtime.session.SessionRegistry;
import org.apache.eventmesh.runtime.state.MetaBackedDeadLetterStore;
import org.apache.eventmesh.runtime.state.MetaBackedTaskStore;
import org.apache.eventmesh.runtime.state.TaskStore.Status;
import org.apache.eventmesh.runtime.state.TaskStore.TaskRecord;
import org.apache.eventmesh.runtime.subscription.DistributionMode;

import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Set;
import java.util.TreeMap;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Consumer;
import java.util.function.LongSupplier;

import com.fasterxml.jackson.annotation.JsonInclude;
import com.fasterxml.jackson.databind.ObjectMapper;

import lombok.extern.slf4j.Slf4j;

/**
 * {@link MetaStore}-backed {@link ControlPlaneStore} implementation (issue #5708).
 *
 * <p>All operations map onto the runtime's existing control-plane wire formats, so the facade and
 * legacy stores see the same state. The same contract suite runs this implementation over
 * {@code InMemoryMetaStore} and {@code NacosMetaStore}.</p>
 */
@Slf4j
public class MetaBackedControlPlaneStore implements ControlPlaneStore {

    private static final String ASSIGNMENT_PREFIX = "/em/assignments/";
    private static final String RELEASED = "RELEASED";

    private final MetaStore meta;
    private final MetaBackedTaskStore tasks;
    private final ObjectMapper json = new ObjectMapper().setSerializationInclusion(JsonInclude.Include.NON_NULL);
    private final ConcurrentHashMap<String, String> configCache = new ConcurrentHashMap<>();
    private final Set<MetaStore.Registration> configWatches = ConcurrentHashMap.newKeySet();

    public MetaBackedControlPlaneStore(MetaStore meta) {
        this(meta, System::currentTimeMillis);
    }

    public MetaBackedControlPlaneStore(MetaStore meta, LongSupplier clock) {
        this.meta = Objects.requireNonNull(meta, "meta");
        this.tasks = new MetaBackedTaskStore(meta, Objects.requireNonNull(clock, "clock"));
    }

    @Override
    public MembershipLeaseStore membership() {
        return new MembershipLeaseStoreImpl();
    }

    @Override
    public AssignmentStore assignments() {
        return new AssignmentStoreImpl();
    }

    @Override
    public SubscriptionRegistry subscriptions() {
        return new SubscriptionRegistryImpl();
    }

    @Override
    public TaskLedger tasks() {
        return new TaskLedgerImpl();
    }

    @Override
    public CheckpointStore checkpoints() {
        return new CheckpointStoreImpl();
    }

    @Override
    public DeadLetterLedger deadLetters() {
        return new DeadLetterLedgerImpl();
    }

    @Override
    public AgentRegistry agents() {
        return new AgentRegistryImpl();
    }

    @Override
    public ConfigWatch config() {
        return new ConfigWatchImpl();
    }

    @Override
    public void close() {
        for (MetaStore.Registration registration : List.copyOf(configWatches)) {
            registration.close();
        }
        configWatches.clear();
        configCache.clear();
    }

    private final class MembershipLeaseStoreImpl implements MembershipLeaseStore {

        @Override
        public MembershipLease renew(String instanceId, String address, long heartbeatAtMs) {
            Objects.requireNonNull(instanceId, "instanceId");
            Objects.requireNonNull(address, "address");
            ControlPlaneEpoch epoch = ControlPlaneEpoch.of(heartbeatAtMs);
            meta.put(ClusterMembership.INSTANCE_PREFIX + instanceId, heartbeatAtMs + "|" + address);
            return new MembershipLease(instanceId, address, heartbeatAtMs, epoch);
        }

        @Override
        public MembershipLease lease(String instanceId) {
            if (instanceId == null) {
                return null;
            }
            String raw = meta.get(ClusterMembership.INSTANCE_PREFIX + instanceId);
            if (raw == null) {
                return null;
            }
            MembershipLease lease = parseMembership(instanceId, raw);
            if (lease == null) {
                throw new IllegalStateException("Malformed membership record for " + instanceId);
            }
            return lease;
        }

        @Override
        public List<MembershipLease> leases() {
            List<MembershipLease> out = new ArrayList<>();
            for (Map.Entry<String, String> entry : meta.getWithPrefix(ClusterMembership.INSTANCE_PREFIX).entrySet()) {
                String instanceId = entry.getKey().substring(ClusterMembership.INSTANCE_PREFIX.length());
                MembershipLease lease = parseMembership(instanceId, entry.getValue());
                if (lease != null) {
                    out.add(lease);
                }
            }
            out.sort(Comparator.comparing(MembershipLease::instanceId));
            return out;
        }

        @Override
        public boolean leave(String instanceId) {
            if (instanceId == null) {
                return false;
            }
            return meta.delete(ClusterMembership.INSTANCE_PREFIX + instanceId);
        }
    }

    private static MembershipLease parseMembership(String instanceId, String raw) {
        if (raw == null) {
            return null;
        }
        int sep = raw.indexOf('|');
        String timestamp = sep < 0 ? raw : raw.substring(0, sep);
        long heartbeatAtMs;
        try {
            heartbeatAtMs = Long.parseLong(timestamp);
        } catch (NumberFormatException malformed) {
            return null;
        }
        if (heartbeatAtMs < 0L) {
            return null;
        }
        String address = ClusterMembership.addressFromHeartbeat(raw);
        return new MembershipLease(instanceId, address == null ? "" : address, heartbeatAtMs,
            ControlPlaneEpoch.of(heartbeatAtMs));
    }

    private final class AssignmentStoreImpl implements AssignmentStore {

        @Override
        public PartitionAssignment assignment(String topic, int partition) {
            Objects.requireNonNull(topic, "topic");
            requirePartition(partition);
            return parseAssignment(topic, partition, meta.get(assignmentKey(topic, partition)));
        }

        @Override
        public List<PartitionAssignment> assignments(String topic) {
            Objects.requireNonNull(topic, "topic");
            String exactPrefix = ASSIGNMENT_PREFIX + topic + "#";
            List<PartitionAssignment> out = new ArrayList<>();
            for (Map.Entry<String, String> entry : meta.getWithPrefix(ASSIGNMENT_PREFIX).entrySet()) {
                if (!entry.getKey().startsWith(exactPrefix)) {
                    continue;
                }
                int partition = parsePartition(entry.getKey().substring(exactPrefix.length()));
                if (partition < 0) {
                    continue;
                }
                PartitionAssignment assignment = parseAssignment(topic, partition, entry.getValue());
                if (assignment != null) {
                    out.add(assignment);
                }
            }
            out.sort(Comparator.comparingInt(PartitionAssignment::partition));
            return out;
        }

        @Override
        public boolean compareAndSet(String topic, int partition, PartitionAssignment expected,
            PartitionAssignment next) {
            Objects.requireNonNull(topic, "topic");
            requirePartition(partition);
            if (expected != null && (!topic.equals(expected.topic()) || partition != expected.partition())) {
                return false;
            }
            if (next != null && (next.ownerInstanceId() == null || !topic.equals(next.topic())
                    || partition != next.partition())) {
                return false;
            }
            String key = assignmentKey(topic, partition);
            String currentRaw = meta.get(key);
            PartitionAssignment current = parseAssignment(topic, partition, currentRaw);
            if (expected == null) {
                if (current != null || next == null) {
                    return false;
                }
                return meta.tryAcquire(key, currentRaw, wireAssignment(next));
            }
            if (current == null || !current.equals(expected)) {
                return false;
            }
            if (next == null) {
                return meta.tryAcquire(key, currentRaw, RELEASED);
            }
            if (!next.epoch().isNewerThan(expected.epoch())) {
                return false;
            }
            return meta.tryAcquire(key, currentRaw, wireAssignment(next));
        }
    }

    private static String assignmentKey(String topic, int partition) {
        return ASSIGNMENT_PREFIX + topic + "#" + partition;
    }

    private static void requirePartition(int partition) {
        if (partition < 0) {
            throw new IllegalArgumentException("partition must not be negative: " + partition);
        }
    }

    private static String wireAssignment(AssignmentStore.PartitionAssignment assignment) {
        return assignment.epoch() + "|" + assignment.ownerInstanceId();
    }

    private static AssignmentStore.PartitionAssignment parseAssignment(String topic, int partition, String raw) {
        if (raw == null || RELEASED.equals(raw)) {
            return null;
        }
        int sep = raw.indexOf('|');
        String owner;
        ControlPlaneEpoch epoch;
        if (sep <= 0) {
            owner = raw;
            epoch = ControlPlaneEpoch.ZERO;
        } else {
            owner = raw.substring(sep + 1);
            epoch = parseEpochOrZero(raw.substring(0, sep));
        }
        if (owner.isEmpty()) {
            return null;
        }
        return new AssignmentStore.PartitionAssignment(topic, partition, owner, epoch);
    }

    private static ControlPlaneEpoch parseEpochOrZero(String text) {
        try {
            return ControlPlaneEpoch.parse(text);
        } catch (IllegalArgumentException malformed) {
            return ControlPlaneEpoch.ZERO;
        }
    }

    private static int parsePartition(String text) {
        try {
            int partition = Integer.parseInt(text);
            return partition < 0 ? -1 : partition;
        } catch (NumberFormatException malformed) {
            return -1;
        }
    }

    private final class TaskLedgerImpl implements TaskLedger {

        @Override
        public VersionedTask create(String taskId, String agentId, String clientId, String input, String contextId) {
            TaskRecord created = tasks.createTask(taskId, agentId, clientId, input, contextId);
            return created == null ? null : versioned(created);
        }

        @Override
        public VersionedTask task(String taskId) {
            TaskRecord record = tasks.getTask(taskId);
            return record == null ? null : versioned(record);
        }

        @Override
        public List<VersionedTask> tasksForAgent(String agentId, Status statusFilter) {
            List<VersionedTask> out = new ArrayList<>();
            for (TaskRecord record : tasks.listByAgent(agentId, statusFilter)) {
                out.add(versioned(record));
            }
            out.sort(Comparator.comparing(record -> record.task().taskId));
            return out;
        }

        @Override
        public List<VersionedTask> tasksForClient(String clientId, Status statusFilter) {
            List<VersionedTask> out = new ArrayList<>();
            for (TaskRecord record : tasks.listByClient(clientId, statusFilter)) {
                out.add(versioned(record));
            }
            out.sort(Comparator.comparing(record -> record.task().taskId));
            return out;
        }

        @Override
        public boolean transition(String taskId, ControlPlaneEpoch expected, Status newStatus, String output) {
            if (expected == null || newStatus == null) {
                return false;
            }
            return tasks.updateStatus(taskId, expected.epoch(), expected.generation(), newStatus, output);
        }

        private VersionedTask versioned(TaskRecord record) {
            return new VersionedTask(record, new ControlPlaneEpoch(Math.max(0L, record.taskEpoch),
                Math.max(0L, record.updatedAtMs)));
        }
    }

    private final class CheckpointStoreImpl implements CheckpointStore {

        @Override
        public Checkpoint checkpoint(String connectorId) {
            if (connectorId == null) {
                return null;
            }
            String offset = meta.get(MetaBackedConnectorOffsetBackend.PREFIX + connectorId);
            return offset == null ? null : new Checkpoint(connectorId, offset, ControlPlaneEpoch.ZERO);
        }

        @Override
        public Map<String, Checkpoint> checkpoints() {
            Map<String, Checkpoint> out = new TreeMap<>();
            for (Map.Entry<String, String> entry
                    : meta.getWithPrefix(MetaBackedConnectorOffsetBackend.PREFIX).entrySet()) {
                String connectorId = entry.getKey().substring(MetaBackedConnectorOffsetBackend.PREFIX.length());
                out.put(connectorId, new Checkpoint(connectorId, entry.getValue(), ControlPlaneEpoch.ZERO));
            }
            return out;
        }

        @Override
        public Checkpoint put(String connectorId, String offset) {
            Objects.requireNonNull(connectorId, "connectorId");
            Objects.requireNonNull(offset, "offset");
            meta.put(MetaBackedConnectorOffsetBackend.PREFIX + connectorId, offset);
            return new Checkpoint(connectorId, offset, ControlPlaneEpoch.ZERO);
        }

        @Override
        public boolean compareAndSet(String connectorId, String expectedOffset, String newOffset) {
            if (connectorId == null || newOffset == null) {
                return false;
            }
            return meta.tryAcquire(MetaBackedConnectorOffsetBackend.PREFIX + connectorId, expectedOffset, newOffset);
        }
    }

    private final class DeadLetterLedgerImpl implements DeadLetterLedger {

        @Override
        public boolean record(String deliveryId, String dlqTopic, long dlqOffset) {
            if (deliveryId == null || dlqTopic == null) {
                return false;
            }
            String value = dlqTopic + ":" + dlqOffset;
            MetaStore.CreateResult result = meta.createIfAbsent(MetaBackedDeadLetterStore.PREFIX + deliveryId, value);
            if (result == MetaStore.CreateResult.FAILED) {
                throw new MetaStoreUnavailableException("DLQ record could not be confirmed for " + deliveryId);
            }
            return true;
        }

        @Override
        public boolean isDeadLettered(String deliveryId) {
            if (deliveryId == null) {
                return false;
            }
            return meta.get(MetaBackedDeadLetterStore.PREFIX + deliveryId) != null;
        }

        @Override
        public DeadLetter deadLetter(String deliveryId) {
            if (deliveryId == null) {
                return null;
            }
            String raw = meta.get(MetaBackedDeadLetterStore.PREFIX + deliveryId);
            return raw == null ? null : parseDeadLetter(deliveryId, raw);
        }

        @Override
        public List<DeadLetter> deadLetters() {
            List<DeadLetter> out = new ArrayList<>();
            for (Map.Entry<String, String> entry
                    : meta.getWithPrefix(MetaBackedDeadLetterStore.PREFIX).entrySet()) {
                String deliveryId = entry.getKey().substring(MetaBackedDeadLetterStore.PREFIX.length());
                out.add(parseDeadLetter(deliveryId, entry.getValue()));
            }
            out.sort(Comparator.comparing(DeadLetter::deliveryId));
            return out;
        }
    }

    private static DeadLetterLedger.DeadLetter parseDeadLetter(String deliveryId, String raw) {
        int sep = raw.lastIndexOf(':');
        if (sep < 0) {
            return new DeadLetterLedger.DeadLetter(deliveryId, raw, -1L, ControlPlaneEpoch.ZERO);
        }
        String topic = raw.substring(0, sep);
        long offset;
        try {
            offset = Long.parseLong(raw.substring(sep + 1));
        } catch (NumberFormatException malformed) {
            offset = -1L;
        }
        return new DeadLetterLedger.DeadLetter(deliveryId, topic, offset, ControlPlaneEpoch.ZERO);
    }

    private final class SubscriptionRegistryImpl implements SubscriptionRegistry {

        @Override
        public Subscription put(String topic, String clientId, String instanceId, DistributionMode mode,
            String filterSpec) {
            Objects.requireNonNull(topic, "topic");
            Objects.requireNonNull(clientId, "clientId");
            Objects.requireNonNull(instanceId, "instanceId");
            Objects.requireNonNull(mode, "mode");
            ClusterSub sub = new ClusterSub(clientId, instanceId, mode, filterSpec);
            meta.put(ClusterSubscriptionStore.key(topic, clientId), sub.encode());
            return new Subscription(topic, clientId, instanceId, mode, sub.getFilterSpec(), ControlPlaneEpoch.ZERO);
        }

        @Override
        public boolean remove(String topic, String clientId) {
            if (topic == null || clientId == null) {
                return false;
            }
            return meta.delete(ClusterSubscriptionStore.key(topic, clientId));
        }

        @Override
        public Subscription subscription(String topic, String clientId) {
            if (topic == null || clientId == null) {
                return null;
            }
            String raw = meta.get(ClusterSubscriptionStore.key(topic, clientId));
            return raw == null ? null : decodeSubscription(topic, clientId, raw);
        }

        @Override
        public List<Subscription> subscriptions(String topic) {
            if (topic == null) {
                return List.of();
            }
            List<Subscription> out = new ArrayList<>();
            for (Map.Entry<String, String> entry : meta.getWithPrefix(ClusterSubscriptionStore.SUB_PREFIX).entrySet()) {
                SubscriptionKey parsed = ClusterSubscriptionStore.parseKey(entry.getKey());
                if (parsed == null || !topic.equals(parsed.topic())) {
                    continue;
                }
                Subscription subscription = decodeSubscription(parsed.topic(), parsed.clientId(), entry.getValue());
                if (subscription != null) {
                    out.add(subscription);
                }
            }
            out.sort(Comparator.comparing(Subscription::clientId));
            return out;
        }

        @Override
        public List<Subscription> subscriptions() {
            List<Subscription> out = new ArrayList<>();
            for (Map.Entry<String, String> entry : meta.getWithPrefix(ClusterSubscriptionStore.SUB_PREFIX).entrySet()) {
                SubscriptionKey parsed = ClusterSubscriptionStore.parseKey(entry.getKey());
                if (parsed == null) {
                    continue;
                }
                Subscription subscription = decodeSubscription(parsed.topic(), parsed.clientId(), entry.getValue());
                if (subscription != null) {
                    out.add(subscription);
                }
            }
            out.sort(Comparator.comparing(Subscription::topic).thenComparing(Subscription::clientId));
            return out;
        }

        @Override
        public String instanceOf(String clientId) {
            if (clientId == null) {
                return null;
            }
            String owner = null;
            for (Map.Entry<String, String> entry : meta.getWithPrefix(ClusterSubscriptionStore.SUB_PREFIX).entrySet()) {
                SubscriptionKey parsed = ClusterSubscriptionStore.parseKey(entry.getKey());
                if (parsed == null || !clientId.equals(parsed.clientId())) {
                    continue;
                }
                Subscription subscription = decodeSubscription(parsed.topic(), parsed.clientId(), entry.getValue());
                if (subscription == null) {
                    continue;
                }
                if (owner == null) {
                    owner = subscription.instanceId();
                } else if (!owner.equals(subscription.instanceId())) {
                    return null;
                }
            }
            return owner;
        }

        @Override
        public String instanceOf(String topic, String clientId) {
            Subscription subscription = subscription(topic, clientId);
            return subscription == null ? null : subscription.instanceId();
        }
    }

    private static SubscriptionRegistry.Subscription decodeSubscription(String topic, String clientId, String raw) {
        try {
            ClusterSub sub = ClusterSub.decode(raw);
            return new SubscriptionRegistry.Subscription(topic, clientId, sub.getInstanceId(), sub.getMode(),
                sub.getFilterSpec(), ControlPlaneEpoch.ZERO);
        } catch (RuntimeException malformed) {
            return null;
        }
    }

    private final class AgentRegistryImpl implements AgentRegistry {

        @Override
        public RegisteredAgent register(String agentId, String parent, List<String> capabilities, int capacity,
            long nowMs) {
            Objects.requireNonNull(agentId, "agentId");
            ControlPlaneEpoch epoch = ControlPlaneEpoch.of(nowMs);
            List<String> caps = capabilities == null ? List.of() : List.copyOf(capabilities);
            AgentRecord record = new AgentRecord(agentId, parent, caps, capacity, 0, STATUS_PENDING, nowMs);
            meta.put(SessionRegistry.AGENT_PREFIX + agentId, writeAgent(record));
            return new RegisteredAgent(agentId, parent, caps, capacity, 0, STATUS_PENDING, nowMs, epoch);
        }

        @Override
        public boolean update(String agentId, ControlPlaneEpoch expected, String status, int load,
            long heartbeatAtMs) {
            if (agentId == null || expected == null || status == null) {
                return false;
            }
            ControlPlaneEpoch nextEpoch = ControlPlaneEpoch.of(heartbeatAtMs);
            String key = SessionRegistry.AGENT_PREFIX + agentId;
            String raw = meta.get(key);
            if (raw == null) {
                return false;
            }
            AgentRecord current = readAgent(agentId, raw);
            ControlPlaneEpoch currentEpoch = ControlPlaneEpoch.of(Math.max(0L, current.getHb()));
            if (!currentEpoch.equals(expected) || heartbeatAtMs <= current.getHb()) {
                return false;
            }
            AgentRecord updated = new AgentRecord(current.getAgentId(), current.getParent(),
                current.getCapabilities(), current.getCapacity(), load, status, heartbeatAtMs);
            return meta.tryAcquire(key, raw, writeAgent(updated));
        }

        @Override
        public boolean unregister(String agentId) {
            if (agentId == null) {
                return false;
            }
            return meta.delete(SessionRegistry.AGENT_PREFIX + agentId);
        }

        @Override
        public RegisteredAgent agent(String agentId) {
            if (agentId == null) {
                return null;
            }
            String raw = meta.get(SessionRegistry.AGENT_PREFIX + agentId);
            return raw == null ? null : toRegistered(agentId, readAgent(agentId, raw));
        }

        @Override
        public List<RegisteredAgent> agents() {
            List<RegisteredAgent> out = new ArrayList<>();
            for (Map.Entry<String, String> entry : meta.getWithPrefix(SessionRegistry.AGENT_PREFIX).entrySet()) {
                String agentId = entry.getKey().substring(SessionRegistry.AGENT_PREFIX.length());
                out.add(toRegistered(agentId, readAgent(agentId, entry.getValue())));
            }
            out.sort(Comparator.comparing(RegisteredAgent::agentId));
            return out;
        }
    }

    private String writeAgent(AgentRecord record) {
        try {
            return json.writeValueAsString(record);
        } catch (Exception failure) {
            throw new IllegalStateException("Cannot serialize agent record for " + record.getAgentId(), failure);
        }
    }

    private AgentRecord readAgent(String agentId, String raw) {
        try {
            AgentRecord record = json.readValue(raw, AgentRecord.class);
            if (record == null) {
                throw new IllegalStateException("Empty agent record for " + agentId);
            }
            return record;
        } catch (Exception failure) {
            throw new IllegalStateException("Malformed agent record for " + agentId, failure);
        }
    }

    private static AgentRegistry.RegisteredAgent toRegistered(String agentId, AgentRecord record) {
        List<String> capabilities = record.getCapabilities() == null ? List.of() : List.copyOf(record.getCapabilities());
        long heartbeatAtMs = record.getHb();
        return new AgentRegistry.RegisteredAgent(agentId, record.getParent(), capabilities, record.getCapacity(),
            record.getLoad(), record.getStatus(), heartbeatAtMs, ControlPlaneEpoch.of(Math.max(0L, heartbeatAtMs)));
    }

    private final class ConfigWatchImpl implements ConfigWatch {

        @Override
        public Registration watch(String key, Consumer<ConfigChange> listener) {
            Objects.requireNonNull(key, "key");
            Objects.requireNonNull(listener, "listener");
            MetaListener caching = (changedKey, value, deleted) -> {
                if (!key.equals(changedKey)) {
                    return;
                }
                if (deleted || value == null) {
                    configCache.remove(key);
                } else {
                    configCache.put(key, value);
                }
                try {
                    listener.accept(new ConfigChange(key, value, deleted, ControlPlaneEpoch.ZERO));
                } catch (RuntimeException failure) {
                    log.warn("Config watch listener failed for {}", key, failure);
                }
            };
            MetaStore.Registration delegate = meta.subscribe(key, caching);
            configWatches.add(delegate);
            AtomicBoolean closed = new AtomicBoolean();
            return () -> {
                if (closed.compareAndSet(false, true)) {
                    configWatches.remove(delegate);
                    delegate.close();
                }
            };
        }

        @Override
        public String value(String key) {
            Objects.requireNonNull(key, "key");
            String value = meta.get(key);
            if (value == null) {
                configCache.remove(key);
            } else {
                configCache.put(key, value);
            }
            return value;
        }

        @Override
        public String cachedValue(String key) {
            return key == null ? null : configCache.get(key);
        }
    }
}
