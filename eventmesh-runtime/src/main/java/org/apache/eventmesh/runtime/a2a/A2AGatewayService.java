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

package org.apache.eventmesh.runtime.a2a;

import org.apache.eventmesh.protocol.a2a.A2AMessageTransport;
import org.apache.eventmesh.protocol.a2a.A2AProtocolConstants;
import org.apache.eventmesh.protocol.a2a.A2ATopicFactory;
import org.apache.eventmesh.runtime.state.MetaBackedTaskStore;
import org.apache.eventmesh.runtime.state.TaskStore;
import org.apache.eventmesh.runtime.state.TaskStore.Status;
import org.apache.eventmesh.runtime.state.TaskStore.TaskRecord;

import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

import lombok.extern.slf4j.Slf4j;

/**
 * A2A Gateway Service: orchestrates task submission, response handling, and SSE streaming.
 *
 * <p>This is the core component that ties together:
 * <ul>
 *   <li>{@link A2AMessageTransport} for pub/sub (in production: the Runtime-bridged
 *       {@link EventMeshA2ATransport}, NOT a parallel in-memory transport)</li>
 *   <li>{@link TaskStore} for task lifecycle (issue #5301 Sub-PR A/C; durable across restarts)</li>
 *   <li>{@link AgentCardRegistry} for agent discovery (in-memory D1; Meta-backed in D2)</li>
 *   <li>{@link A2ATopicFactory} for topic routing</li>
 * </ul>
 *
 * <p><b>Design (issue #5302):</b> the in-memory {@code TaskRegistry} that
 * <a href="https://github.com/apache/eventmesh/pull/5260">PR #5260</a> introduced has been
 * replaced by {@link TaskStore} &mdash; the gateway no longer owns a private task table. A
 * bounded cache holds parent links. Each active submission retains its own epoch until
 * the pending future is removed.</p>
 *
 * <p><b>Status mapping (PR #5260 -&gt; Sub-PR A/C):</b>
 * {@code SUBMITTED -&gt; PENDING}, {@code WORKING -&gt; RUNNING},
 * {@code CANCELLED -&gt; CANCELED} (one L). The public state names exposed by
 * {@link A2AGatewayService.TaskState} are the legacy names (kebab-cased protocol JSON); the
 * internal store uses {@link Status}.</p>
 */
@Slf4j
public class A2AGatewayService {

    private final String namespace;
    private final String gatewayId;
    private final A2AMessageTransport transport;
    private final TaskStore taskStore;
    private final AgentCardRegistry agentCardRegistry;

    // Pending tasks waiting for response (runtime-only; not persisted)
    private final ConcurrentHashMap<String, PendingTask> pendingTasks = new ConcurrentHashMap<>();
    // SSE subscribers for status updates (runtime-only; rebuilt on stream start)
    private final ConcurrentHashMap<String, List<StatusSubscriber>> statusSubscribers = new ConcurrentHashMap<>();

    private static final class PendingTask extends CompletableFuture<TaskResult> {
        private final long epoch;

        private PendingTask(long epoch) {
            this.epoch = epoch;
        }
    }

    private volatile boolean started = false;

    /**
     * #5482: per-task exact-topic subscriptions. The ingress routes by the literal topic key
     * (wildcard {@code .../response/{gw}/+} patterns never match a concrete
     * {@code .../{gw}/{taskId}} publish and are never polled), so the gateway now subscribes to
     * the exact response + status topic of each in-flight task and unsubscribes on terminal
     * state. topic → subscription id.
     */
    private final ConcurrentHashMap<String, String> taskResponseSubIds = new ConcurrentHashMap<>();
    /** #5482: per-task status subscription ids (topic → subscription id). */
    private final ConcurrentHashMap<String, String> taskStatusSubIds = new ConcurrentHashMap<>();

    // Task timeout: tasks that don't receive a response within this duration are auto-failed
    private static final long DEFAULT_TASK_TIMEOUT_MS = 120_000L; // 2 minutes
    private final long taskTimeoutMs;
    private ScheduledExecutorService taskTimeoutScheduler;
    private ScheduledExecutorService leaseScheduler;
    private final java.util.Set<String> submitting = ConcurrentHashMap.newKeySet();

