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

package org.apache.eventmesh.connector.kafka.sink;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.connector.kafka.source.KafkaSourceConnector;

import org.apache.kafka.clients.consumer.ConsumerRecord;
import org.apache.kafka.clients.consumer.MockConsumer;
import org.apache.kafka.clients.consumer.OffsetResetStrategy;
import org.apache.kafka.clients.producer.MockProducer;
import org.apache.kafka.clients.producer.ProducerRecord;
import org.apache.kafka.common.TopicPartition;
import org.apache.kafka.common.serialization.ByteArraySerializer;
import org.apache.kafka.common.serialization.StringSerializer;

import java.lang.reflect.Field;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.Set;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

class KafkaSinkConnectorTest {

    @Test
    void sourceCommitsOnlyPublishedOffsetsAndSeeksBackBeforePolling() throws Exception {
        var first = new TopicPartition("input", 0);
        var second = new TopicPartition("input", 1);
        var consumer = new MockConsumer<String, byte[]>(OffsetResetStrategy.EARLIEST);
        consumer.assign(List.of(first, second));
        consumer.updateBeginningOffsets(Map.of(first, 10L, second, 20L));
        var source = new KafkaSourceConnector();
        assertEquals(KafkaSourceConnector.CheckpointMode.CONNECTOR_NATIVE, source.checkpointMode());
        source.init("unused", "input", "group");
        setField(source, "consumer", consumer);
        consumer.addRecord(new ConsumerRecord<>("input", 0, 10, "a", new byte[0]));
        consumer.addRecord(new ConsumerRecord<>("input", 0, 11, "b", new byte[0]));
        consumer.addRecord(new ConsumerRecord<>("input", 1, 20, "c", new byte[0]));
        List<CloudEvent> batch = source.poll();
        assertEquals(3, batch.size());
        int accepted = batch.get(0).getId().equals("input-0-10") ? 0 : 1;
        source.commit(batch.get(accepted));
        var committed = consumer.committed(Set.of(first, second));
        assertEquals(11L, committed.get(first).offset());
        assertEquals(accepted == 0 ? null : 21L, committed.get(second) == null ? null : committed.get(second).offset());
        source.poll();
        assertEquals(11L, consumer.position(first));
        assertEquals(accepted == 0 ? 20L : 21L, consumer.position(second));
        consumer.addRecord(new ConsumerRecord<>("input", 0, 11, "b", new byte[0]));
        assertEquals(1, source.poll().size());
        source.poll();
        assertEquals(11L, consumer.position(first));
    }

    /**
     * put() translates a CloudEvent (subject, id, data) into a ProducerRecord with the right
     * topic / key / value. Uses Kafka's in-process MockProducer so we don't need a broker.
     */
    @Test
    void putSendsRecordsToMockProducer() throws Exception {
        KafkaSinkConnector sink = new KafkaSinkConnector();
        // Don't call init(): it builds a real KafkaProducer which would try to resolve the
        // bootstrap servers. Set the target topic directly so put() can fall back when an event
        // has no subject.
        setField(sink, "targetTopic", "default-topic");
        MockProducer<String, byte[]> mock = new MockProducer<>(true, new StringSerializer(), new ByteArraySerializer());
        setField(sink, "producer", mock);

        sink.put(Arrays.asList(eventWithSubject("alpha", "topic-A"), eventNoSubject("beta")));
        sink.commit(Collections.emptyList());

        List<ProducerRecord<String, byte[]>> records = mock.history();
        assertEquals(2, records.size());

        ProducerRecord<String, byte[]> r0 = records.get(0);
        assertEquals("topic-A", r0.topic(), "event subject overrides default topic");
        assertEquals("alpha", r0.key());
        assertNotNull(r0.value());

        ProducerRecord<String, byte[]> r1 = records.get(1);
        assertEquals("default-topic", r1.topic(), "no subject → default target topic");
        assertEquals("beta", r1.key());
        assertEquals(12, r1.value().length, "non-null data → payload bytes");
    }

    @Test
    void failedSendRejectsOnlyItsBatch() throws Exception {
        KafkaSinkConnector sink = new KafkaSinkConnector();
        MockProducer<String, byte[]> producer = new MockProducer<>(false, new StringSerializer(), new ByteArraySerializer());
        setField(sink, "producer", producer);
        setField(sink, "targetTopic", "orders");
        List<CloudEvent> batch = List.of(eventNoSubject("one"), eventNoSubject("two"));
        sink.put(batch);
        assertTrue(producer.completeNext());
        IllegalStateException failure = new IllegalStateException("timeout");
        assertTrue(producer.errorNext(failure));
        assertEquals(failure, assertThrows(IllegalStateException.class, () -> sink.commit(batch)).getCause());
        sink.put(batch);
        sink.commit(batch);
        assertEquals(4, producer.history().size());
    }

    private static void setField(Object target, String name, Object value) throws Exception {
        Field f = target.getClass().getDeclaredField(name);
        f.setAccessible(true);
        f.set(target, value);
    }

    private static CloudEvent eventWithSubject(String id, String subject) {
        return CloudEventBuilder.v1()
            .withId(id)
            .withSource(URI.create("test"))
            .withType("kafka.sink.test")
            .withSubject(subject)
            .withDataContentType("text/plain")
            .withData(("payload-" + id).getBytes(StandardCharsets.UTF_8))
            .build();
    }

    private static CloudEvent eventNoSubject(String id) {
        return CloudEventBuilder.v1()
            .withId(id)
            .withSource(URI.create("test"))
            .withType("kafka.sink.test")
            .withDataContentType("text/plain")
            .withData(("payload-" + id).getBytes(StandardCharsets.UTF_8))
            .build();
    }
}
