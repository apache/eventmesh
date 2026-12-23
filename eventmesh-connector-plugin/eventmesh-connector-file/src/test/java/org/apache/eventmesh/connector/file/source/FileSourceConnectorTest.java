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

package org.apache.eventmesh.connector.file.source;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.BufferedWriter;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Properties;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import io.cloudevents.CloudEvent;

class FileSourceConnectorTest {

    @Test
    void retriesUncommittedLinesBeforeAdvancingToTheNextBatch(@TempDir Path tmp) throws IOException {
        Path file = tmp.resolve("source.txt");
        Files.write(file, java.util.stream.IntStream.rangeClosed(1, 101).mapToObj(String::valueOf).toList());
        Properties props = new Properties();
        props.setProperty("connector.filePath", file.toString());
        FileSourceConnector source = new FileSourceConnector();
        assertEquals(FileSourceConnector.CheckpointMode.RUNTIME_RESUME, source.checkpointMode());
        source.init(props);
        try {
            List<CloudEvent> batch = source.poll();
            assertEquals(100, batch.size());
            assertEquals(batch, source.poll());
            source.commit(batch.get(0));
            List<CloudEvent> retry = source.poll();
            assertEquals(batch.subList(1, 100), retry);
            source.commit(retry.get(98));
            CloudEvent last = source.poll().get(0);
            assertEquals("101", last.getExtension(FileSourceConnector.EXT_LINE_NUMBER));
            source.resume(batch.get(0).getId());
            assertEquals(100, source.poll().size());
        } finally {
            source.closeReaderQuietly();
        }
    }

    /**
     * Three lines in the source file → first poll() returns 3 CloudEvents.
     */
    @Test
    void pollReadsLinesAsCloudEvents(@TempDir Path tmp) throws IOException {
        Path file = tmp.resolve("source.txt");
        try (BufferedWriter w = Files.newBufferedWriter(file, StandardCharsets.UTF_8)) {
            w.write("alpha");
            w.newLine();
            w.write("beta");
            w.newLine();
            w.write("gamma");
        }

        FileSourceConnector connector = new FileSourceConnector();
        Properties props = new Properties();
        props.setProperty("connector.filePath", file.toAbsolutePath().toString());
        connector.init(props);
        try {
            List<CloudEvent> batch = connector.poll();

            assertEquals(3, batch.size(), "all three lines poll into the batch");
            for (CloudEvent event : batch) {
                assertEquals("file.line", event.getType());
                assertEquals("text/plain", event.getDataContentType());
                assertNotNull(event.getId());
            }
            String firstData = new String(batch.get(0).getData().toBytes(), StandardCharsets.UTF_8);
            String secondData = new String(batch.get(1).getData().toBytes(), StandardCharsets.UTF_8);
            String thirdData = new String(batch.get(2).getData().toBytes(), StandardCharsets.UTF_8);
            assertEquals("alpha", firstData);
            assertEquals("beta", secondData);
            assertEquals("gamma", thirdData);
        } finally {
            // Avoid Windows file lock that blocks TempDir cleanup.
            connector.closeReaderQuietly();
        }
    }

    /**
     * Empty file → empty batch (no NPE).
     */
    @Test
    void pollOnEmptyFileReturnsEmptyBatch(@TempDir Path tmp) throws IOException {
        Path file = tmp.resolve("empty.txt");
        Files.createFile(file);

        FileSourceConnector connector = new FileSourceConnector();
        Properties props = new Properties();
        props.setProperty("connector.filePath", file.toAbsolutePath().toString());
        connector.init(props);
        try {
            List<CloudEvent> batch = connector.poll();

            assertTrue(batch.isEmpty());
        } finally {
            connector.closeReaderQuietly();
        }
    }

    /**
     * Two consecutive polls drain it line-by-line.
     */
    @Test
    void consecutivePollsDrainFile(@TempDir Path tmp) throws IOException {
        Path file = tmp.resolve("twolines.txt");
        try (BufferedWriter w = Files.newBufferedWriter(file, StandardCharsets.UTF_8)) {
            w.write("one");
            w.newLine();
            w.write("two");
        }

        FileSourceConnector connector = new FileSourceConnector();
        Properties props = new Properties();
        props.setProperty("connector.filePath", file.toAbsolutePath().toString());
        connector.init(props);
        try {
            List<CloudEvent> first = connector.poll();
            connector.commit(first.get(first.size() - 1));
            List<CloudEvent> second = connector.poll();

            assertEquals(2, first.size());
            assertTrue(second.isEmpty(), "all lines read in first pass; second poll returns empty");
        } finally {
            connector.closeReaderQuietly();
        }
    }

