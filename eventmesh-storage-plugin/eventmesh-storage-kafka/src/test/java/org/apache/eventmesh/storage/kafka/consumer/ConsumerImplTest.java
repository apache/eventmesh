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

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.mockito.ArgumentMatchers.any;
import static org.mockito.ArgumentMatchers.anyCollection;
import static org.mockito.ArgumentMatchers.anyLong;
import static org.mockito.Mockito.doAnswer;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.when;

import org.apache.eventmesh.api.exception.StorageRuntimeException;

import org.apache.kafka.clients.consumer.ConsumerRecords;
import org.apache.kafka.clients.consumer.KafkaConsumer;
import org.apache.kafka.common.TopicPartition;
import org.apache.kafka.common.errors.WakeupException;

import java.time.Duration;
import java.util.Arrays;
import java.util.Collection;
import java.util.Collections;
import java.util.ConcurrentModificationException;
import java.util.HashSet;
import java.util.Map;
import java.util.Properties;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

import org.junit.jupiter.api.Test;

import io.cloudevents.CloudEvent;

public class ConsumerImplTest {

    /**
     * Builds a Mockito-backed {@link KafkaConsumer} that enforces Kafka's single-threaded
     * {@code acquire()/release()} guard (throwing {@link ConcurrentModificationException} on
     * concurrent multi-threaded access) and simulates blocking {@code poll()} + {@code wakeup()}.
     */
    private static class ThreadSafeGuardedKafkaConsumer {

        private final KafkaConsumer<String, CloudEvent> mockConsumer;
        private final AtomicReference<Thread> activeThread = new AtomicReference<>();
        private final AtomicReference<Throwable> multiThreadError = new AtomicReference<>();
        private final Set<Thread> consumerCallerThreads = ConcurrentHashMap.newKeySet();

        private final Object pollLock = new Object();
        private final AtomicBoolean wakeupPending = new AtomicBoolean(false);
        private final AtomicBoolean closed = new AtomicBoolean(false);

        private final Set<String> subscribedTopics = ConcurrentHashMap.newKeySet();
        private final Map<TopicPartition, Long> soughtOffsets = new ConcurrentHashMap<>();

        private volatile CountDownLatch pollEnteredLatch = new CountDownLatch(1);
        private volatile CountDownLatch subscribeAppliedLatch = new CountDownLatch(1);
        private volatile CountDownLatch unsubscribeAppliedLatch = new CountDownLatch(1);
        private volatile CountDownLatch seekAppliedLatch = new CountDownLatch(1);
        private final CountDownLatch closeLatch = new CountDownLatch(1);
        private final AtomicInteger pollCount = new AtomicInteger(0);
        private final AtomicInteger unsubscribeCount = new AtomicInteger(0);
        private final AtomicBoolean failFirstUnsubscribeWithWakeup = new AtomicBoolean(false);