    /**
     * #5483: cap for the runtime parent link cache.
     * The persistent store is the source of truth; an evicted entry only costs a snapshot's
     * parentTaskId field (null) — so a hard cap replaces unbounded growth for long-lived
     * gateways. 100k tasks × ~16 bytes/entry stays under ~5 MB.
     */
    static final int RUNTIME_TASK_CACHE_MAX = 100_000;

    /**
     * #5483: an arbitrarily-evicting bounded cache. Reads (the hot path) are lock-free
     * {@link ConcurrentHashMap} gets; only {@link #put} evicts when the cap is reached
     * (any one entry — task entries are interchangeable because the store is the durable
     * source of truth, so no recency ordering is kept). All existing call sites stay
     * unchanged; the only observable difference is that memory stops growing without bound.
     */
    static final class BoundedTaskCache<V> {
        private final ConcurrentHashMap<String, V> outer = new ConcurrentHashMap<>();
        private final int maxSize;

        BoundedTaskCache(int maxSize) {
            this.maxSize = maxSize;
        }

        V get(String key) {
            return outer.get(key);
        }

        V put(String key, V value) {
            if (outer.size() >= maxSize && !outer.containsKey(key)) {
                // Evict one arbitrary entry: task entries are interchangeable (no ordering
                // guarantee is required — the store is the durable source of truth), so
                // LinkedHashMap-style recency is unnecessary bookkeeping. Removing any entry
                // below the cap keeps the cache from growing without bound.
                java.util.Iterator<String> it = outer.keySet().iterator();
                if (it.hasNext()) {
                    outer.remove(it.next());
                }
            }
            return outer.put(key, value);
        }

        V remove(String key) {
            return outer.remove(key);
        }

        void clear() {
            outer.clear();
        }

        /** Iterable view for scans (e.g. {@link #getChildTasks}). */
        java.util.Set<java.util.Map.Entry<String, V>> entrySet() {
            return outer.entrySet();
        }
    }

    private final BoundedTaskCache<String> parentTaskIdCache;

    public A2AGatewayService(String namespace, String gatewayId,
                             A2AMessageTransport transport,
                             TaskStore taskStore,
                             AgentCardRegistry agentCardRegistry) {
        this(namespace, gatewayId, transport, taskStore, agentCardRegistry, DEFAULT_TASK_TIMEOUT_MS);
    }

    public A2AGatewayService(String namespace, String gatewayId,
                             A2AMessageTransport transport,
                             TaskStore taskStore,
                             AgentCardRegistry agentCardRegistry,
                             long taskTimeoutMs) {
        this(namespace, gatewayId, transport, taskStore, agentCardRegistry, taskTimeoutMs, RUNTIME_TASK_CACHE_MAX);
    }

    A2AGatewayService(String namespace, String gatewayId, A2AMessageTransport transport, TaskStore taskStore,
                      AgentCardRegistry agentCardRegistry, long taskTimeoutMs, int historyCapacity) {
        this.parentTaskIdCache = new BoundedTaskCache<>(historyCapacity);
        this.namespace = namespace;
        this.gatewayId = gatewayId;
        this.transport = transport;
        this.taskStore = taskStore;
        this.agentCardRegistry = agentCardRegistry;
        this.taskTimeoutMs = taskTimeoutMs;
    }

    public String getGatewayId() {
        return gatewayId;
    }

    public String getNamespace() {
        return namespace;
    }

    public AgentCardRegistry getAgentCardRegistry() {
        return agentCardRegistry;
    }

    public TaskStore getTaskStore() {
        return taskStore;
    }

    /**
     * Starts the gateway service: subscribes to gateway response/status topics.
     */
    public synchronized void start() throws Exception {
        if (started) {
            return;
        }

        // Start task timeout scheduler
        taskTimeoutScheduler = Executors.newSingleThreadScheduledExecutor(r -> {
            Thread t = new Thread(r, "a2a-task-timeout");
            t.setDaemon(true);
            return t;
        });

        // #5482: the response/status wildcard subscriptions (.../response/{gw}/+) are GONE —
        // the uni ingress routes by the literal topic key, so a '+' pattern never matched a
        // concrete .../{gw}/{taskId} publish and replies never reached the gateway. Reply
        // routing is now per task: submitTaskInternal subscribes to the exact response and
        // status topics of each in-flight task (see taskResponseSubIds / taskStatusSubIds).

        try {
            restoreLocalTasks();
            if (taskExpirer != null) {
                taskExpirer.start();
            }
            started = true;
            if (taskStore instanceof MetaBackedTaskStore shared && shared.leaseDurationMs() > 0) {
                leaseScheduler = Executors.newSingleThreadScheduledExecutor(Thread.ofVirtual().factory());
                long interval = Math.max(1L, shared.leaseDurationMs() / 3);
                leaseScheduler.scheduleWithFixedDelay(() -> refreshOwnership(shared), interval, interval, TimeUnit.MILLISECONDS);
            }
        } catch (Exception failure) {
            stopTracking();
            throw failure;
        }
        log.info("A2AGatewayService started: gatewayId={}, namespace={}", gatewayId, namespace);
    }

