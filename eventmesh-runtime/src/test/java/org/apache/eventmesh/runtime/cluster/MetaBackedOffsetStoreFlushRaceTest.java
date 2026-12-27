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

package org.apache.eventmesh.runtime.cluster;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.apache.eventmesh.runtime.meta.MetaListener;
import org.apache.eventmesh.runtime.meta.MetaStore;
import org.apache.eventmesh.runtime.offset.InMemoryOffsetStore;

import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;

import org.junit.jupiter.api.Test;

/**
 * The flush path must not lose a dirty mark written concurrently with the flush.
 *
 * <p>{@code flushDirty} reads the dirty entry, writes it to Meta, then clears the entry. A
 * {@code writeOffset} landing between the read and the clear replaces the entry with a newer
 * offset; clearing the entry unconditionally would drop that newer value's dirty mark, leaving
 * Meta at the older offset until the next write to the same key.</p>
 */
class MetaBackedOffsetStoreFlushRaceTest {

    /** Meta that blocks inside put() until released, so the race window is deterministic. */
    private static final class BlockingMetaStore implements MetaStore {
        private final InMemoryMetaStore delegate = new InMemoryMetaStore();
        private final CountDownLatch enteredPut = new CountDownLatch(1);
        private final CountDownLatch releasePut = new CountDownLatch(1);

        @Override
        public void put(String key, String value) {
            enteredPut.countDown();
            try {
                releasePut.await(10, TimeUnit.SECONDS);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
            delegate.put(key, value);
        }

        @Override
        public void watch(String prefix, MetaListener listener) {
            delegate.watch(prefix, listener);
        }

        @Override
        public boolean putIfAbsent(String key, String value) {
            return delegate.putIfAbsent(key, value);
        }

        @Override
        public String get(String key) {
            return delegate.get(key);
        }

        @Override
        public Map<String, String> getWithPrefix(String prefix) {
            return delegate.getWithPrefix(prefix);
        }

        @Override
        public boolean delete(String key) {
            return delegate.delete(key);
        }

        @Override
        public boolean tryAcquire(String key, String expectedOldValue, String newValue) {
            return delegate.tryAcquire(key, expectedOldValue, newValue);
        }
    }

    @Test
    void concurrentWriteDuringFlushKeepsTheNewerOffsetDirty() throws Exception {
        BlockingMetaStore meta = new BlockingMetaStore();
        InMemoryOffsetStore local = new InMemoryOffsetStore();
        // Long interval: the scheduler must not race the test; flush() below drives the cycle.
        MetaBackedOffsetStore store = new MetaBackedOffsetStore(local, meta, TimeUnit.HOURS.toMillis(1));
        try {
            assertTrue(store.writeOffset("orders", "c-1", 0, 100L));

            Thread flusher = new Thread(store::flush, "flush-under-test");
            flusher.start();

            // The flusher has read dirty=100 and is now parked inside meta.put().
            assertTrue(meta.enteredPut.await(10, TimeUnit.SECONDS), "flusher never reached meta.put");

            // A newer offset lands while the flush of the older one is still in flight.
            assertTrue(store.writeOffset("orders", "c-1", 0, 200L));

            meta.releasePut.countDown();
            flusher.join(10_000);
            assertTrue(!flusher.isAlive(), "flush did not finish");

            // The newer offset must still be pending; a second flush pushes it to Meta.
            store.flush();

            assertEquals("200", meta.get("/em/offsets/orders#c-1#0"),
                "Meta must hold the newest offset, not the stale one the flush carried");
        } finally {
            store.close();
        }
    }
}
