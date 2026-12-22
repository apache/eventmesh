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

package org.apache.eventmesh.storage.kafka.storage;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.mockito.ArgumentMatchers.any;
import static org.mockito.ArgumentMatchers.anyString;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.when;

import org.apache.eventmesh.common.wire.EventMeshFrame;

import org.apache.kafka.clients.consumer.ConsumerRecord;
import org.apache.kafka.clients.consumer.ConsumerRecords;
import org.apache.kafka.clients.consumer.KafkaConsumer;
import org.apache.kafka.common.PartitionInfo;
import org.apache.kafka.common.TopicPartition;

import java.lang.reflect.Field;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.Set;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.BlockingQueue;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/**
 * #5486: the shared Kafka consumer serves every polled topic; one {@code consumer.poll} fetch
 * returns records for all of them and the extras sit in {@code pendingByTopic}. A later
 * pair's {@code poll(topic, partition, ...)} must serve those buffered frames IMMEDIATELY and
 * block on {@code consumer.poll} only when nothing is buffered for that pair — otherwise, at
 * low traffic, a record buffered while the pull loop was blocked on topic A waits behind up
 * to (N-1) full poll timeouts (one per pair visited before its own).
 *
 * <p>The consumer is a Mockito mock (KafkaProducer/KafkaConsumer connect lazily, so init()
 * with an unreachable bootstrap succeeds); each {@code poll} returns one pre-loaded batch
 * from a queue and records the timeout it was asked to block for.</p>
 */
class KafkaSharedConsumerPollLatencyTest {

    @TempDir
    Path tempDir;

    private KafkaMeshStoragePlugin plugin;
    private KafkaConsumer<byte[], byte[]> consumer;
    private final List<Duration> pollTimeouts = new ArrayList<>();
    private final BlockingQueue<ConsumerRecords<byte[], byte[]>> nextPollResults = new ArrayBlockingQueue<>(16);

    @BeforeEach
    @SuppressWarnings("unchecked")
    void setUp() throws Exception {
        plugin = new KafkaMeshStoragePlugin();
        Properties props = new Properties();
        props.setProperty("namesrvAddr", "localhost:1"); // unreachable is fine: clients connect lazily
        props.setProperty("eventmesh.offset.path", tempDir.toString());
        plugin.init(props);

        consumer = mock(KafkaConsumer.class);
        when(consumer.partitionsFor(anyString())).thenAnswer(inv -> {
            String topic = inv.getArgument(0);
            return List.of(
                new PartitionInfo(topic, 0, null, new org.apache.kafka.common.Node[0], new org.apache.kafka.common.Node[0]),
                new PartitionInfo(topic, 1, null, new org.apache.kafka.common.Node[0], new org.apache.kafka.common.Node[0]));
        });
        when(consumer.poll(any(Duration.class))).thenAnswer(inv -> {
            pollTimeouts.add((Duration) inv.getArgument(0));
            ConsumerRecords<byte[], byte[]> next = nextPollResults.poll();
            return next != null ? next : ConsumerRecords.empty();
        });
        inject(consumer, "consumer");
    }

    @AfterEach
    void tearDown() {
        plugin.shutdown(); // persists offsets into tempDir; mock consumer close() is a no-op
    }

    private void inject(Object value, String fieldName) throws Exception {
        Field f = KafkaMeshStoragePlugin.class.getDeclaredField(fieldName);
        f.setAccessible(true);
        f.set(plugin, value);
    }

    /** Assign every topic (first poll per topic runs the lazy assign branch) with empty fetches. */
    private void warmUp(String... topics) {
        for (String t : topics) {
            plugin.poll(t, -1, -1, 10, 1L);
        }
    }

    private static ConsumerRecord<byte[], byte[]> rec(String topic, int partition, long offset, String id) {
        byte[] body = EventMeshFrame.event(Map.of("id", id), ("data-" + id).getBytes(StandardCharsets.UTF_8)).encode();
        return new ConsumerRecord<>(topic, partition, offset, null, body);
    }

    private static ConsumerRecords<byte[], byte[]> fetch(ConsumerRecord<byte[], byte[]>... records) {
        Map<TopicPartition, List<ConsumerRecord<byte[], byte[]>>> byPartition = new HashMap<>();
        for (ConsumerRecord<byte[], byte[]> r : records) {
            byPartition.computeIfAbsent(new TopicPartition(r.topic(), r.partition()), k -> new ArrayList<>()).add(r);
        }
        return new ConsumerRecords<>(byPartition);
    }

    @SuppressWarnings("unchecked")
    private Long trackedOffset(String topic, int partition) throws Exception {
        Field f = KafkaMeshStoragePlugin.class.getDeclaredField("pullOffsets");
        f.setAccessible(true);
        Map<String, Map<Integer, Long>> offsets = (Map<String, Map<Integer, Long>>) f.get(plugin);
        Map<Integer, Long> topicOffsets = offsets.get(topic);
        return topicOffsets == null ? null : topicOffsets.get(partition);
    }