    public synchronized void shutdown() throws Exception {
        if (!started) {
            return;
        }
        started = false;
        stopTracking();
        log.info("A2AGatewayService shutdown.");
    }

    private void stopTracking() {
        // #5482: per-task subscriptions were left behind on shutdown (or worse, removed via
        // the transport's old unsubscribeByClient semantics that also killed the wildcard
        // routes). Unsubscribe each exactly, then clear the maps.
        if (leaseScheduler != null) {
            leaseScheduler.shutdownNow();
            leaseScheduler = null;
        }
        for (String subId : taskResponseSubIds.values()) {
            try {
                transport.unsubscribe(subId);
            } catch (Exception e) {
                log.warn("failed to unsubscribe response topic on shutdown: {}", e.toString());
            }
        }
        for (String subId : taskStatusSubIds.values()) {
            try {
                transport.unsubscribe(subId);
            } catch (Exception e) {
                log.warn("failed to unsubscribe status topic on shutdown: {}", e.toString());
            }
        }
        taskResponseSubIds.clear();
        taskStatusSubIds.clear();
        if (taskTimeoutScheduler != null) {
            taskTimeoutScheduler.shutdownNow();
            taskTimeoutScheduler = null;
        }
        pendingTasks.forEach((id, task) -> task.completeExceptionally(new IllegalStateException("Gateway stopped")));
        pendingTasks.clear();
        statusSubscribers.clear();
        parentTaskIdCache.clear();
        if (taskExpirer != null) {
            taskExpirer.shutdown();
            taskExpirer = null;
        }
        A2AMetrics.setGauge(A2AMetrics.TASKS_ACTIVE, 0);
    }

    // =========================================================================
    // Task Submission
    // =========================================================================

    /**
     * Submits an A2A task to a target agent with an auto-generated task id.
     */
    public CompletableFuture<TaskResult> submitTask(String targetAgent, String message, String parentTaskId) {
        return submitTask(generateTaskId(), targetAgent, message, parentTaskId, null);
    }

    /**
     * Submits an A2A task with an explicit conversation {@code contextId} (issue #5405): groups
     * tasks of one multi-turn conversation; persisted with the record and echoed in snapshots.
     */
    public CompletableFuture<TaskResult> submitTask(String taskId, String targetAgent,
                                                    String message, String parentTaskId, String contextId) {
        return submitTaskInternal(taskId, targetAgent, message, parentTaskId, contextId);
    }

    /**
     * Submits an A2A task with a specific task id. The target agent must be registered in
     * the {@link AgentCardRegistry}.
     */
    public CompletableFuture<TaskResult> submitTask(String taskId, String targetAgent,
                                                     String message, String parentTaskId) {
        return submitTaskInternal(taskId, targetAgent, message, parentTaskId, null);
    }

    static final class DuplicateTaskException extends IllegalStateException {
        DuplicateTaskException(String taskId) {
            super("Duplicate taskId: " + taskId);
        }
    }

    private CompletableFuture<TaskResult> submitTaskInternal(String taskId, String targetAgent,
                                                     String message, String parentTaskId, String contextId) {
        if (!started) {
            CompletableFuture<TaskResult> future = new CompletableFuture<>();
            future.completeExceptionally(new IllegalStateException("Gateway not started"));
            return future;
        }

        // Validate that the target agent is registered
        if (!agentCardRegistry.isAgentRegistered(targetAgent)) {
            CompletableFuture<TaskResult> future = new CompletableFuture<>();
            future.completeExceptionally(new IllegalArgumentException(
                "Target agent not registered: " + targetAgent));
            return future;
        }

        if (taskStore instanceof MetaBackedTaskStore shared && shared.leaseDurationMs() > 0) {
            if (!submitting.add(taskId)) {
                return CompletableFuture.failedFuture(new IllegalStateException("Submission in progress: " + taskId));
            }
            try {
                return createAndPublish(taskId, targetAgent, message, parentTaskId, contextId);
            } finally {
                submitting.remove(taskId);
            }
        }
        return createAndPublish(taskId, targetAgent, message, parentTaskId, contextId);
    }

