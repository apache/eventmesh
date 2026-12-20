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

import org.apache.eventmesh.connector.SourceConnector;

import java.io.BufferedReader;
import java.io.FileReader;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Properties;

import io.cloudevents.CloudEvent;
import io.cloudevents.core.builder.CloudEventBuilder;

import lombok.extern.slf4j.Slf4j;

/**
 * File source: turns each line of a file into a CloudEvent.
 *
 * <p><b>Checkpointing (issue #5444).</b> Event ids are deterministic —
 * {@code file-<pathHash>-<lineNo>} — and every event carries the 1-based line number it was read
 * from in the {@code emfileline} extension. {@link #commit(CloudEvent)} therefore records a real
 * position and {@link #resume(String)} seeks back to it, so the runtime-managed checkpoint (which
 * stores the last committed event id) is actually honoured after a restart instead of the whole
 * file being replayed.</p>
 */
@Slf4j
public class FileSourceConnector implements SourceConnector {

    /** CloudEvents extension carrying the 1-based line number this event was read from. */
    public static final String EXT_LINE_NUMBER = "emfileline";

    private BufferedReader reader;
    private String filePath;
    private long nextLine = 1L;
    private long lastCommittedLine = 0L;
    private final List<CloudEvent> pending = new ArrayList<>();

    @Override
    public void init(Properties props) {
        // Close any previous reader so re-init doesn't leak a locked file handle (Windows
        // TempDir cleanup used to fail because this handle stayed open).
        closeReaderQuietly();
        this.filePath = props.getProperty("connector.filePath", "/tmp/source.txt");
        openReader(0L);
    }

    /** (Re)open the file and skip the first {@code skipLines} lines. */
    private void openReader(long skipLines) {
        try {
            reader = new BufferedReader(new FileReader(filePath));
            for (long i = 0; i < skipLines; i++) {
                if (reader.readLine() == null) {
                    break;
                }
            }
            pending.clear();
            lastCommittedLine = skipLines;
            nextLine = skipLines + 1;
        } catch (Exception e) {
            throw new RuntimeException(e);
        }
    }

    public void closeReaderQuietly() {
        if (reader != null) {
            try {
                reader.close();
            } catch (Exception ignored) {
                // best-effort
            }
            reader = null;
        }
    }

    @Override
    public List<CloudEvent> poll() {
        if (reader == null) {
            return Collections.emptyList();
        }
        if (!pending.isEmpty()) {
            return new ArrayList<>(pending);
        }
        try {
            String line;
            int n = 0;
            while (n < 100 && (line = reader.readLine()) != null) {
                final long lineNo = nextLine++;
                pending.add(CloudEventBuilder.v1()
                    .withId(eventId(lineNo))
                    .withSource(URI.create("file"))
                    .withType("file.line")
                    .withExtension(EXT_LINE_NUMBER, Long.toString(lineNo))
                    .withDataContentType("text/plain")
                    .withData(line.getBytes(StandardCharsets.UTF_8))
                    .build());
                n++;
            }
        } catch (Exception e) {
            log.warn("file read: {}", e.toString());
        }
        return new ArrayList<>(pending);
    }

    /** Deterministic, restart-stable event id: {@code file-<pathHash>-<lineNo>}. */
    String eventId(long lineNo) {
        return "file-" + Integer.toHexString(filePath == null ? 0 : filePath.hashCode()) + "-" + lineNo;
    }

    @Override
    public void commit(CloudEvent lastPublished) {
        if (lastPublished == null) {
            return;
        }
        Object ext = lastPublished.getExtension(EXT_LINE_NUMBER);
        if (ext == null) {
            return;
        }
        try {
            long line = Long.parseLong(ext.toString());
            long count = line - lastCommittedLine;
            if (count > 0 && count <= pending.size() && eventId(line).equals(lastPublished.getId())) {
                pending.subList(0, (int) count).clear();
                lastCommittedLine = line;
            }
        } catch (NumberFormatException e) {
            log.warn("file source: unparseable {} extension '{}'", EXT_LINE_NUMBER, ext);
        }
    }

    /** The line number of the last event passed to {@link #commit(CloudEvent)} (0 = none). */
    public long getLastCommittedLine() {
        return lastCommittedLine;
    }

    @Override
    public boolean supportsResume() {
        return true;
    }

    /**
     * Seek to the position the runtime-managed checkpoint points at. The stored marker is the last
     * committed event id ({@code file-<hash>-<line>}); a bare line count is accepted as well.
     */
    @Override
    public void resume(String lastOffset) {
        long line = parseOffset(lastOffset);
        if (line < 0) {
            log.warn("file source cannot parse offset '{}' — replaying from the beginning", lastOffset);
            return;
        }
        closeReaderQuietly();
        openReader(line);
        log.info("file source resumed after line {}", line);
    }

    /** Accepts either a bare line count or a deterministic event id ({@code file-<hash>-<line>}). */
    static long parseOffset(String lastOffset) {
        if (lastOffset == null || lastOffset.isEmpty()) {
            return -1L;
        }
        String candidate = lastOffset;
        int dash = candidate.lastIndexOf('-');
        if (dash >= 0) {
            candidate = candidate.substring(dash + 1);
        }
        try {
            return Long.parseLong(candidate);
        } catch (NumberFormatException e) {
            return -1L;
        }
    }
}