        @SuppressWarnings("unchecked")
        ThreadSafeGuardedKafkaConsumer() {
            this.mockConsumer = mock(KafkaConsumer.class);

            doAnswer(invocation -> {
                acquire();
                try {
                    Collection<String> topics = invocation.getArgument(0);
                    subscribedTopics.clear();
                    if (topics != null) {
                        subscribedTopics.addAll(topics);
                    }
                    subscribeAppliedLatch.countDown();
                    return null;
                } finally {
                    release();
                }
            }).when(mockConsumer).subscribe(anyCollection());

            doAnswer(invocation -> {
                acquire();
                try {
                    if (failFirstUnsubscribeWithWakeup.compareAndSet(true, false)) {
                        wakeupPending.set(false);
                        throw new WakeupException();
                    }
                    subscribedTopics.clear();
                    unsubscribeCount.incrementAndGet();
                    unsubscribeAppliedLatch.countDown();
                    return null;
                } finally {
                    release();
                }
            }).when(mockConsumer).unsubscribe();

            when(mockConsumer.subscription()).thenAnswer(invocation -> {
                acquire();
                try {
                    return Collections.unmodifiableSet(new HashSet<>(subscribedTopics));
                } finally {
                    release();
                }
            });

            when(mockConsumer.poll(any(Duration.class))).thenAnswer(invocation -> {
                acquire();
                try {
                    if (subscribedTopics.isEmpty()) {
                        throw new IllegalStateException("Consumer is not subscribed to any topics or assigned any partitions");
                    }
                    Duration timeout = invocation.getArgument(0);
                    long deadlineNanos = System.nanoTime() + timeout.toNanos();
                    synchronized (pollLock) {
                        pollCount.incrementAndGet();
                        pollEnteredLatch.countDown();
                        while (!wakeupPending.get() && !closed.get()) {
                            long remainingMs = TimeUnit.NANOSECONDS.toMillis(deadlineNanos - System.nanoTime());
                            if (remainingMs <= 0) {
                                break;
                            }
                            try {
                                pollLock.wait(remainingMs);
                            } catch (InterruptedException e) {
                                Thread.currentThread().interrupt();
                                break;
                            }
                        }
                        if (wakeupPending.compareAndSet(true, false)) {
                            throw new WakeupException();
                        }
                    }
                    return ConsumerRecords.empty();
                } finally {
                    release();
                }
            });

            doAnswer(invocation -> {
                acquire();
                try {
                    TopicPartition tp = invocation.getArgument(0);
                    long offset = invocation.getArgument(1);
                    soughtOffsets.put(tp, offset);
                    seekAppliedLatch.countDown();
                    return null;
                } finally {
                    release();
                }
            }).when(mockConsumer).seek(any(TopicPartition.class), anyLong());

            doAnswer(invocation -> {
                // wakeup() is the ONLY thread-safe method on KafkaConsumer
                synchronized (pollLock) {
                    wakeupPending.set(true);
                    pollLock.notifyAll();
                }
                return null;
            }).when(mockConsumer).wakeup();

            doAnswer(invocation -> {
                acquire();
                try {
                    closed.set(true);
                    synchronized (pollLock) {
                        pollLock.notifyAll();
                    }
                    closeLatch.countDown();
                    return null;
                } finally {
                    release();
                }
            }).when(mockConsumer).close();
        }

        private void acquire() {
            Thread current = Thread.currentThread();
            if (current != activeThread.get() && !activeThread.compareAndSet(null, current)) {
                Thread other = activeThread.get();
                ConcurrentModificationException cme = new ConcurrentModificationException(
                    "KafkaConsumer is not safe for multi-threaded access. currentThread(name: " + current.getName()
                        + ") otherThread(name: " + (other != null ? other.getName() : "unknown") + ")");
                multiThreadError.compareAndSet(null, cme);
                throw cme;
            }
            consumerCallerThreads.add(current);
        }

        private void release() {
            activeThread.set(null);
        }

        void resetPollEnteredLatch() {
            pollEnteredLatch = new CountDownLatch(1);
        }

        void resetSubscribeAppliedLatch() {
            subscribeAppliedLatch = new CountDownLatch(1);
        }

        void resetUnsubscribeAppliedLatch() {
            unsubscribeAppliedLatch = new CountDownLatch(1);
        }
    }

