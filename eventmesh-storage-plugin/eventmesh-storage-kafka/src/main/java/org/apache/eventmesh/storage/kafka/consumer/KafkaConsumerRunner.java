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

package org.apache.eventmesh.storage.kafka.consumer;

import org.apache.eventmesh.api.EventListener;
import org.apache.eventmesh.api.EventMeshAction;
import org.apache.eventmesh.api.EventMeshAsyncConsumeContext;

import org.apache.kafka.clients.consumer.ConsumerRecords;
import org.apache.kafka.clients.consumer.KafkaConsumer;
import org.apache.kafka.common.TopicPartition;
import org.apache.kafka.common.errors.WakeupException;

import java.time.Duration;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicBoolean;

import io.cloudevents.CloudEvent;

import lombok.extern.slf4j.Slf4j;

@Slf4j
public class KafkaConsumerRunner implements Runnable {

    private final AtomicBoolean closed = new AtomicBoolean(false);
    private final AtomicBoolean running = new AtomicBoolean(false);
    private final KafkaConsumer<String, CloudEvent> consumer;
    private final ConcurrentHashMap<CloudEvent, Long> cloudEventToOffset;
    private final Object stateLock = new Object();
    private final Set<String> desiredTopics = new HashSet<>();
    private final Map<TopicPartition, Long> pendingSeeks = new HashMap<>();
    private long desiredSubscriptionVersion = 0L;
    private long appliedSubscriptionVersion = 0L;
    private volatile EventListener listener;

    public KafkaConsumerRunner(KafkaConsumer<String, CloudEvent> kafkaConsumer) {
        this.consumer = kafkaConsumer;
        this.cloudEventToOffset = new ConcurrentHashMap<>();
    }

    public void setListener(EventListener listener) {
        this.listener = listener;
    }

    public long getOffset(CloudEvent cloudEvent) {
        return cloudEventToOffset.getOrDefault(cloudEvent, 0L);
    }

    public void subscribe(String topic) {
        boolean updated;
        synchronized (stateLock) {
            updated = desiredTopics.add(topic);
            if (updated) {
                desiredSubscriptionVersion++;
                stateLock.notifyAll();
            }
        }
        if (updated && running.get()) {
            consumer.wakeup();
        }
    }

    public void unsubscribe(String topic) {
        boolean updated;
        synchronized (stateLock) {
            updated = desiredTopics.remove(topic);
            if (updated) {
                desiredSubscriptionVersion++;
                stateLock.notifyAll();
            }
        }
        if (updated && running.get()) {
            consumer.wakeup();
        }
    }

    public void seek(TopicPartition topicPartition, long offset) {
        synchronized (stateLock) {
            pendingSeeks.put(topicPartition, offset);
            stateLock.notifyAll();
        }
        if (running.get()) {
            consumer.wakeup();
        }
    }

    @Override
    public void run() {
        running.set(true);
        try {
            while (!closed.get()) {
                try {
                    if (!syncSubscriptionAndWaitForTopics()) {
                        break;
                    }
                    applyPendingSeeks();
                    ConsumerRecords<String, CloudEvent> records = consumer.poll(Duration.ofMillis(10000));
                    // Handle new records
                    records.forEach(rec -> {
                        try {
                            CloudEvent cloudEvent = rec.value();
                            String topicName = cloudEvent.getSubject();
                            EventMeshAsyncConsumeContext eventMeshAsyncConsumeContext = new EventMeshAsyncConsumeContext() {

                                @Override
                                public void commit(EventMeshAction action) {
                                    switch (action) {
                                        case CommitMessage:
                                            // update offset
                                            log.info("message commit, topic: {}, current offset:{}", topicName,
                                                rec.offset());
                                            break;
                                        case ManualAck:
                                            // update offset
                                            log.info("message ack, topic: {}, current offset:{}", topicName, rec.offset());
                                            break;
                                        case ReconsumeLater:
                                        default:
                                    }
                                }
                            };
                            cloudEventToOffset.put(cloudEvent, rec.offset());
                            EventListener currentListener = listener;
                            if (currentListener != null) {
                                currentListener.consume(cloudEvent, eventMeshAsyncConsumeContext);
                            }
                        } catch (Exception e) {
                            log.info("Error parsing cloudevents: {}", e.getMessage());
                        }
                    });
                } catch (WakeupException e) {
                    if (closed.get()) {
                        break;
                    }
                    log.debug("Kafka consumer woken up to apply pending updates");
                }
            }
        } finally {
            running.set(false);
            consumer.close();
        }
    }

    private boolean syncSubscriptionAndWaitForTopics() {
        while (!closed.get()) {
            Set<String> targetTopics = null;
            long targetVersion;
            synchronized (stateLock) {
                if (closed.get()) {
                    return false;
                }
                if (appliedSubscriptionVersion != desiredSubscriptionVersion) {
                    targetVersion = desiredSubscriptionVersion;
                    targetTopics = new HashSet<>(desiredTopics);
                } else if (desiredTopics.isEmpty()) {
                    try {
                        stateLock.wait();
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                        return false;
                    }
                    continue;
                } else {
                    targetVersion = appliedSubscriptionVersion;
                }
            }

            if (targetTopics != null) {
                if (targetTopics.isEmpty()) {
                    consumer.unsubscribe();
                } else {
                    consumer.subscribe(new ArrayList<>(targetTopics));
                }
                appliedSubscriptionVersion = targetVersion;
                if (targetTopics.isEmpty()) {
                    continue;
                }
            }

            return !closed.get();
        }
        return false;
    }

    private void applyPendingSeeks() {
        Map<TopicPartition, Long> seeks;
        synchronized (stateLock) {
            if (pendingSeeks.isEmpty()) {
                return;
            }
            seeks = new HashMap<>(pendingSeeks);
            pendingSeeks.clear();
        }
        for (Map.Entry<TopicPartition, Long> entry : seeks.entrySet()) {
            try {
                consumer.seek(entry.getKey(), entry.getValue());
            } catch (Exception e) {
                log.error("Error while seeking Kafka consumer partition {} to offset {}",
                    entry.getKey(), entry.getValue(), e);
            }
        }
    }

    // Shutdown hook which can be called from a separate thread
    public void shutdown() {
        closed.set(true);
        synchronized (stateLock) {
            stateLock.notifyAll();
        }
        consumer.wakeup();
    }
}