    /**
     * poll() called before init() returns empty list rather than NPE.
     */
    @Test
    void pollBeforeInitReturnsEmpty() {
        FileSourceConnector connector = new FileSourceConnector();
        assertTrue(connector.poll().isEmpty());
    }

    /**
     * commit() records the line the last published event came from (issue #5444).
     */
    @Test
    void commitRecordsTheLineNumber(@TempDir Path tmp) throws IOException {
        Path file = tmp.resolve("commit.txt");
        try (BufferedWriter w = Files.newBufferedWriter(file, StandardCharsets.UTF_8)) {
            w.write("x");
            w.newLine();
            w.write("y");
        }
        FileSourceConnector connector = new FileSourceConnector();
        Properties props = new Properties();
        props.setProperty("connector.filePath", file.toAbsolutePath().toString());
        connector.init(props);
        try {
            CloudEvent event = connector.poll().get(0);
            connector.commit(event);
            assertEquals(1L, connector.getLastCommittedLine());
        } finally {
            connector.closeReaderQuietly();
        }
    }

    /**
     * A restart resumes after the committed line instead of replaying the whole file (#5444).
     */
    @Test
    void resumeContinuesAfterTheCommittedLine(@TempDir Path tmp) throws IOException {
        Path file = tmp.resolve("resume.txt");
        try (BufferedWriter w = Files.newBufferedWriter(file, StandardCharsets.UTF_8)) {
            w.write("one");
            w.newLine();
            w.write("two");
            w.newLine();
            w.write("three");
        }
        Properties props = new Properties();
        props.setProperty("connector.filePath", file.toAbsolutePath().toString());

        // First process: publish the first two lines and checkpoint on the second.
        FileSourceConnector first = new FileSourceConnector();
        first.init(props);
        String checkpoint;
        try {
            List<CloudEvent> batch = first.poll();
            first.commit(batch.get(1));
            checkpoint = batch.get(1).getId();
            assertEquals(2L, first.getLastCommittedLine());
        } finally {
            first.closeReaderQuietly();
        }

        // Second process: resume from the stored marker (the runtime stores the event id).
        FileSourceConnector second = new FileSourceConnector();
        second.init(props);
        try {
            assertTrue(second.supportsResume());
            second.resume(checkpoint);
            List<CloudEvent> batch = second.poll();
            assertEquals(1, batch.size(), "only the line after the checkpoint is re-read");
            assertEquals("three", new String(batch.get(0).getData().toBytes(), StandardCharsets.UTF_8));
        } finally {
            second.closeReaderQuietly();
        }
    }

    /**
     * Event ids are deterministic, so the stored checkpoint survives a restart and still resolves
     * to the same line.
     */
    @Test
    void eventIdsAreDeterministicAcrossRestarts(@TempDir Path tmp) throws IOException {
        Path file = tmp.resolve("stable.txt");
        try (BufferedWriter w = Files.newBufferedWriter(file, StandardCharsets.UTF_8)) {
            w.write("a");
            w.newLine();
            w.write("b");
        }
        Properties props = new Properties();
        props.setProperty("connector.filePath", file.toAbsolutePath().toString());

        FileSourceConnector first = new FileSourceConnector();
        first.init(props);
        List<String> firstIds;
        try {
            firstIds = first.poll().stream().map(CloudEvent::getId).toList();
        } finally {
            first.closeReaderQuietly();
        }

        FileSourceConnector second = new FileSourceConnector();
        second.init(props);
        List<String> secondIds;
        try {
            secondIds = second.poll().stream().map(CloudEvent::getId).toList();
        } finally {
            second.closeReaderQuietly();
        }

        assertEquals(firstIds, secondIds, "ids must not depend on wall-clock / nanoTime");
        assertEquals(2L, FileSourceConnector.parseOffset(firstIds.get(1)));
    }

    /**
     * An unparseable marker must not silently seek somewhere random — replay from the start.
     */
    @Test
    void resumeWithUnparseableOffsetReplaysFromStart(@TempDir Path tmp) throws IOException {
        Path file = tmp.resolve("bad-offset.txt");
        try (BufferedWriter w = Files.newBufferedWriter(file, StandardCharsets.UTF_8)) {
            w.write("one");
            w.newLine();
            w.write("two");
        }
        FileSourceConnector connector = new FileSourceConnector();
        Properties props = new Properties();
        props.setProperty("connector.filePath", file.toAbsolutePath().toString());
        connector.init(props);
        try {
            connector.resume("not-a-line-number");
            assertEquals(2, connector.poll().size(), "replays from the beginning");
        } finally {
            connector.closeReaderQuietly();
        }
    }
}
