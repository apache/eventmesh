#!/usr/bin/env bash
#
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
# Connector Runtime HA drill — multi-worker failover with the file source connector.
#
# Topology: one EventMesh runtime (memory storage) + two connector workers.
# The drill proves the two HA claims that the unit/IT suites cannot:
#   (1) a connector assigned to worker-A keeps producing after worker-A dies,
#   (2) after re-hash onto worker-B the connector RESUMES from its last committed
#       line (remote offset on the runtime) instead of replaying from line 1.
#
# Usage: connector-ha-drill.sh <traffic-url> <admin-url> <admin-token>
#   e.g. connector-ha-drill.sh http://localhost:10105 http://localhost:10106 drill-token
#
# The runtime serves traffic (/events/*) on 10105 and the admin plane (/admin/*,
# /connector/offset) on 10106 — two different HTTP servers, so the drill needs both URLs.
#
# The caller (a CI job or an operator) is expected to have started:
#   - one runtime container reachable at $TRAFFIC_URL and $ADMIN_URL with `-Deventmesh.admin.token=$TOKEN`
#   - two connector worker containers registered as worker-1 / worker-2
#     with CONNECTOR_ADMIN_PORT=8083, -Dconnector.admin.bind=<pod-ip>,
#     -Dconnector.admin.token=$TOKEN, -Dconnector.worker.id/address set
#     (worker.address is host:port, no scheme — the scheduler prepends http://)
#     and a shared /tmp/ha-drill mount (read-only) so the workers see the source file
#     the drill writes on the host.
# Exit code 0 = all HA assertions held; nonzero = the drill failed.

set -u

TRAFFIC_URL="${1:?usage: connector-ha-drill.sh <traffic-url> <admin-url> <admin-token>}"
ADMIN_URL="${2:?usage: connector-ha-drill.sh <traffic-url> <admin-url> <admin-token>}"
TOKEN="${3:?usage: connector-ha-drill.sh <traffic-url> <admin-url> <admin-token>}"
AUTH="Authorization: Bearer ${TOKEN}"

SRC_FILE="/tmp/ha-drill/source.txt"
TOPIC="ha-drill-topic"
CONNECTOR_ID="ha-file-source"
CLIENT="ha-drill-observer"

now() { date +%H:%M:%S; }
step() { echo; echo "== [$(now)] $1 =="; }

admin() { # admin <path> <curl args...>
  local path="$1"; shift
  curl -s -H "$AUTH" "$@" "$ADMIN_URL${path}"
}
post_admin() { # post_admin <path> <json>
  curl -s -X POST -H "$AUTH" -H "Content-Type: application/json" -d "$2" "$ADMIN_URL$1"
}

fail() { echo "FAIL: $1"; exit 1; }
require() { eval "$1" || fail "$2"; }

# The file source emits text/plain events, so CloudEvents JSON carries the payload as
# data_base64; decode those payloads before grepping for line contents.
poll_text() { # poll_text <poll-response-file>
  grep -o '"data_base64":"[^"]*"' "$1" | sed 's/.*:"//; s/"$//' | while IFS= read -r b; do
    printf '%s' "$b" | base64 -d 2>/dev/null; echo
  done
}

# Keep one poll response and ACK every delivery it returned. The observer is a real
# at-least-once subscriber: an un-ACKed delivery is redelivered by the runtime, which
# must not be mistaken for the connector replaying events after failover.
collect_and_ack() { # collect_and_ack <response-file> <collected-file>
  local resp="$1" out="$2" id
  cat "$resp" >> "$out"
  while IFS= read -r id; do
    [ -n "$id" ] || continue
    curl -s -X POST "$TRAFFIC_URL/events/ack" -H "Content-Type: application/json" \
      -d "{\"clientId\":\"$CLIENT\",\"deliveryId\":\"$id\"}" >/dev/null
  done <<EOF
$(grep -o '"deliveryId":"[^"]*"' "$resp" | sed 's/.*:"//; s/"$//')
EOF
}

step "0. reset source file"
mkdir -p "$(dirname "$SRC_FILE")"
printf 'line-0\nline-1\n' > "$SRC_FILE"

step "1. subscribe an observer on the drill topic"
code=$(curl -s -o /tmp/ha-sub.json -w "%{http_code}" -X POST "$TRAFFIC_URL/events/subscribe" \
  -H "Content-Type: application/json" \
  -d "{\"clientId\":\"$CLIENT\",\"topic\":\"$TOPIC\",\"mode\":\"BROADCAST\"}")
echo "subscribe http=$code body=$(cat /tmp/ha-sub.json)"
require "[ \"$code\" = \"200\" ] || [ \"$code\" = \"202\" ]" "subscribe to drill topic failed"

step "2. register worker-1 and worker-2"
post_admin /admin/connector-workers/heartbeat "{\"id\":\"worker-1\",\"address\":\"worker-1:8083\"}" >/dev/null
post_admin /admin/connector-workers/heartbeat "{\"id\":\"worker-2\",\"address\":\"worker-2:8083\"}" >/dev/null
sleep 1
workers=$(admin /admin/connector-workers)
echo "workers: $workers"
require "echo \"$workers\" | grep -q worker-1" "worker-1 did not register"
require "echo \"$workers\" | grep -q worker-2" "worker-2 did not register"