    @Test
    void bufferedFramesForLaterTopicsReturnWithoutAnotherBlockingPoll() {
        warmUp("topic-a", "topic-b", "topic-c");
        int warmUpPolls = pollTimeouts.size();
        assertEquals(3, warmUpPolls);

        // One shared fetch returns one record for EACH of the three topics (the scenario the
        // issue describes: a record for C arrives while the loop is blocked on A).
        nextPollResults.add(fetch(
            rec("topic-a", 0, 0, "a-1"),
            rec("topic-b", 0, 0, "b-1"),
            rec("topic-c", 0, 0, "c-1")));

        List<EventMeshFrame> a = plugin.poll("topic-a", -1, -1, 10, 5_000L);
        assertEquals(1, a.size());
        assertEquals("a-1", a.get(0).attributes().get("id"));
        assertEquals(warmUpPolls + 1, pollTimeouts.size(), "exactly one blocking poll so far");

        // topic-b and topic-c's records were buffered by topic-a's poll: their poll() calls
        // must return the buffered frames immediately, WITHOUT another blocking consumer.poll.
        List<EventMeshFrame> b = plugin.poll("topic-b", -1, -1, 10, 5_000L);
        assertEquals(1, b.size());
        assertEquals("b-1", b.get(0).attributes().get("id"));

        List<EventMeshFrame> c = plugin.poll("topic-c", -1, -1, 10, 5_000L);
        assertEquals(1, c.size());
        assertEquals("c-1", c.get(0).attributes().get("id"));

        assertEquals(warmUpPolls + 1, pollTimeouts.size(),
            "buffered pairs must not block on another consumer.poll (#5486: (N-1) x pollTimeout added latency)");
    }

    @Test
    void perPartitionPollAlsoServesBufferedFramesWithoutBlocking() {
        warmUp("topic-a"); // assigns partitions 0 and 1
        final int warmUpPolls = pollTimeouts.size();

        // One shared fetch returns one record for each partition of topic-a.
        nextPollResults.add(fetch(
            rec("topic-a", 0, 0, "p0-1"),
            rec("topic-a", 1, 0, "p1-1")));

        List<EventMeshFrame> p0 = plugin.poll("topic-a", 0, -1, 10, 5_000L);
        assertEquals(1, p0.size());
        assertEquals("p0-1", p0.get(0).attributes().get("id"));
        assertEquals(warmUpPolls + 1, pollTimeouts.size());

        // Partition 1's record is already buffered — the pull loop's second per-partition
        // call must not block behind another full-timeout consumer.poll.
        List<EventMeshFrame> p1 = plugin.poll("topic-a", 1, -1, 10, 5_000L);
        assertEquals(1, p1.size());
        assertEquals("p1-1", p1.get(0).attributes().get("id"));
        assertEquals(warmUpPolls + 1, pollTimeouts.size(),
            "per-partition buffered frames must be served without another consumer.poll");
    }

    @Test
    void emptyBufferStillBlocksOnConsumerPollForTheFullTimeout() {
        warmUp("topic-a");
        List<EventMeshFrame> out = plugin.poll("topic-a", -1, -1, 10, 5_000L);
        assertEquals(0, out.size(), "nothing fetched, nothing buffered");
        assertEquals(Duration.ofMillis(5_000L),
            pollTimeouts.get(pollTimeouts.size() - 1),
            "an empty buffer must still block for the caller's timeout");
    }

    @Test
    void wholeTopicDrainStillEmptiesEveryPartitionRoundRobin() {
        warmUp("topic-a");
        nextPollResults.add(fetch(
            rec("topic-a", 0, 0, "p0-1"), rec("topic-a", 0, 1, "p0-2"),
            rec("topic-a", 1, 0, "p1-1"), rec("topic-a", 1, 1, "p1-2")));

        List<EventMeshFrame> out = plugin.poll("topic-a", -1, -1, 100, 5_000L);
        assertEquals(4, out.size(), "every buffered frame is handed to the caller");

        // Round-robin across partitions: the first two drained frames come from different
        // partitions, so one busy partition cannot starve the others.
        Set<String> firstTwoPartitions = new HashSet<>();
        firstTwoPartitions.add(out.get(0).attributes().get("emmqpartition"));
        firstTwoPartitions.add(out.get(1).attributes().get("emmqpartition"));
        assertEquals(2, firstTwoPartitions.size(), "first two frames must come from different partitions");

        // And the drain left nothing behind: the next call must fall through to a blocking poll.
        int before = pollTimeouts.size();
        List<EventMeshFrame> again = plugin.poll("topic-a", -1, -1, 100, 5_000L);
        assertEquals(0, again.size());
        assertEquals(before + 1, pollTimeouts.size(), "fully-drained buffer falls back to a blocking poll");
    }

    @Test
    void prefetchedSuffixDoesNotAdvanceRestartCursor() throws Exception {
        warmUp("topic-a");
        nextPollResults.add(fetch(
            rec("topic-a", 0, 10, "a-10"),
            rec("topic-a", 0, 11, "a-11"),
            rec("topic-a", 0, 12, "a-12")));

        List<EventMeshFrame> first = plugin.poll("topic-a", 0, -1, 1, 5_000L);
        assertEquals(List.of("a-10"), first.stream().map(f -> f.attributes().get("id")).toList());
        assertEquals(10L, trackedOffset("topic-a", 0));

        List<EventMeshFrame> second = plugin.poll("topic-a", 0, -1, 10, 0L);
        assertEquals(List.of("a-11", "a-12"),
            second.stream().map(f -> f.attributes().get("id")).toList());
        assertEquals(12L, trackedOffset("topic-a", 0));
    }
}