    private CompletableFuture<TaskResult> createAndPublish(String taskId, String targetAgent, String message,
                                                          String parentTaskId, String contextId) {
        // Create task in the persistent store. createTask returns null on a
        // duplicate taskId; it can also throw on a backend failure (e.g.
        // MetaPartitionException for a Meta-backed TaskStore; see
        // issue #5340 D2a acceptance item 4). We surface both cases to the
        // caller via a failed CompletableFuture so the public API is
        // uniformly future-based (callers never have to catch a synchronous
        // throw from submitTask).
        TaskRecord rec;
        try {
            rec = taskStore instanceof MetaBackedTaskStore shared && shared.leaseDurationMs() > 0
                ? shared.createTask(taskId, targetAgent, gatewayId, message, contextId, taskTimeoutMs)
                : taskStore.createTask(taskId, targetAgent, gatewayId, message, contextId);
        } catch (RuntimeException e) {
            log.warn("Failed to create task in store: taskId={}: {}", taskId, e.getMessage());
            CompletableFuture<TaskResult> failed = new CompletableFuture<>();
            failed.completeExceptionally(e);
            return failed;
        }
        if (rec == null) {
            CompletableFuture<TaskResult> future = new CompletableFuture<>();
            future.completeExceptionally(new DuplicateTaskException(taskId));
            return future;
        }
        if (parentTaskId != null) {
            parentTaskIdCache.put(taskId, parentTaskId);
        }
        A2AMetrics.inc(A2AMetrics.TASKS_SUBMITTED);

        // Build A2A CloudEvent
        CloudEvent event = buildTaskRequestEvent(taskId, targetAgent, message, parentTaskId, contextId);

        // Register pending future BEFORE publishing: a synchronous transport callback (e.g. a
        // local in-memory test) could deliver the response before submitTask returns, and we
        // would lose the future if put() ran after handleResponse().
        PendingTask future = new PendingTask(rec.taskEpoch);
        long submittedEpoch = rec.taskEpoch;
        pendingTasks.put(taskId, future);
        A2AMetrics.setGauge(A2AMetrics.TASKS_ACTIVE, pendingTasks.size());

        // #5482: subscribe to the EXACT response + status topics of this task BEFORE publishing
        // the request. The ingress routes by literal topic key — the wildcard
        // .../response/{gw}/+ subscription set up in start() never matched a concrete
        // .../{gw}/{taskId} publish on a real backend, so replies never reached the gateway.
        // Subscribing per task routes the reply deterministically; the subscriptions are
        // removed on terminal state (handleResponse / cancel / timeout / shutdown).
        try {
            if (!started) {
                throw new IllegalStateException("Gateway stopped");
            }
            subscribeToTask(taskId, submittedEpoch, future);
            if (!future.isDone()) {
                scheduleTimeout(taskId, submittedEpoch, future, taskTimeoutMs);
            }
            if (future.isDone()) {
                return future;
            }
        } catch (Exception e) {
            // Roll back the half-registered subscriptions + pending future; the task stays
            // FAILED in the store so the caller sees a real error, not a silent hang.
            cleanupTaskSubscriptions(taskId, gatewayId);
            failSubmission(taskId, future, "subscribe failed: ", e);
            return future;
        }

        // Publish to agent request topic
        String requestTopic = A2ATopicFactory.agentRequestTopic(namespace, targetAgent);
        try {
            transport.publish(requestTopic, event);
            log.info("Task submitted: taskId={}, targetAgent={}, topic={}", taskId, targetAgent, requestTopic);
        } catch (Exception e) {
            log.error("Failed to publish task: taskId={}", taskId, e);
            failSubmission(taskId, future, "Publish failed: ", e);
        }

        return future;
    }

    private void failSubmission(String taskId, PendingTask future, String reason, Exception failure) {
        if (pendingTasks.remove(taskId, future)) {
            try {
                taskStore.updateStatus(taskId, future.epoch, Status.FAILED, reason + failure.getMessage());
            } catch (RuntimeException storeFailure) {
                failure.addSuppressed(storeFailure);
            } finally {
                future.completeExceptionally(failure);
                A2AMetrics.setGauge(A2AMetrics.TASKS_ACTIVE, pendingTasks.size());
            }
        }
    }