    @Test
    public void testUnsubscribeWhilePollingDoesNotThrowConcurrentModificationException() throws Exception {
        ThreadSafeGuardedKafkaConsumer guarded = new ThreadSafeGuardedKafkaConsumer();
        ConsumerImpl consumerImpl = new ConsumerImpl(new Properties(), guarded.mockConsumer);

        try {
            consumerImpl.subscribe("topic-a");
            consumerImpl.subscribe("topic-b");
            consumerImpl.start();

            assertTrue(guarded.pollEnteredLatch.await(5, TimeUnit.SECONDS), "Runner should enter poll()");
            assertEquals(new HashSet<>(Arrays.asList("topic-a", "topic-b")), guarded.subscribedTopics);

            // Unsubscribe one of two topics from an external thread while poll() is blocking
            guarded.resetSubscribeAppliedLatch();
            guarded.resetPollEnteredLatch();
            consumerImpl.unsubscribe("topic-a");

            assertTrue(guarded.subscribeAppliedLatch.await(5, TimeUnit.SECONDS), "Runner should apply remaining topics");
            assertEquals(Collections.singleton("topic-b"), guarded.subscribedTopics);
            assertTrue(guarded.pollEnteredLatch.await(5, TimeUnit.SECONDS), "Runner should resume polling remaining topic");

            // Unsubscribe the last topic from an external thread while poll() is blocking
            guarded.resetUnsubscribeAppliedLatch();
            consumerImpl.unsubscribe("topic-b");

            assertTrue(guarded.unsubscribeAppliedLatch.await(5, TimeUnit.SECONDS), "Runner should call consumer.unsubscribe()");
            assertTrue(guarded.subscribedTopics.isEmpty(), "Subscribed topics should be empty after unsubscribing last topic");

            // Re-subscribe a new topic and verify runner wakes from idle wait and resumes polling
            guarded.resetSubscribeAppliedLatch();
            guarded.resetPollEnteredLatch();
            consumerImpl.subscribe("topic-c");

            assertTrue(guarded.subscribeAppliedLatch.await(5, TimeUnit.SECONDS), "Runner should apply newly subscribed topic");
            assertEquals(Collections.singleton("topic-c"), guarded.subscribedTopics);
            assertTrue(guarded.pollEnteredLatch.await(5, TimeUnit.SECONDS), "Runner should resume polling after re-subscribe");

            assertEquals(null, guarded.multiThreadError.get(), "No ConcurrentModificationException should occur");
            assertEquals(1, guarded.consumerCallerThreads.size(),
                "All KafkaConsumer methods (except wakeup) must run on a single thread");
        } finally {
            consumerImpl.shutdown();
            assertTrue(guarded.closeLatch.await(5, TimeUnit.SECONDS), "Consumer should close on shutdown");
        }
    }

    @Test
    public void testSubscribeWhilePollingDoesNotThrowConcurrentModificationException() throws Exception {
        ThreadSafeGuardedKafkaConsumer guarded = new ThreadSafeGuardedKafkaConsumer();
        ConsumerImpl consumerImpl = new ConsumerImpl(new Properties(), guarded.mockConsumer);

        try {
            consumerImpl.subscribe("topic-a");
            consumerImpl.start();

            assertTrue(guarded.pollEnteredLatch.await(5, TimeUnit.SECONDS), "Runner should enter poll()");

            guarded.resetSubscribeAppliedLatch();
            guarded.resetPollEnteredLatch();
            consumerImpl.subscribe("topic-b");

            assertTrue(guarded.subscribeAppliedLatch.await(5, TimeUnit.SECONDS), "Runner should apply added topic");
            assertEquals(new HashSet<>(Arrays.asList("topic-a", "topic-b")), guarded.subscribedTopics);
            assertTrue(guarded.pollEnteredLatch.await(5, TimeUnit.SECONDS), "Runner should resume polling");

            assertEquals(null, guarded.multiThreadError.get(), "No ConcurrentModificationException should occur");
            assertEquals(1, guarded.consumerCallerThreads.size(),
                "All KafkaConsumer methods (except wakeup) must run on a single thread");
        } finally {
            consumerImpl.shutdown();
            assertTrue(guarded.closeLatch.await(5, TimeUnit.SECONDS), "Consumer should close on shutdown");
        }
    }

