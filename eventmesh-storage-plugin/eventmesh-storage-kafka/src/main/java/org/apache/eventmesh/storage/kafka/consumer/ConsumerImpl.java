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

import org.apache.eventmesh.api.AbstractContext;
import org.apache.eventmesh.api.EventListener;
import org.apache.eventmesh.api.exception.StorageRuntimeException;

import org.apache.kafka.clients.consumer.ConsumerConfig;
import org.apache.kafka.clients.consumer.KafkaConsumer;
import org.apache.kafka.common.TopicPartition;
import org.apache.kafka.common.serialization.StringDeserializer;

import java.util.List;
import java.util.Properties;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicBoolean;

import io.cloudevents.CloudEvent;
import io.cloudevents.kafka.CloudEventDeserializer;

import lombok.extern.slf4j.Slf4j;

@Slf4j
public class ConsumerImpl {

    private final KafkaConsumer<String, CloudEvent> kafkaConsumer;
    private final Properties properties;
    private final AtomicBoolean started = new AtomicBoolean(false);
    private EventListener eventListener;
    private final KafkaConsumerRunner kafkaConsumerRunner;
    private final ExecutorService executorService;

    public ConsumerImpl(final Properties properties) {
        // Setting the ClassLoader to null is necessary for Kafka consumer configuration
        final ClassLoader original = Thread.currentThread().getContextClassLoader();
        Thread.currentThread().setContextClassLoader(null);

        Properties props = new Properties();
        props.put(ConsumerConfig.BOOTSTRAP_SERVERS_CONFIG, properties.getProperty(ConsumerConfig.BOOTSTRAP_SERVERS_CONFIG));
        props.put(ConsumerConfig.KEY_DESERIALIZER_CLASS_CONFIG, StringDeserializer.class);
        props.put(ConsumerConfig.VALUE_DESERIALIZER_CLASS_CONFIG, CloudEventDeserializer.class);
        props.put(ConsumerConfig.GROUP_ID_CONFIG, properties.getProperty(ConsumerConfig.GROUP_ID_CONFIG));
        props.put(ConsumerConfig.ENABLE_AUTO_COMMIT_CONFIG, "false");

        this.properties = props;
        this.kafkaConsumer = new KafkaConsumer<String, CloudEvent>(props);
        this.kafkaConsumerRunner = new KafkaConsumerRunner(this.kafkaConsumer);
        this.executorService = Executors.newSingleThreadExecutor();

        Thread.currentThread().setContextClassLoader(original);
    }

    ConsumerImpl(final Properties properties, final KafkaConsumer<String, CloudEvent> kafkaConsumer) {
        this.properties = properties;
        this.kafkaConsumer = kafkaConsumer;
        this.kafkaConsumerRunner = new KafkaConsumerRunner(this.kafkaConsumer);
        this.executorService = Executors.newSingleThreadExecutor();
    }

    public Properties attributes() {
        return properties;
    }

    public synchronized void start() {
        if (this.started.compareAndSet(false, true)) {
            executorService.submit(kafkaConsumerRunner);
        }
    }

    public synchronized void shutdown() {
        if (this.started.compareAndSet(true, false)) {
            // Shutdown the executor and wake up the consumer polling loop
            kafkaConsumerRunner.shutdown();
            executorService.shutdown();
        }
    }

    public boolean isStarted() {
        return this.started.get();
    }

    public boolean isClosed() {
        return !this.isStarted();
    }

    public KafkaConsumer<String, CloudEvent> getKafkaConsumer() {
        return kafkaConsumer;
    }

    public synchronized void subscribe(String topic) {
        if (topic == null || topic.trim().isEmpty()) {
            throw new StorageRuntimeException(
                String.format("Kafka consumer can't attach to %s.", topic));
        }
        try {
            this.kafkaConsumerRunner.subscribe(topic);
        } catch (Exception e) {
            log.error("Error while subscribing the Kafka consumer to topic: ", e);
            throw new StorageRuntimeException(
                String.format("Kafka consumer can't attach to %s.", topic), e);
        }
    }

    public synchronized void unsubscribe(String topic) {
        try {
            this.kafkaConsumerRunner.unsubscribe(topic);
        } catch (Exception e) {
            log.error("Error while unsubscribing the Kafka consumer: ", e);
            throw new StorageRuntimeException(String.format("kafka push consumer fails to unsubscribe topic: %s", topic), e);
        }
    }

    public void updateOffset(List<CloudEvent> cloudEvents, AbstractContext context) {
        if (cloudEvents == null || cloudEvents.isEmpty()) {
            return;
        }
        Long maxOffset = cloudEvents.stream().map(cloudEvent -> this.kafkaConsumerRunner.getOffset(cloudEvent)).max(Long::compare).get();
        cloudEvents.forEach(cloudEvent -> this.updateOffset(cloudEvent.getSubject(), maxOffset));
    }

    public void updateOffset(String topicName, long offset) {
        this.kafkaConsumerRunner.seek(new TopicPartition(topicName, 1), offset);
    }

    public void registerEventListener(EventListener listener) {
        this.eventListener = listener;
        this.kafkaConsumerRunner.setListener(this.eventListener);
    }
}