    /**
     * Cancels a task. Idempotent: cancelling a non-PENDING/RUNNING task is a no-op.
     */
    public boolean cancelTask(String taskId) {
        PendingTask future = pendingTasks.get(taskId);
        if (future == null) {
            return false;
        }
        TaskRecord rec = taskStore.getTask(taskId);
        if (rec == null || rec.taskEpoch != future.epoch || rec.status.isTerminal()) {
            return false;
        }
        boolean ok = taskStore.updateStatus(taskId, future.epoch, Status.CANCELED, null);
        if (ok) {
            finish(taskId, future, Status.CANCELED, null, false);
            log.info("Task cancelled: taskId={}", taskId);
        }
        return ok;
    }

    /**
     * Gets task status (a snapshot from the persistent store).
     */
    public TaskSnapshot getTaskStatus(String taskId) {
        TaskRecord rec = taskStore.getTask(taskId);
        if (rec == null) {
            return null;
        }
        String parentId = parentTaskIdCache.get(taskId);
        return new TaskSnapshot(rec, parentId);
    }

    private void refreshOwnership(MetaBackedTaskStore shared) {
        try {
            for (var lease : shared.refreshLeases()) {
                resumeTask(lease);
            }
        } catch (RuntimeException failure) {
            log.warn("Could not refresh task ownership", failure);
        }
    }

    private synchronized void resumeTask(MetaBackedTaskStore.Lease lease) {
        TaskRecord record = lease.task();
        String taskId = record.taskId;
        if (!started || pendingTasks.containsKey(taskId) || submitting.contains(taskId)) {
            return;
        }
        TaskRecord current = taskStore.getTask(taskId);
        if (current == null || current.taskEpoch != record.taskEpoch || current.status.isTerminal()) {
            return;
        }
        PendingTask future = new PendingTask(record.taskEpoch);
        if (pendingTasks.putIfAbsent(taskId, future) != null) {
            return;
        }
        try {
            if (lease.deadline() > System.currentTimeMillis()) {
                subscribeToTask(taskId, record.taskEpoch, future, record.clientId);
            }
            if (!future.isDone()) {
                scheduleTimeout(taskId, record.taskEpoch, future, lease.deadline() - System.currentTimeMillis());
            }
        } catch (Exception failure) {
            pendingTasks.remove(taskId, future);
            cleanupTaskSubscriptions(taskId, record.clientId);
            future.completeExceptionally(failure);
            log.warn("Could not resume task {}", taskId, failure);
        }
        A2AMetrics.setGauge(A2AMetrics.TASKS_ACTIVE, pendingTasks.size());
    }

    private void restoreLocalTasks() throws Exception {
        for (TaskRecord record : taskStore.recoverLocalTasks(gatewayId)) {
            String taskId = record.taskId;
            if (!gatewayId.equals(record.clientId) || (record.status != Status.PENDING && record.status != Status.RUNNING)) {
                continue;
            }
            PendingTask future = new PendingTask(record.taskEpoch);
            if (pendingTasks.putIfAbsent(taskId, future) != null) {
                continue;
            }
            if (remainingTime(record) > 0) {
                subscribeToTask(taskId, record.taskEpoch, future);
            }
            if (!future.isDone()) {
                scheduleTimeout(taskId, record.taskEpoch, future, remainingTime(record));
            }
        }
        A2AMetrics.setGauge(A2AMetrics.TASKS_ACTIVE, pendingTasks.size());
    }

    private long remainingTime(TaskRecord record) {
        long elapsed = Math.max(0L, System.currentTimeMillis() - record.createdAtMs);
        return elapsed >= taskTimeoutMs ? 0L : taskTimeoutMs - elapsed;
    }

    private void subscribeToTask(String taskId, long epoch, CompletableFuture<TaskResult> future) throws Exception {
        subscribeToTask(taskId, epoch, future, gatewayId);
    }