step "3. create the file source connector def"
post_admin /admin/connectors "{\"id\":\"$CONNECTOR_ID\",\"className\":\"org.apache.eventmesh.connector.file.source.FileSourceConnector\",\"mode\":\"source\",\"topic\":\"$TOPIC\",\"config\":{\"connector.filePath\":\"$SRC_FILE\"}}" | tee /tmp/ha-create.json
require "grep -q created /tmp/ha-create.json" "connector def create failed"
sleep 6   # scheduler tick (5s) + a source run cycle

step "4. initial production: append two lines, expect 2 events"
printf 'line-2\nline-3\n' >> "$SRC_FILE"
: > /tmp/ha-poll.txt
for r in 1 2 3 4 5; do
  curl -s "$TRAFFIC_URL/events/poll?clientId=$CLIENT&topics=$TOPIC&timeout=3000" > /tmp/ha-last-poll.json
  collect_and_ack /tmp/ha-last-poll.json /tmp/ha-poll.txt
  n=$(grep -oE 'file-[0-9a-f]+-[0-9]+' /tmp/ha-poll.txt | sort -u | wc -l)
  echo "round $r: distinct events=$n"
  poll_text /tmp/ha-poll.txt > /tmp/ha-poll.txt.decoded
  # The connector starts before the append and emits line-0/line-1 first, so wait for the
  # specific appended lines instead of stopping at the first two events.
  if grep -q 'line-2' /tmp/ha-poll.txt.decoded && grep -q 'line-3' /tmp/ha-poll.txt.decoded; then break; fi
done
require "grep -q 'line-2' /tmp/ha-poll.txt.decoded" "event line-2 not delivered"
require "grep -q 'line-3' /tmp/ha-poll.txt.decoded" "event line-3 not delivered"

step "5. record the owner before the kill"
owner=$(admin "/admin/connectors" | sed 's/.*"owner":"\([^"]*\)".*/\1/')
echo "connector owner before kill: $owner"
require "[ -n \"$owner\" ]" "no owner assigned before kill"

step "6. KILL the owning worker ($owner)"
docker rm -f "$owner" >/dev/null 2>&1 || true
echo "killed $owner; waiting for TTL (15s) + scheduler tick (5s)"
sleep 24

step "7. connector must have migrated to the survivor"
admin "/admin/connectors" | tee /tmp/ha-after.json
new_owner=$(sed 's/.*"owner":"\([^"]*\)".*/\1/' /tmp/ha-after.json)
echo "owner after kill: $new_owner"
require "[ \"$new_owner\" != \"$owner\" ]" "connector did not migrate to the survivor"
require "[ -n \"$new_owner\" ]" "connector owner is empty after failover"

step "8. production continues on the survivor, WITHOUT replay"
printf 'line-4\nline-5\n' >> "$SRC_FILE"
: > /tmp/ha-poll2.txt
for r in 1 2 3 4 5 6; do
  curl -s "$TRAFFIC_URL/events/poll?clientId=$CLIENT&topics=$TOPIC&timeout=3000" > /tmp/ha-last-poll.json
  collect_and_ack /tmp/ha-last-poll.json /tmp/ha-poll2.txt
  n=$(grep -oE 'file-[0-9a-f]+-[0-9]+' /tmp/ha-poll2.txt | sort -u | wc -l)
  echo "round $r: distinct events=$n"
  poll_text /tmp/ha-poll2.txt > /tmp/ha-poll2.txt.decoded
  if grep -q 'line-4' /tmp/ha-poll2.txt.decoded && grep -q 'line-5' /tmp/ha-poll2.txt.decoded; then break; fi
done
require "grep -q 'line-4' /tmp/ha-poll2.txt.decoded" "line-4 not delivered after failover"
require "grep -q 'line-5' /tmp/ha-poll2.txt.decoded" "line-5 not delivered after failover"

step "9. no replay: event ids must be unique (no line-0/line-1 re-emission)"
all=$(cat /tmp/ha-poll.txt /tmp/ha-poll2.txt | grep -oE 'file-[0-9a-f]+-[0-9]+' | sort | uniq -d | wc -l)
echo "duplicate event ids observed: $all"
require "[ \"$all\" = \"0\" ]" "duplicate delivery (replay) detected — checkpoint resume did not hold"

step "10. verify the remote offset advanced past line-3"
# The runtime-scoped source checkpoint key is "<connectorId>#source" (see
# ConnectorRuntime.sourceOffsetKey()); URL-encode the '#' in the query string.
# Event ids use 1-based line numbers, so the last line (line-5) is "file-<hash>-6".
offsets=$(admin "/connector/offset?connectorId=${CONNECTOR_ID}%23source")
echo "remote offset: $offsets"
require "echo \"$offsets\" | grep -qE 'file-[0-9a-f]+-6'" "remote offset did not advance to the post-failover committed line (line-5)"

echo
echo "== [$(now)] DRILL PASSED: failover produced no duplicate, no loss, resumed from checkpoint =="