    @Test
    public void testUnsubscribeFollowedImmediatelyByShutdown() throws Exception {
        ThreadSafeGuardedKafkaConsumer guarded = new ThreadSafeGuardedKafkaConsumer();
        ConsumerImpl consumerImpl = new ConsumerImpl(new Properties(), guarded.mockConsumer);

        consumerImpl.subscribe("topic-a");
        consumerImpl.start();
        assertTrue(guarded.pollEnteredLatch.await(5, TimeUnit.SECONDS), "Runner should enter poll()");

        // Mirrors ClientSessionGroupMapping.cleanClientGroupWrapperByCloseSub: unsubscribe then shutdown
        consumerImpl.unsubscribe("topic-a");
        consumerImpl.shutdown();

        assertTrue(guarded.closeLatch.await(5, TimeUnit.SECONDS), "Consumer should close cleanly");
        assertTrue(consumerImpl.isClosed());
        assertFalse(consumerImpl.isStarted());
        assertEquals(null, guarded.multiThreadError.get(), "No ConcurrentModificationException should occur");
        assertEquals(1, guarded.consumerCallerThreads.size(),
            "All KafkaConsumer methods (except wakeup) must run on a single thread");
    }

    @Test
    public void testUpdateOffsetWhilePollingDoesNotThrowConcurrentModificationException() throws Exception {
        ThreadSafeGuardedKafkaConsumer guarded = new ThreadSafeGuardedKafkaConsumer();
        ConsumerImpl consumerImpl = new ConsumerImpl(new Properties(), guarded.mockConsumer);

        try {
            consumerImpl.subscribe("topic-a");
            consumerImpl.start();
            assertTrue(guarded.pollEnteredLatch.await(5, TimeUnit.SECONDS), "Runner should enter poll()");

            consumerImpl.updateOffset("topic-a", 42L);

            assertTrue(guarded.seekAppliedLatch.await(5, TimeUnit.SECONDS), "Runner should apply pending seek");
            assertEquals(Long.valueOf(42L), guarded.soughtOffsets.get(new TopicPartition("topic-a", 1)));
            assertEquals(null, guarded.multiThreadError.get(), "No ConcurrentModificationException should occur");
            assertEquals(1, guarded.consumerCallerThreads.size(),
                "All KafkaConsumer methods (except wakeup) must run on a single thread");
        } finally {
            consumerImpl.shutdown();
            assertTrue(guarded.closeLatch.await(5, TimeUnit.SECONDS), "Consumer should close on shutdown");
        }
    }

    @Test
    public void testUnsubscribeRetriesWhenWakeupExceptionInterruptsUnsubscribe() throws Exception {
        ThreadSafeGuardedKafkaConsumer guarded = new ThreadSafeGuardedKafkaConsumer();
        guarded.failFirstUnsubscribeWithWakeup.set(true);
        ConsumerImpl consumerImpl = new ConsumerImpl(new Properties(), guarded.mockConsumer);

        try {
            consumerImpl.subscribe("topic-a");
            consumerImpl.start();
            assertTrue(guarded.pollEnteredLatch.await(5, TimeUnit.SECONDS), "Runner should enter poll()");

            guarded.resetUnsubscribeAppliedLatch();
            consumerImpl.unsubscribe("topic-a");

            assertTrue(guarded.unsubscribeAppliedLatch.await(5, TimeUnit.SECONDS),
                "Runner should retry unsubscribe() if first attempt throws WakeupException");
            assertTrue(guarded.subscribedTopics.isEmpty());
            assertEquals(1, guarded.unsubscribeCount.get());
            assertEquals(null, guarded.multiThreadError.get());
        } finally {
            consumerImpl.shutdown();
            assertTrue(guarded.closeLatch.await(5, TimeUnit.SECONDS), "Consumer should close on shutdown");
        }
    }

    @Test
    public void testSubscribeInvalidTopicThrowsStorageRuntimeException() {
        ThreadSafeGuardedKafkaConsumer guarded = new ThreadSafeGuardedKafkaConsumer();
        ConsumerImpl consumerImpl = new ConsumerImpl(new Properties(), guarded.mockConsumer);

        assertThrows(StorageRuntimeException.class, () -> consumerImpl.subscribe(null));
        assertThrows(StorageRuntimeException.class, () -> consumerImpl.subscribe("   "));
    }
}