    private void subscribeToTask(String taskId, long epoch, CompletableFuture<TaskResult> future,
                                 String replyGateway) throws Exception {
        String responseTopic = A2ATopicFactory.gatewayResponseTopic(namespace, replyGateway, taskId);
        taskResponseSubIds.put(responseTopic, transport.subscribe(responseTopic,
            (topic, response) -> handleResponse(topic, response, epoch, future)));
        if (!future.isDone()) {
            String statusTopic = A2ATopicFactory.gatewayStatusTopic(namespace, replyGateway, taskId);
            taskStatusSubIds.put(statusTopic, transport.subscribe(statusTopic,
                (topic, status) -> handleStatus(topic, status, epoch, future)));
        }
        future.whenComplete((result, failure) -> cleanupTaskSubscriptions(taskId, replyGateway));
    }

    private void scheduleTimeout(String taskId, long epoch, CompletableFuture<TaskResult> future, long delayMs) {
        Runnable timeout = () -> {
            if (pendingTasks.get(taskId) == future && !future.isDone()) {
                String error = "Task timed out after " + taskTimeoutMs + "ms with no response";
                tryFinish(taskId, epoch, future, Status.FAILED, error);
            }
        };
        if (delayMs <= 0) {
            timeout.run();
        } else {
            var scheduled = taskTimeoutScheduler.schedule(timeout, delayMs, TimeUnit.MILLISECONDS);
            future.whenComplete((result, failure) -> scheduled.cancel(false));
        }
    }

    /**
     * Lists child task ids of a parent task, scanning the runtime cache. The persistent
     * {@link TaskStore} does not model parent-child relations; this list reflects the
     * gateway-local view and is rebuilt on a fresh JVM by replaying pendingTasks / scanning
     * parentTaskIdCache (see issue #5302 D2 &mdash; the Meta-ized TaskStore should grow a
     * parent index in a follow-up).
     */
    public List<String> getChildTasks(String parentTaskId) {
        List<String> children = new java.util.ArrayList<>();
        for (var entry : parentTaskIdCache.entrySet()) {
            if (parentTaskId.equals(entry.getValue())) {
                children.add(entry.getKey());
            }
        }
        return children;
    }

    /**
     * #5482: drop the per-task response/status subscriptions. Called whenever a task leaves the
     * in-flight set (completion, failure, cancellation, timeout, publish failure, shutdown) so
     * a per-task subscription never outlives its task (otherwise the subscription table grows
     * with every completed task).
     */
    private void cleanupTaskSubscriptions(String taskId, String replyGateway) {
        String respTopic = A2ATopicFactory.gatewayResponseTopic(namespace, replyGateway, taskId);
        String respSub = taskResponseSubIds.remove(respTopic);
        if (respSub != null) {
            try {
                transport.unsubscribe(respSub);
            } catch (Exception e) {
                log.warn("failed to unsubscribe response topic for {}: {}", taskId, e.toString());
            }
        }
        String statusTopic = A2ATopicFactory.gatewayStatusTopic(namespace, replyGateway, taskId);
        String statusSub = taskStatusSubIds.remove(statusTopic);
        if (statusSub != null) {
            try {
                transport.unsubscribe(statusSub);
            } catch (Exception e) {
                log.warn("failed to unsubscribe status topic for {}: {}", taskId, e.toString());
            }
        }
    }

    // =========================================================================
    // SSE Status Subscription
    // =========================================================================

    boolean tracksTask(String taskId) {
        return pendingTasks.containsKey(taskId);
    }

    /**
     * Registers a subscriber for status updates on a specific task. The subscriber is invoked
     * on whichever thread completes the task transition (transport callback, timeout scheduler,
     * or a cancel).
     */
    public void registerStatusSubscriber(String taskId, StatusSubscriber subscriber) {
        statusSubscribers.compute(taskId, (key, existing) -> {
            List<StatusSubscriber> subscribers = existing == null ? new CopyOnWriteArrayList<>() : existing;
            subscribers.add(subscriber);
            return subscribers;
        });
    }

    /**
     * Removes a status subscriber. If the subscriber list becomes empty, the task entry is
     * removed entirely so the map does not grow unbounded.
     */
    public void unregisterStatusSubscriber(String taskId, StatusSubscriber subscriber) {
        statusSubscribers.computeIfPresent(taskId, (key, subscribers) -> {
            subscribers.remove(subscriber);
            return subscribers.isEmpty() ? null : subscribers;
        });
    }

    private TaskExpirer taskExpirer;

