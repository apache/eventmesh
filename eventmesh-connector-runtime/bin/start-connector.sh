#!/usr/bin/env bash

# Licensed to the Apache Software Foundation (ASF) under one or more
# contributor license agreements.  See the NOTICE file distributed with
# this work for additional information regarding copyright ownership.
# The ASF licenses this file to You under the Apache License, Version 2.0
# (the "License"); you may not use this file except in compliance with
# the License.  You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

#
# EventMesh connector-runtime launcher (container & host).
#
# Assembles the classpath from $EVENTMESH_HOME/{conf,apps,lib} plus every connector plugin jar
# under plugin/connector/**/*.jar. ConnectorApplication loads connectors via Class.forName, so
# (unlike the runtime) connector jars MUST be on the -cp.
#
# Env vars (all optional):
#   EVENTMESH_RUNTIME_URL   EventMesh runtime traffic URL  (default http://localhost:10105)
#   EVENTMESH_ADMIN_URL     EventMesh runtime admin URL    (default: runtime host on port 10106)
#   EVENTMESH_ADMIN_TOKEN   Bearer token for the runtime admin plane (worker register + remote offsets)
#   CONNECTOR_ADMIN_PORT    connector admin HTTP port      (default 0 = off)
#   CONNECTOR_OFFSET_MODE   remote | rocksdb | inmemory    (default remote)
#   CONNECTOR_OFFSET_PATH   rocksdb offset path            (default $EVENTMESH_HOME/data/connector-offset)
#   CONNECTOR_OPTS          connector -D flags (connector.class / connector.N.* / …)
#   JAVA_OPTS               extra -D flags (tls.*, …)
#
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EVENTMESH_HOME="${EVENTMESH_HOME:-$(cd "$SCRIPT_DIR/.." && pwd)}"
cd "$EVENTMESH_HOME"

EVENTMESH_RUNTIME_URL="${EVENTMESH_RUNTIME_URL:-http://localhost:10105}"
EVENTMESH_ADMIN_URL="${EVENTMESH_ADMIN_URL:-}"
EVENTMESH_ADMIN_TOKEN="${EVENTMESH_ADMIN_TOKEN:-}"
CONNECTOR_ADMIN_PORT="${CONNECTOR_ADMIN_PORT:-0}"
CONNECTOR_OFFSET_MODE="${CONNECTOR_OFFSET_MODE:-remote}"
CONNECTOR_OFFSET_PATH="${CONNECTOR_OFFSET_PATH:-$EVENTMESH_HOME/data/connector-offset}"
CONNECTOR_OPTS="${CONNECTOR_OPTS:-}"
JAVA_OPTS="${JAVA_OPTS:-}"

# Flatten every connector plugin jar onto the classpath (single classloader; ConnectorApplication
# picks which connector(s) to run via -Dconnector.class / -Dconnector.N.class).
PLUGIN_CP=""
if compgen -G "$EVENTMESH_HOME/plugin/connector/*/*.jar" > /dev/null; then
    PLUGIN_CP="$(find "$EVENTMESH_HOME/plugin/connector" -name '*.jar' | paste -sd ':' -)"
fi

exec java $JAVA_OPTS \
    -cp "conf:apps/*:lib/*${PLUGIN_CP:+:$PLUGIN_CP}" \
    -Deventmesh.runtime.url="${EVENTMESH_RUNTIME_URL}" \
    -Deventmesh.admin.url="${EVENTMESH_ADMIN_URL}" \
    -Deventmesh.admin.token="${EVENTMESH_ADMIN_TOKEN}" \
    -Dconnector.admin.port="${CONNECTOR_ADMIN_PORT}" \
    -Dconnector.offset.mode="${CONNECTOR_OFFSET_MODE}" \
    -Dconnector.offset.path="${CONNECTOR_OFFSET_PATH}" \
    $CONNECTOR_OPTS \
    org.apache.eventmesh.connector.ConnectorApplication