    /**
     * Attach a {@link TaskExpirer} that the gateway will start and stop alongside
     * itself. The reaper evicts stale tasks (idle longer than the configured TTL)
     * from the {@link TaskStore} so the durable ledger does not grow unboundedly
     * for abandoned tasks. The reaper is opt-in: callers that do not need it
     * simply do not call this method. Calling it twice replaces the previous
     * reaper (the old one is shut down on the next {@link #start()}).
     */
    public void setTaskExpirer(TaskExpirer taskExpirer) {
        this.taskExpirer = taskExpirer;
    }

    /**
     * @return the attached reaper, or null if none has been attached.
     */
    public TaskExpirer getTaskExpirer() {
        return taskExpirer;
    }

    // =========================================================================
    // =========================================================================
    // Response / Status Handling
    // =========================================================================

    private void handleResponse(String topic, CloudEvent event, long epoch, CompletableFuture<TaskResult> future) {
        A2ATopicFactory.ParsedTopic parsed = A2ATopicFactory.parse(topic);
        if (parsed == null || !parsed.isResponse() || parsed.getTaskId() == null) {
            return;
        }
        String taskId = parsed.getTaskId();
        log.info("Received response for task: {}", taskId);

        tryFinish(taskId, epoch, future, Status.COMPLETED, extractEventData(event));
    }

    private void tryFinish(String taskId, long epoch, CompletableFuture<TaskResult> future, Status desired, String output) {
        try {
            for (int attempt = 0; attempt < 2; attempt++) {
                if (pendingTasks.get(taskId) != future) {
                    return;
                }
                if (taskStore.updateStatus(taskId, epoch, desired, output)) {
                    finish(taskId, future, desired, output, desired == Status.FAILED);
                    return;
                }
                TaskRecord current = taskStore.getTask(taskId);
                if (current == null || current.taskEpoch != epoch) {
                    throw new IllegalStateException("Task no longer belongs to this submission: " + taskId);
                }
                if (current.status != Status.PENDING && current.status != Status.RUNNING) {
                    finish(taskId, future, current.status, current.output, false);
                    return;
                }
            }
            throw new IllegalStateException("Could not persist terminal state for task: " + taskId);
        } catch (RuntimeException failure) {
            if (pendingTasks.remove(taskId, future)) {
                future.completeExceptionally(failure);
                A2AMetrics.setGauge(A2AMetrics.TASKS_ACTIVE, pendingTasks.size());
            }
        }
    }

    private void finish(String taskId, CompletableFuture<TaskResult> future, Status status, String output, boolean timedOut) {
        if (!pendingTasks.remove(taskId, future)) {
            return;
        }
        A2AMetrics.setGauge(A2AMetrics.TASKS_ACTIVE, pendingTasks.size());
        if (status == Status.CANCELED) {
            A2AMetrics.inc(A2AMetrics.TASKS_CANCELED);
            future.complete(new TaskResult(TaskState.CANCELLED, null, "Task cancelled"));
            notifyStatusSubscribers(taskId, "cancelled", "Task cancelled");
        } else if (status == Status.COMPLETED) {
            A2AMetrics.inc(A2AMetrics.TASKS_COMPLETED);
            future.complete(new TaskResult(TaskState.COMPLETED, output, null));
            notifyStatusSubscribers(taskId, "completed", output);
        } else {
            A2AMetrics.inc(A2AMetrics.TASKS_FAILED);
            if (timedOut) {
                future.completeExceptionally(new java.util.concurrent.TimeoutException(output));
            } else {
                future.complete(new TaskResult(TaskState.FAILED, null, output));
            }
            notifyStatusSubscribers(taskId, "failed", output);
        }
    }

    private void handleStatus(String topic, CloudEvent event, long epoch, CompletableFuture<TaskResult> future) {
        A2ATopicFactory.ParsedTopic parsed = A2ATopicFactory.parse(topic);
        if (parsed == null || !parsed.isStatus() || parsed.getTaskId() == null) {
            return;
        }
        String taskId = parsed.getTaskId();
        String statusData = extractEventData(event);
        log.debug("Received status for task: {} -> {}", taskId, statusData);

        // Mark as RUNNING if currently PENDING. Idempotent: if the task is already terminal
        // or RUNNING, updateStatus with the same epoch is a no-op for status but updates
        // updatedAtMs &mdash; which we want for the timeout clock.
        TaskRecord rec = taskStore.getTask(taskId);
        if (pendingTasks.get(taskId) != future || rec == null || rec.taskEpoch != epoch
                || (rec.status != Status.PENDING && rec.status != Status.RUNNING)) {
            return;
        }
        if (rec.status == Status.PENDING && !taskStore.updateStatus(taskId, epoch, Status.RUNNING, null)) {
            return;
        }

        // Notify SSE subscribers
        notifyStatusSubscribers(taskId, "working", statusData);
    }

    private void notifyStatusSubscribers(String taskId, String state, String data) {
        List<StatusSubscriber> subs = statusSubscribers.get(taskId);
        if (subs != null) {
            for (StatusSubscriber sub : subs) {
                try {
                    sub.onStatus(taskId, state, data);
                } catch (Exception e) {
                    log.warn("Status subscriber error for task {}: {}", taskId, e.getMessage());
                }
            }
        }
    }

    // =========================================================================
    // CloudEvent Building
    // =========================================================================

    private CloudEvent buildTaskRequestEvent(String taskId, String targetAgent,
                                              String message, String parentTaskId, String contextId) {
        CloudEventBuilder builder = CloudEventBuilder.v1()
            .withId(taskId)
            .withType(A2AProtocolConstants.CE_TYPE_PREFIX + "task.request")
            .withSource(java.net.URI.create("gateway/" + gatewayId))
            .withDataContentType("application/json")
            .withData(message.getBytes(StandardCharsets.UTF_8))
            .withExtension(A2AProtocolConstants.CE_EXTENSION_A2A_METHOD, A2AProtocolConstants.OP_SEND_MESSAGE)
            .withExtension(A2AProtocolConstants.CE_EXTENSION_TARGET_AGENT, targetAgent)
            .withExtension(A2AProtocolConstants.CE_EXTENSION_PROTOCOL, "A2A")
            .withExtension(A2AProtocolConstants.CE_EXTENSION_PROTOCOL_VERSION, A2AProtocolConstants.PROTOCOL_VERSION);

        if (parentTaskId != null) {
            builder.withExtension(A2AProtocolConstants.CE_EXTENSION_COLLABORATION_ID, parentTaskId);
        }
        if (contextId != null) {
            builder.withExtension("a2acontextid", contextId);
        }

        return builder.build();
    }

    private String extractEventData(CloudEvent event) {
        if (event.getData() == null) {
            return null;
        }
        return new String(event.getData().toBytes(), StandardCharsets.UTF_8);
    }

    static String generateTaskId() {
        return "task-" + UUID.randomUUID().toString().substring(0, 8);
    }

    // =========================================================================
    // Result Types
    // =========================================================================

    /**
     * Legacy state names exposed to the A2A wire protocol and JSON response payloads. The
     * persistent store uses {@link Status}; this enum is the on-the-wire vocabulary.
     */
    public enum TaskState {
        SUBMITTED,
        WORKING,
        COMPLETED,
        FAILED,
        CANCELLED
    }

    public static class TaskResult {

        private final TaskState state;
        private final String data;
        private final String errorMessage;

        public TaskResult(TaskState state, String data, String errorMessage) {
            this.state = state;
            this.data = data;
            this.errorMessage = errorMessage;
        }

        public TaskState getState() {
            return state;
        }

        public String getData() {
            return data;
        }

        public String getErrorMessage() {
            return errorMessage;
        }
    }

    /**
     * A snapshot of a task &mdash; the persisted record plus the runtime-only parent link.
     */
    public static class TaskSnapshot {
        private final TaskRecord record;
        private final String parentTaskId;

        public TaskSnapshot(TaskRecord record, String parentTaskId) {
            this.record = record;
            this.parentTaskId = parentTaskId;
        }

        public TaskRecord getRecord() {
            return record;
        }

        public String getParentTaskId() {
            return parentTaskId;
        }

        public TaskState getState() {
            return toLegacyState(record.status);
        }
    }

    /**
     * Maps the persistent {@link Status} to the legacy A2A wire vocabulary.
     */
    public static TaskState toLegacyState(Status s) {
        switch (s) {
            case PENDING:   return TaskState.SUBMITTED;
            case RUNNING:   return TaskState.WORKING;
            case COMPLETED: return TaskState.COMPLETED;
            case FAILED:    return TaskState.FAILED;
            case CANCELED:  return TaskState.CANCELLED;
            default:        throw new IllegalStateException("Unknown status: " + s);
        }
    }

    /**
     * Callback interface for task status change notifications.
     */
    @FunctionalInterface
    public interface StatusSubscriber {
        void onStatus(String taskId, String state, String data);
    }
}
