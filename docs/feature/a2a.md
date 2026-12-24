# EventMesh A2A Protocol (Agent-to-Agent Communication)

> **Audience:** builders of agent systems. The A2A wire contract, task
> lifecycle, and usage via REST / SDK. **Experimental**

---

---

## Table of Contents

- [1. Overview](#1-overview)
- [2. Core Philosophy](#2-core-philosophy)
- [3. Architecture](#3-architecture)
- [4. Protocol Specification](#4-protocol-specification)
- [5. Implementation Summary](#5-implementation-summary)
- [6. Test Results](#test-results-eventmesh-a2a-protocol-v20)
- [7. Usage Guide](#7-usage-guide-integrated-from-readmemd)

---

# EventMesh A2A Protocol Architecture & Functional Specification

## 1. Overview

The **EventMesh A2A (Agent-to-Agent) Protocol** is a specialized, high-performance protocol plugin designed to enable asynchronous communication, collaboration, and task coordination between autonomous agents.

With the release of v2.0, A2A adopts the **MCP (Model Context Protocol)** architecture, transforming EventMesh into a robust **Agent Collaboration Bus**. It bridges the gap between synchronous LLM-based tool calls (JSON-RPC 2.0) and asynchronous Event-Driven Architectures (EDA), enabling scalable, distributed, and decoupled agent systems.

## 2. Core Philosophy

The architecture adheres to the principles outlined in the broader agent community (e.g., A2A Project, FIPA-ACL, and CloudEvents):

1.  **JSON-RPC 2.0 as Lingua Franca**: Uses standard JSON-RPC for payload semantics, ensuring compatibility with modern LLM ecosystems (LangChain, AutoGen).
2.  **Transport Agnostic**: Encapsulates all messages within **CloudEvents**, allowing transport over any EventMesh-supported protocol (HTTP, TCP, gRPC, Kafka).
3.  **Async by Default**: Maps synchronous Request/Response patterns to asynchronous Event streams using correlation IDs.
4.  **Native Pub/Sub Semantics**: Supports O(1) broadcast complexity, temporal decoupling (Late Join), and backpressure isolation, solving the scalability limits of traditional P2P webhook callbacks.

### 2.1 Native Pub/Sub Semantics

Traditional A2A implementations often rely on HTTP Webhooks (`POST /inbox`) for asynchronous callbacks. While functional, this **Point-to-Point (P2P)** model suffers from significant scaling issues:

*   **Insufficient Fan-Out**: A publisher must send $N$ requests to reach $N$ subscribers, leading to $O(N)$ complexity.
*   **Temporal Coupling**: Consumers must be online at the exact moment of publication.
*   **Backpressure Propagation**: A slow subscriber can block the publisher.

**EventMesh A2A** solves this by introducing **Native Pub/Sub** capabilities:

```mermaid
flowchart LR
    Publisher["Publisher Agent"] -->|1. Publish (Once)| Bus["EventMesh Bus"]
    
    subgraph FanoutLayer ["EventMesh Fanout Layer"]
        Queue["Topic Queue"]
    end
    
    Bus --> Queue
    
    Queue -->|"Push"| Sub1["Subscriber 1"]
    Queue -->|"Push"| Sub2["Subscriber 2"]
    Queue -->|"Push"| Sub3["Subscriber 3"]
    
    style Bus fill:#f9f,stroke:#333
    style FanoutLayer fill:#ccf,stroke:#333
```

### 2.1 Hybrid Protocol Support (JSON-RPC & CloudEvents)

A2A Protocol introduces a unique **Hybrid Architecture** that bridges the gap between the AI ecosystem (which prefers simple JSON) and the Cloud Native ecosystem (which prefers structured CloudEvents).

| Feature | JSON-RPC 2.0 Mode | Native CloudEvents Mode |
| :--- | :--- | :--- |
| **Primary Audience** | LLMs, Scripts (Python/JS), LangChain | EventMesh Apps, Knative, Java SDK |
| **Philosophy** | **"Battery Included"** | **"Power User"** |
| **Usage** | Send raw JSON (`{"method":...}`) | Send `CloudEvent` object |
| **Complexity** | Low (No SDK required) | Medium (Requires CE SDK) |
| **Mechanism** | Adaptor automatically wraps JSON in CE | Adaptor passes through the event |

**Benefits:**
*   **Zero-Barrier Entry**: Developers can interact with the mesh using just `curl` or simple JSON libraries.
*   **Full Flexibility**: Advanced users retain full control over CloudEvent attributes (Source, Type, Extensions) for complex routing or tracing scenarios.

## 3. Architecture Design

### 3.1 System Context

```mermaid
graph TD
    Client["Client Agent / LLM"] -- "JSON-RPC Request" --> EM["EventMesh Runtime"]
    EM -- "CloudEvent (Request)" --> Server["Server Agent / Tool"]
    Server -- "CloudEvent (Response)" --> EM
    EM -- "JSON-RPC Response" --> Client
    
    subgraph Runtime ["EventMesh Runtime"]
        Plugin["A2A Protocol Plugin"]
    end
    
    style EM fill:#f9f,stroke:#333,stroke-width:4px
    style Plugin fill:#ccf,stroke:#333,stroke-width:2px
```

### 3.2 Component Design (`eventmesh-protocol-a2a`)

The core protocol logic resides in the `eventmesh-protocol-plugin` module.

*   **`EnhancedA2AProtocolAdaptor`**: The central brain of the protocol.
    *   **Intelligent Parsing**: Automatically detects message format (MCP vs. Raw CloudEvent).
    *   **Protocol Delegation**: Delegates to `CloudEvents` or `HTTP` adaptors when necessary.
    *   **Semantic Mapping**: Transforms JSON-RPC methods and IDs into CloudEvent attributes.
*   **`A2AProtocolConstants`**: Defines standard operations like `task/get`, `message/sendStream`.
*   **`JsonRpc*` Models**: Strictly typed POJOs for JSON-RPC 2.0 compliance.
*   **`AgentCard` / `AgentSkill` / `AgentInterface`**: Agent capability discovery models.
*   **`A2ATopicFactory`**: Topic naming and parsing utility (request/response/status topics). Topics use the `/` path convention (Pulsar/MQTT style); Kafka's legal charset `[a-zA-Z0-9._-]` does not include `/` — the memory storage (default) and Pulsar-style backends accept these names as-is, other backends must translate at the plugin boundary (#5482).
*   **`A2AClient`**: Java SDK for agent developers — AgentCard registration, task submission (sync/async), task status query, heartbeat, and transport-based request handling. Returns typed `TaskResult` objects.
*   **`A2AMessageTransport`**: Transport-agnostic pub/sub interface. The runtime transport is `EventMeshA2ATransport` (bridged onto the uni ingress, exact-topic routing); in-process tests use fakes.

### 3.3 Gateway Runtime Architecture (`eventmesh-runtime`)

The Gateway runtime provides a standalone HTTP server that bridges external clients to the A2A event bus.

```mermaid
graph TD
    Client["Client / A2AClient SDK"] -- "HTTP REST" --> Server["A2AGatewayServer<br/>(Netty HTTP)"]
    Server --> Handler["A2AGatewayHttpHandler"]
    Handler --> GwService["A2AGatewayService"]
    GwService --> Store["TaskStore<br/>(RocksDB / Meta, epoch-protected)"]
    GwService --> Cards["AgentCardRegistry<br/>(InMemory TTL / Meta)"]
    GwService --> Transport["EventMeshA2ATransport<br/>(exact-topic routing, #5482)"]
    Transport -- "publish/subscribe (CloudEvents-over-MQ)" --> Ingress["UniIngressService"]
    Ingress -- "agent request topic" --> Agent["Target Agent"]
    Agent -- "per-task response topic" --> Ingress
    Ingress --> Transport
    Transport --> GwService

    style Server fill:#f9f,stroke:#333,stroke-width:2px
    style Store fill:#cfc,stroke:#333
    style Transport fill:#ccf,stroke:#333
```

#### Core Components

| Component | Module | Responsibility |
| :--- | :--- | :--- |
| `A2AGatewayServer` | runtime | Standalone Netty HTTP server entry point (`/a2a/*`). Wires the gateway service + handler + registry. |
| `A2AGatewayHttpHandler` | runtime | HTTP request router. Maps REST endpoints to service calls. Supports SSE streaming, bearer auth, quota gate. |
| `A2AGatewayService` | runtime | Core orchestration: task submission, per-task reply routing, response handling, status subscription, SSE push. |
| `EventMeshA2ATransport` | runtime | Bridges A2A onto the runtime ingress (CloudEvents-over-MQ): exact-topic subscribe + poll loop (#5482). |
| `AgentCardRegistry` | runtime | AgentCard registration/discovery contract; `InMemoryAgentCardRegistry` (TTL liveness) and `MetaAgentCardRegistry` (cluster-shared). |
| `A2AClient` | protocol-a2a | Java SDK for agent developers (HTTP + transport). |

#### Task Lifecycle State Machine

```
SUBMITTED → WORKING → COMPLETED
                    ↘ FAILED
                    ↘ CANCELLED
```

*   **Task TTL Cleanup**: Terminal-state tasks (COMPLETED/FAILED/CANCELLED) are swept by `TaskExpirer` after the configured TTL; task state is held durably in `TaskStore` (`RocksDBTaskStore` locally, `MetaBackedTaskStore` in clustered mode).
*   **Race Condition Prevention**: In `A2AGatewayService.submitTask()`, the pending future is registered (`pendingTasks.put()`) **before** `transport.publish()`. This ordering is critical because a synchronous transport could deliver the response before `put()` runs and the future would never complete.

#### REST API

| Method | Path | Description |
| :--- | :--- | :--- |
| `POST` | `/a2a/tasks` | Submit task. Body `{"targetAgent","message","sync":bool,"parentTaskId"?,"contextId"?}` — `"sync": true` waits up to 10s for the result, default (async) returns `202` + `taskId` |
| `GET` | `/a2a/tasks/{taskId}` | Get task status and result |
| `DELETE` | `/a2a/tasks/{taskId}` | Cancel a task |
| `GET` | `/a2a/tasks/{taskId}/wait` | Long-poll wait for task result (configurable timeout) |
| `GET` | `/a2a/tasks/{taskId}/stream` | **SSE** stream of task status updates (`text/event-stream`) |
| `GET` | `/a2a/tasks` | List tasks (supports `status`/`agent`/`limit` filters) |
| `POST` | `/a2a/agents` | Register an `AgentCard` (body = card JSON, id = `card.name`; optional wrapper `{"card":{...},"ttlMs":n}`); idempotent (#5482) |
| `GET` | `/a2a/agents` | List live agent ids (only cards within their liveness TTL) |
| `GET` | `/a2a/agents/{agentId}` | Get one agent card |
| `DELETE` | `/a2a/agents/{agentId}` | Deregister an agent (also `DELETE /a2a/agents?agentId=x`) |
| `POST` | `/a2a/agents/{agentId}/heartbeat` | Refresh the agent's liveness window (body may carry `{"ttlMs":n}`); 404 when unknown or stale — re-register (#5482) |
| `GET` | `/a2a/health` | Health probe |

> **#5482 note:** the wildcard subscriptions (`.../response/{gatewayId}/+`) documented in earlier
> drafts never matched a real reply on the stock runtime — the uni ingress routes by the literal
> topic key. Reply routing is per task: the gateway subscribes to the exact
> `.../{gatewayId}/{taskId}` response/status topics of each in-flight task before publishing and
> unsubscribes on terminal state. The `+/` wildcard-style routes `/a2a/cards/*` and
> `/a2a/heartbeat` listed in older drafts never existed in the shipped handler.

#### Shared task recovery (opt-in)

With `eventmesh.a2a.taskstore=meta`, set `eventmesh.a2a.taskLeaseMs=30000` on all gateways sharing the same Meta and namespace. Default 0 keeps v1 creation and does not adopt work. Upgrade every reader before enabling: leased records wrap v1 in a new envelope. Drain leased tasks before disabling or rolling back. Use a distinct store instance and transport client ID per gateway. Keep clocks synchronized.

Every third of the lease interval a gateway scans the task prefix, renewing its active records or claiming expired ones by whole-record CAS. Size the interval for the full scan and write cost, not just one Meta operation. The original task ID, epoch, reply address and absolute deadline survive handoff. Epochs are opaque, not ordered. Recovery subscribes for outstanding replies; it does not republish an agent request, replay lost responses or guarantee exactly-once execution. A task without a reply fails at its deadline or on the next successful recovery scan.

#### SSE Streaming

The `GET /a2a/tasks/{taskId}/stream` endpoint provides real-time task status updates via Server-Sent Events:

1.  Client opens an HTTP connection with `Accept: text/event-stream`.
2.  Server sends initial state immediately.
3.  As task transitions (WORKING → COMPLETED/FAILED/CANCELLED), server pushes `data:` events.
4.  On terminal state, server sends final event and closes the connection.

The submitting gateway pushes local callbacks. A peer with access to the same task store reads the persisted state off the Netty event loop, waiting one second between reads per open stream. Peer streams can miss intermediate progress; they are not event logs. They stop on termination, deletion, a changed task epoch or disconnect. A transient read exception after opening the stream schedules a retry.

#### A2AClient SDK

The `A2AClient` provides a typed Java API for agent developers:

```java
A2AClient client = A2AClient.builder()
    .gatewayUrl("http://localhost:10108")
    .namespace("global")
    .agentName("my-agent")
    .agentCard(card)
    .bearerToken(token)
    .heartbeatInterval(30_000)
    .build();
client.start();

// Typed return: TaskResult instead of raw JSON
TaskResult result = client.sendTaskSync("weather-agent", "Beijing", null);
String taskId = client.sendTaskAsync("weather-agent", "Shanghai", null);
TaskResult status = client.getTaskStatus(taskId);
List<String> agents = client.listAgents();  // typed List<String>
boolean ok = client.cancelTask(taskId);
```

`TaskResult` uses `@JsonAlias("result")` to handle the server's `result` field name while exposing a `data` property to callers.

### 3.4 Asynchronous RPC Mapping ( The "Async Bridge" )

To support MCP on an Event Bus, synchronous RPC concepts are mapped to asynchronous events:

| Concept | MCP / JSON-RPC | CloudEvent Mapping |
| :--- | :--- | :--- |
| **Action** | `method` (e.g., `tools/call`) | **Type**: `org.apache.eventmesh.a2a.tools.call.req`<br/>**Extension**: `a2amethod` |
| **Correlation** | `id` (e.g., `req-123`) | **Extension**: `collaborationid` (on Response)<br/>**ID**: Preserved on Request |
| **Direction** | Implicit (Request vs Result) | **Extension**: `mcptype` (`request` or `response`) |
| **P2P Routing** | `params._agentId` | **Extension**: `targetagent` |
| **Pub/Sub Topic** | `params._topic` | **Subject**: The topic value (e.g. `market.btc`) |
| **Streaming Seq** | `params._seq` | **Extension**: `seq` |

## 4. Functional Specification

### 4.1 Message Processing Flow

1.  **Ingestion**: The adaptor receives a `ProtocolTransportObject` (byte array/string).
2.  **Detection**: Checks for `jsonrpc: "2.0"`.
3.  **Transformation (MCP Mode)**:
    *   **Request**: Parses `method`.
        *   If `message/sendStream`, sets type suffix to `.stream` and extracts `_seq`.
        *   If `_topic` present, sets `subject` (Pub/Sub).
        *   If `_agentId` present, sets `targetagent` (P2P).
    *   **Response**: Parses `result`/`error`. Sets `collaborationid` = `id`.
4.  **Batch Processing**: Splits JSON Array into a `List<CloudEvent>`.

### 4.2 Key Features

#### A. Intelligent Routing Support
*   **Mechanism**: Promotes `_agentId` or `_topic` from JSON body to CloudEvent attributes.
*   **Benefit**: Enables EventMesh Router to perform content-based routing (CBR) efficiently.

#### B. Batching
*   **Benefit**: Significantly increases throughput for high-frequency interactions.

#### C. Streaming Support
*   **Operation**: `message/sendStream`
*   **Mechanism**: Maps to `.stream` event type and preserves sequence order via `seq` extension attribute.

#### D. SSE Task Streaming (Gateway)
*   **Endpoint**: `GET /a2a/tasks/{taskId}/stream`
*   **Mechanism**: Server-Sent Events (`text/event-stream`) pushes real-time task state transitions to the client.
*   **Flow**: Initial state → WORKING updates → terminal state (COMPLETED/FAILED/CANCELLED) → connection close.
*   **Implementation**: Handler writes `DefaultHttpContent` chunks directly to the Netty channel, bypassing the standard `FullHttpResponse` path.

#### E. Task TTL Auto-Cleanup (Gateway)
*   **Problem**: Completed/failed tasks accumulate in the task store indefinitely, causing leaks.
*   **Solution**: `TaskExpirer` sweeps terminal-state tasks older than the configured TTL; `RocksDBTaskStore`/`MetaBackedTaskStore` back the state durably.

#### F. AgentCard Discovery & Heartbeat (Gateway)
*   **Registration**: `POST /a2a/agents` registers or replaces a card by `card.name`. `GET /a2a/agents` and `GET /a2a/agents/{agentId}` use the same registry as task submission.
*   **Memory** (default): the server default TTL is 90s. The SDK sends three times the configured heartbeat interval on registration and renewal. After expiry call `registerAgentCard()` again; a heartbeat cannot resurrect a stale card.
*   **SDK lifecycle**: `agentName` is the routing key and the registered card name. Use a distinct name per independent owner. `start()` registers and starts heartbeats; `close()` stops them and deletes a successfully registered card by name. The registry does not distinguish two owners of the same name.
*   **Meta** (`-Deventmesh.a2a.registry=meta`, requires a shared MetaStore): registrations persist until explicitly removed. A successful heartbeat confirms registration, not a renewed liveness lease. Nacos writers publish a change hint after storing or removing a card. Other running gateways refresh their local views from the shared records, not from the hint itself.
*   **Freshness**: after the initial scan, Meta registry reads use the local cache. To repair missed hints (including writes from older runtimes), reads trigger at most one background reconciliation every 30 seconds. The triggering read may still see the previous state. If scans fail and the last successful scan is at least two minutes old, discovery and task submission treat agents as unavailable until a scan succeeds. This is a cache safety limit, not an agent TTL.

## 5. Usage Examples

### 5.1 JSON-RPC 2.0 (MCP) Mode

This mode is ideal for LLMs, scripts, and simple integrations where you want to send raw JSON without worrying about CloudEvent headers.

#### 5.1.1 Sending a Tool Call (RPC Request)

**Client Sends (Raw JSON):**
```json
{
  "jsonrpc": "2.0",
  "method": "tools/call",
  "params": {
    "name": "weather",
    "city": "Shanghai",
    "_agentId": "weather-agent"
  },
  "id": "req-101"
}
```

**EventMesh Converts to:**
*   **Type**: `org.apache.eventmesh.a2a.tools.call.req`
*   **Extension (targetagent)**: `weather-agent`
*   **Extension (mcptype)**: `request`

#### 5.1.2 Pub/Sub Broadcast (Notification)

**Client Sends (Raw JSON):**
```json
{
  "jsonrpc": "2.0",
  "method": "notifications/alert",
  "params": {
    "message": "System Maintenance in 10 mins",
    "_topic": "system.alerts"
  }
}
```

**EventMesh Converts to:**
*   **Type**: `org.apache.eventmesh.a2a.notifications.alert`
*   **Subject**: `system.alerts`
*   **Extension (mcptype)**: `notification`

#### 5.1.3 Java SDK Example (MCP Mode)

```java
// See eventmesh-examples/src/main/java/org/apache/eventmesh/a2a/demo/mcp/McpCaller.java

Map<String, Object> request = new HashMap<>();
request.put("jsonrpc", "2.0");
request.put("method", "tools/call");
request.put("params", Map.of("name", "weather", "_agentId", "weather-agent"));
request.put("id", UUID.randomUUID().toString());

CloudEvent event = CloudEventBuilder.v1()
    .withType("org.apache.eventmesh.a2a.tools.call.req")
    .withData(JsonUtils.toJSONString(request).getBytes())
    .withExtension("protocol", "A2A") // Critical to trigger A2A adaptor
    .build();

producer.publish(event);
```

### 5.2 Native CloudEvents Mode

This mode provides full control over all CloudEvent attributes and is recommended for robust, typed applications using the EventMesh SDK.

#### 5.2.1 Native RPC Request

**Client Sends (CloudEvent):**
```json
{
  "specversion": "1.0",
  "type": "com.example.rpc.request",
  "source": "my-app",
  "id": "evt-123",
  "data": "...",
  "protocol": "A2A",
  "targetagent": "target-agent-001"
}
```

**Java SDK Example:**
```java
// See eventmesh-examples/src/main/java/org/apache/eventmesh/a2a/demo/ce/CloudEventsCaller.java

CloudEvent event = CloudEventBuilder.v1()
    .withId(UUID.randomUUID().toString())
    .withSource(URI.create("ce-client"))
    .withType("com.example.rpc.request")
    .withData("application/text", "RPC Payload".getBytes())
    .withExtension("protocol", "A2A")
    .withExtension("targetagent", "target-agent-001") // Explicit routing
    .build();

producer.publish(event);
```

#### 5.2.2 Native Pub/Sub

**Client Sends (CloudEvent):**
```json
{
  "specversion": "1.0",
  "type": "com.example.notification",
  "source": "my-app",
  "subject": "broadcast.topic",
  "protocol": "A2A"
}
```

#### 5.2.3 Native Streaming

**Client Sends (CloudEvent):**
```json
{
  "specversion": "1.0",
  "type": "com.example.stream",
  "source": "my-app",
  "subject": "stream-topic",
  "protocol": "A2A",
  "sessionid": "session-555",
  "seq": "1"
}
```

### 5.3 Gateway REST API (HTTP)

The A2A Gateway provides a REST API for external clients and non-Java agents.

#### 5.3.1 Submit Task (Sync)

```bash
curl -X POST 'http://localhost:10108/a2a/tasks' \
  -H 'Content-Type: application/json' \
  -d '{"targetAgent":"weather-agent","message":"Beijing","sync":true}'
```

Response:
```json
{
  "taskId": "task-a1b2c3d4",
  "state": "COMPLETED",
  "data": "The weather in Beijing is sunny, 25°C"
}
```

#### 5.3.2 Submit Task (Async)

```bash
curl -X POST 'http://localhost:10108/a2a/tasks' \
  -H 'Content-Type: application/json' \
  -d '{"targetAgent":"weather-agent","message":"Shanghai"}'
```

Response (HTTP 202):
```json
{
  "taskId": "task-e5f6g7h8",
  "status": "accepted",
  "message": "Task submitted. Use GET /a2a/tasks/task-e5f6g7h8 to check status."
}
```

#### 5.3.3 SSE Stream

```bash
curl -N http://localhost:10108/a2a/tasks/task-a1b2c3d4/stream
```

Response (`text/event-stream`):
```
data: {"taskId":"task-a1b2c3d4","state":"SUBMITTED"}

data: {"taskId":"task-a1b2c3d4","state":"WORKING","data":"processing..."}

data: {"taskId":"task-a1b2c3d4","state":"completed","data":"The weather in Beijing is sunny, 25°C"}
```

#### 5.3.4 List Agents

```bash
curl http://localhost:10108/a2a/agents
```

### 5.4 A2AClient SDK (Java)

```java
A2AClient client = A2AClient.builder()
    .gatewayUrl("http://localhost:10108")
    .namespace("global")
    .agentName("my-agent")
    .agentCard(card)
    .bearerToken(token)
    .heartbeatInterval(30_000)
    .build();

client.start();

// Synchronous task (returns typed TaskResult)
TaskResult result = client.sendTaskSync("weather-agent", "Beijing", null);

// Asynchronous task (returns taskId immediately)
String taskId = client.sendTaskAsync("weather-agent", "Shanghai", null);

// Poll status
TaskResult status = client.getTaskStatus(taskId);

// Cancel
boolean cancelled = client.cancelTask(taskId);

// List registered agents (typed List<String>)
List<String> agents = client.listAgents();

client.shutdown();
```

## 6. Future Roadmap

*   **EventMesh Broker Integration**: DONE for the main-process gateway (#5405): `-Deventmesh.a2a.enabled=true` boots the gateway on the runtime's own transport (`EventMeshA2ATransport` → CloudEvents-over-MQ).
*   **Schema Registry**: Implement dynamic discovery of Agent capabilities via `methods/list`.
*   **Sidecar Injection**: Fully integrate the adaptor into the EventMesh Sidecar for non-Java agents (Python, Node.js).
*   **WebSocket Streaming**: Extend SSE to bidirectional WebSocket for real-time agent-to-agent dialogue.
*   **Task Persistence**: DONE (#5405): local `RocksDBTaskStore` under `<data>/a2a-tasks` by default, or the Meta-backed store in clustered mode.
*   **Authentication**: bearer-token auth landed (#5405, `-Deventmesh.a2a.token`); JWT / API-key variants remain open.

---


## 5. Implementation Summary

A2A 协议已成功重构为采用 **MCP (Model Context Protocol)** 架构，将 EventMesh 定位为现代化的 **智能体协作总线 (Agent Collaboration Bus)**。

### 1. 核心协议重构 (`EnhancedA2AProtocolAdaptor`)
- **混合引擎 (JSON-RPC & CloudEvents)**: 实现了智能解析引擎，支持：
    - **MCP/JSON-RPC 2.0**: 面向 LLM 和脚本的低门槛接入，自动封装 CloudEvent。
    - **原生 CloudEvents**: 面向 EventMesh 原生应用的灵活接入，支持自定义元数据和透传。
    - 适配器根据 `jsonrpc` 字段自动分发处理逻辑。
- **异步 RPC 映射**: 建立了同步 RPC 语义与异步事件驱动架构 (EDA) 之间的桥梁。
    - **请求 (Requests)** 映射为 `*.req` 事件，属性 `mcptype=request`。
    - **响应 (Responses)** 映射为 `*.resp` 事件，属性 `mcptype=response`。
    - **关联 (Correlation)** 通过将 JSON-RPC `id` 映射到 CloudEvent `collaborationid` 来处理。
- **路由优化**: 实现了"深度内容路由提取"：
    - `params._agentId` -> CloudEvent 扩展属性 `targetagent` (P2P)。
    - `params._topic` -> CloudEvent Subject (Pub/Sub)。

### 2. 原生 Pub/Sub 与流式支持
- **Pub/Sub**: 通过将 `_topic` 映射到 CloudEvent Subject，支持 O(1) 广播复杂度。
- **流式 (Streaming)**: 支持 `message/sendStream` 操作，映射为 `.stream` 事件类型，并通过 `_seq` -> `seq` 扩展属性保证顺序。

### 3. 标准化与兼容性
- **数据模型**: 定义了符合 JSON-RPC 2.0 规范的 `JsonRpcRequest`、`JsonRpcResponse`、`JsonRpcError` POJO 对象。
- **方法定义**: 引入了 `McpMethods` 常量，支持标准操作如 `tools/call`、`resources/read`。
- **AgentCard 模型**: 实现了 `AgentCard`、`AgentSkill`、`AgentInterface`、`AgentCapabilities` 等完整的 Agent 能力描述模型。

### 4. Gateway 运行时架构 (`eventmesh-runtime`)

完整的独立 HTTP Gateway 服务，桥接外部客户端到 A2A 事件总线。

#### 核心组件

| 组件 | 职责 |
| :--- | :--- |
| `A2AGatewayServer` | Netty HTTP 服务器入口（`/a2a/*`），组装 gateway service + handler + registry |
| `A2AGatewayHttpHandler` | HTTP 请求路由，支持 SSE 流式响应、Bearer 鉴权、配额门 |
| `A2AGatewayService` | 核心编排：任务提交、按任务回复路由、响应处理、状态订阅、SSE 推送 |
| `EventMeshA2ATransport` | 将 A2A 桥接到 runtime ingress（CloudEvents-over-MQ）：精确 topic 订阅 + 拉取循环 (#5482) |
| `AgentCardRegistry` | AgentCard 注册/发现契约；`InMemoryAgentCardRegistry`（TTL 存活）与 `MetaAgentCardRegistry`（集群共享） |
| `A2AClient` | Java SDK，提供类型化 API |

#### REST API

| 方法 | 路径 | 说明 |
| :--- | :--- | :--- |
| `POST` | `/a2a/tasks` | 提交任务，body `{"targetAgent","message","sync":bool,...}`；`"sync": true` 最多等 10s 返回结果，默认异步返回 `202` + `taskId` |
| `GET` | `/a2a/tasks/{taskId}` | 查询任务状态 |
| `DELETE` | `/a2a/tasks/{taskId}` | 取消任务 |
| `GET` | `/a2a/tasks/{taskId}/wait` | 长轮询等待结果 |
| `GET` | `/a2a/tasks/{taskId}/stream` | SSE 流式推送状态更新 |
| `GET` | `/a2a/tasks` | 任务列表（支持 `status`/`agent`/`limit` 过滤） |
| `POST` | `/a2a/agents` | 注册 AgentCard（body 即卡 JSON，id 取 `card.name`；可选 `{"card":{...},"ttlMs":n}` 包装）；幂等 (#5482) |
| `GET` | `/a2a/agents` | 列出存活 agents（仅 TTL 内的卡） |
| `GET` | `/a2a/agents/{agentId}` | 查询单个 agent 卡 |
| `DELETE` | `/a2a/agents/{agentId}` | 注销 agent（也支持 `DELETE /a2a/agents?agentId=x`） |
| `POST` | `/a2a/agents/{agentId}/heartbeat` | 刷新 agent 存活窗口（body 可带 `{"ttlMs":n}`）；未知/过期返回 404，需重新注册 (#5482) |
| `GET` | `/a2a/health` | 健康探测 |

### 5. 关键改进

#### 5.1 任务 TTL 自动清理
- **问题**: 终态任务（COMPLETED/FAILED/CANCELLED）无限累积导致泄漏。
- **方案**: `TaskExpirer` 周期清理超过 TTL 的终态任务；状态由 `RocksDBTaskStore`/`MetaBackedTaskStore` 持久化。

#### 5.2 竞态条件修复
- **问题**: 同步投递的 transport 上，若 `transport.publish()` 在 `pendingTasks.put()` 之前执行，`handleResponse()` 会先于 `put()` 运行，导致 future 永不完成。
- **方案**: 严格保证 `pendingTasks.put(taskId, future)` 在 `transport.publish()` 之前执行，并添加注释说明顺序重要性。

#### 5.3 A2AClient 类型化返回
- **改进**: `getTaskStatus()` 返回 `TaskResult` 对象（而非原始 JSON 字符串），`listAgents()` 返回 `List<String>`（而非原始 JSON）。
- **兼容**: `TaskResult.data` 字段使用 `@JsonAlias("result")` 注解，兼容服务端 `result` 字段名。

#### 5.4 SSE 流式响应
- **端点**: `GET /a2a/tasks/{taskId}/stream`
- **实现**: Handler 直接写入 Netty channel（`DefaultHttpContent` chunks），返回 `null` 跳过标准 `FullHttpResponse` 路径。通过 `StatusSubscriber` 回调实时推送状态变更。

#### 5.5 使用文档
- 新建 `eventmesh-examples/.../demo/README.md`，包含架构图、API 表、curl 示例、SDK 用法、运行方式。

### 6. 测试与质量
- **协议层单元测试**: `EnhancedA2AProtocolAdaptorTest` 覆盖请求/响应循环、错误处理、通知和批处理；`A2ATopicFactoryTest` 覆盖 topic 生成与解析。
- **Gateway 运行时测试**（`eventmesh-runtime`）:
    - `A2AGatewayServiceTest` — Gateway 服务层（任务提交/响应/取消）
    - `A2AGatewayWiringTest` — 装配冒烟
    - `A2AGatewaySmokeTest` / `A2AGatewayFailureModeTest` — 冒烟与故障路径
    - `A2ATransportIngressIntegrationTest` — 真实 ingress + 内存存储上的 transport 契约（精确订阅投递、精确退订、subject 往返）(#5482)
    - `A2AEndToEndIntegrationTest` — stock runtime 全链路验收：注册 → 提交 → agent 回复 → COMPLETED (#5482)
    - `MetaAgentCardRegistryTest` / `TaskExpirerTest` — 注册表与过期清理
- **集成演示**: `McpIntegrationDemoTest`、`McpPatternsIntegrationTest`、`McpComprehensiveDemoTest`、`CloudEventsComprehensiveDemoTest`
> 早期草稿列出的 `TaskRegistryTest`、`InMemoryA2AMessageTransportTest`、`A2AGatewayEndToEndTest`、
> `A2AClientServerIntegrationTest` 与 "Total Scenarios: 73 (All Passed)" 报告对应的代码已不存在（#5482 文档对齐）。

## 下一步计划

1. **路由集成**: 更新 EventMesh Runtime Router，利用 `targetagent` 和 `a2amethod` 扩展属性实现高级路由规则。
2. **Schema 注册中心**: 实现"注册中心智能体 (Registry Agent)"，允许智能体动态发布 MCP 能力 (`methods/list`)。
3. **Sidecar 支持**: 将 A2A 适配器逻辑暴露在 Sidecar 代理中，允许非 Java 智能体通过 HTTP/JSON 交互。
4. **WebSocket 流式**: 将 SSE 扩展为双向 WebSocket，支持实时 agent 对话。

---


**Date**: 2026-06-19
**Version**: v2.0.0 (MCP Edition + Gateway Runtime)
**Status**: maintained (#5482 aligned the report with the codebase)

## Test Suite Summary

The test suite provides coverage across two layers: the **Protocol Adaptor** (JSON-RPC 2.0 & Native CloudEvents) and the **Gateway Runtime** (HTTP REST API, Task lifecycle, SSE streaming, AgentCard discovery, ingress transport contract).

### Protocol Adaptor Tests

| Test Class | Scenarios | Description |
| :--- | :--- | :--- |
| `EnhancedA2AProtocolAdaptorTest` | 11 | Unit tests covering core protocol logic, MCP parsing, Batching, Error handling, and A2A Standard Ops. |
| `McpIntegrationDemoTest` | 1 | End-to-end RPC demo using MCP (JSON-RPC). |
| `McpPatternsIntegrationTest` | 2 | End-to-end Pub/Sub and Streaming demos using MCP (JSON-RPC). |
| `McpComprehensiveDemoTest` | 4 | Validation of all 3 patterns in MCP mode. |
| `CloudEventsComprehensiveDemoTest` | 3 | Validation of all 3 patterns in Native CloudEvents mode. |
| `A2ATopicFactoryTest` | 39 | Topic naming and parsing (request/response/status topics). |

### Gateway Runtime Tests

| Test Class | Scenarios | Description |
| :--- | :--- | :--- |
| `A2AGatewayServiceTest` | 6 | Gateway service layer: task submission (sync/async), response handling, cancel, status subscription. |
| `A2AGatewayWiringTest` | 3 | Assembly smoke: boot → gateway wiring → teardown. |
| `A2AGatewaySmokeTest` / `A2AGatewayFailureModeTest` | 1+2 | REST smoke and failure paths. |
| `A2ATransportIngressIntegrationTest` | 4 | Real `UniIngressService` + memory storage: exact-topic routing, precise unsubscribe, subject round-trip (#5482). |
| `A2AEndToEndIntegrationTest` | 1 | Stock-runtime E2E: register → submit → agent reply → COMPLETED (#5482). |
| `MetaAgentCardRegistryTest` / `TaskExpirerTest` | 5+6 | Registry backend and terminal-state expiry. |

> The older `TaskRegistryTest`, `InMemoryA2AMessageTransportTest`, `A2AGatewayEndToEndTest` and
> `A2AClientServerIntegrationTest` classes (and the "Total Scenarios: 73" report) referenced code
> that no longer exists in this tree.

## Detailed Test Cases

### 1. `EnhancedA2AProtocolAdaptorTest` (Unit)
- **MCP Core**: Validated Request/Response/Notification mapping.
- **Error Handling**: Validated JSON-RPC Error object mapping.
- **Batching**: Validated JSON Array splitting.
- **Legacy Removal**: Confirmed legacy A2A format is no longer processed.
- **A2A Ops**: Verified `task/get`, `message/sendStream` mappings.

### 2. `A2ATopicFactoryTest` (Unit)
- Validated topic generation for request, response, and status topics.
- Validated topic parsing (extracting namespace, agent name, task ID, topic type).

### 3. `A2AGatewayServiceTest` (Integration)
- **Sync Task**: submitTask → publish → handleResponse → future.complete.
- **Async Task**: submitTask returns immediately, status queried separately.
- **Cancel**: cancelTask transitions state and completes future with CANCELLED.
- **Race Condition**: Verified put-before-publish ordering prevents lost responses.
- **Status Subscription**: StatusSubscriber receives state transition callbacks.

### 4. `A2ATransportIngressIntegrationTest` (Real-ingress integration, #5482)
- Exact-topic subscription delivers a reply routed via the stamped CE subject over the real `UniIngressService` (memory storage).
- `unsubscribe` removes only the requested subscription (not the client's whole set).
- The publish-side subject stamp survives the `EventMeshFrame` round-trip.
- Publishing on an unsubscribed topic does not throw (the gateway subscribes per task BEFORE publishing).

### 5. `A2AEndToEndIntegrationTest` (Stock-runtime E2E, #5482)
- Register via `POST /a2a/agents`, submit via `POST /a2a/tasks`, agent replies on the per-task response topic, task reaches `COMPLETED` with the echoed output — full wire path over `UniIngressService` + `EventMeshA2ATransport`.

### 6. `McpIntegrationDemoTest` (Integration - RPC)
- Simulated Client → EventMesh → Server flow.
- Verified correlation ID linking (`req-id` <-> `collaborationid`).

### 7. `McpPatternsIntegrationTest` (Integration - Advanced)
- **Pub/Sub**: Verified `_topic` -> `subject` mapping for Broadcast.
- **Streaming**: Verified `_seq` -> `seq` mapping for ordered chunks.

### 8. `McpComprehensiveDemoTest` (Protocol: JSON-RPC)
- **RPC**: Request/Response flow verification.
- **Pub/Sub**: Broadcast to Topic routing verification.
- **Streaming**: Sequence ID preservation verification.

### 9. `CloudEventsComprehensiveDemoTest` (Protocol: Native CloudEvents)
- **RPC**: Verified manual construction of `.req` / `.resp` CloudEvents works.
- **Pub/Sub**: Verified manual setting of `subject` works.
- **Streaming**: Verified manual setting of `seq` extension works.

## Environment

- **JDK**: Java 8 (Source/Target 1.8), Compatible with Java 21 Runtime
- **Build System**: Gradle 7.x+
- **Dependencies**: Jackson 2.18+, CloudEvents SDK 3.0+, Netty 4.1+, Apache HttpClient

## Conclusion

The A2A Protocol v2.0 implementation provides:
- **Hybrid Architecture** (MCP & CloudEvents) with all three interaction patterns (RPC, Pub/Sub, Streaming)
- **Gateway Runtime** with full REST API, SSE streaming, task lifecycle management, TTL auto-cleanup, and typed Java SDK, bridged onto the runtime ingress via `EventMeshA2ATransport` (per-task reply routing, #5482)
- Coverage by the unit/integration suites listed above (see the repo's test sources; the historical "73 scenarios" report referenced code that no longer exists)

---

---

## Task semantics contract

The A2A gateway exposes one task lifecycle contract. Every client - REST,
SSE, or the Java SDK - sees the same state machine, the same fencing rules,
and the same failure surface. The lists below are the written guarantee:
behavior changes to any row are breaking changes and must be called out in
release notes.

### Task lifecycle

Internal store states (`TaskStore.Status`): `PENDING`, `RUNNING`,
`COMPLETED`, `FAILED`, `CANCELED`. The protocol/JSON surface exposes the
legacy A2A names: `SUBMITTED`, `WORKING`, `COMPLETED`, `FAILED`,
`CANCELLED` (two L's). Mapping is 1:1 and stable.

```
SUBMITTED ──► WORKING ──► COMPLETED
    │            │  ▲
    │            ▼  │ (agent progress update)
    ├──► CANCELLED │
    │              ▼
    └─────────► FAILED
```

- `SUBMITTED` → `WORKING` happens when the agent emits a progress update;
  an agent that only replies with the final result skips `WORKING`.
- `COMPLETED` / `FAILED` / `CANCELED` are **terminal**: once the store
  holds a terminal state, a late/duplicate response, a racing cancel, or a
  restarted writer can never flip the record back (`A2AGatewayService`
  drops late responses for terminal tasks; the store's CAS rejects stale
  epochs).
- Cancellation (`DELETE /a2a/tasks/{id}`) is idempotent: cancelling a
  non-existent or already-terminal task returns `404` with
  `not_cancellable` - it never transitions a terminal record.

### Submission semantics

| Mode | Request | Reply | Timeout behavior |
| --- | --- | --- | --- |
| Sync | `POST /a2a/tasks {"sync":true}` | HTTP 200 with the final `TaskResult` after the agent replies | `.orTimeout(10s)` on the HTTP path; the gateway-wide task timeout (default 120s) auto-FAILs the store record independently of the HTTP caller |
| Async | `POST /a2a/tasks` (no `sync`) | HTTP 202 `{"taskId":…,"state":"SUBMITTED"}` immediately; poll `GET /a2a/tasks/{id}` or stream `GET /a2a/tasks/{id}/stream` | same 120s auto-FAIL |

Both modes share one code path: the task is created in the `TaskStore`
*before* the request event is published, so a submit that the gateway
accepted is always queryable.

A sync submit never blocks a Netty event loop: the reply is written from
the future's completion callback (#5483).

When an embedding installs the optional `SecurityGate` on the HTTP handler,
each in-flight submission holds one `BACKLOG` slot. An HTTP 202, a client
disconnect or a synchronous HTTP 504 does not return it. The gateway returns
the slot on rejection, completion, cancellation, task timeout or shutdown.
The built-in quota manager tracks these slots locally, not across restarts
or gateway instances.

### Failure surface (HTTP)

| Condition | Status | Body |
| --- | --- | --- |
| Malformed JSON body / missing `targetAgent` or `message` / wrong-typed fields / unknown agent | `400` | `{"error":"bad_request","message":…}` |
| Wrong or missing bearer token (when `a2a.auth.token` is configured) | `401` | `{"error":"unauthorized"}` |
| Unknown task id (GET), unknown or expired agent (heartbeat/card GET) | `404` | `{"error":"not_found"/"not_cancellable"}` |
| Task store backend down (e.g. Meta partitioned) at submit | `500` | `{"error":"internal","message":"task submission failed"}` |
| Sync submit exceeding 10s | `504` | `{"error":"timeout"}` |

The 400-vs-500 split is contract: caller errors (bad input, unknown agent)
are 400 and **must not** be retried unchanged; a 500 at submit means the
task record was **not** created (verified by the multi-instance HA test:
`realMeta` stays empty when the outage is open), so a safe retry after
recovery will not duplicate the task.

### Epoch fencing (multi-instance)

Every task record carries a `taskEpoch` assigned at creation:
`(bootMillis << 20) | (per-process counter & 0xFFFFF)`. Every status
update is a compare-and-swap (`MetaStore.tryAcquire`) carrying the epoch
the writer last observed:

- a writer whose epoch is stale (e.g. an instance that restarted, or
  replayed an old snapshot) gets `updateStatus == false` and cannot
  overwrite the live record;
- a late agent response racing a FAILED/CANCELED transition is dropped
  before it ever reaches the store (terminal-state guard);
- cancellation on another instance is rejected the same way.

This is what makes the gateway safe to run as several instances against
one Meta store: failover never resurrects a completed task or clobbers a
fresh writer.

### Local restart recovery

On startup, the exclusive RocksDB store returns pending and running tasks
owned by the same gateway ID. Reopen the same data directory with the same
gateway ID, namespace and timeout. The gateway restores response and status
subscriptions and cancellation, without sending the request to the agent again.
The remaining timeout is the configured budget minus time since creation,
including downtime. Overdue tasks fail at startup. A subscription error aborts
startup and removes partial subscriptions so recovery can be retried.

This does not replay a lost reply, resume an HTTP connection, or reconstruct
in-memory quota reservations. Shared Meta stores do not opt into local
recovery: a matching gateway port is not proof of exclusive ownership.

### Agent discovery and liveness

- The in-memory registry applies the liveness TTL (90s by default).
  Heartbeats refresh it; a `404` requires a fresh registration.
- The optional Meta registry shares cards across gateways and retains them
  until deletion. Heartbeat success there does not imply TTL enforcement.
- Submits to an unregistered agent fail fast with `400` (not a timeout):
  the gateway checks `isAgentRegistered` before creating any task.

### Expiry vs. timeout (two different reapers)

| | Task timeout (`A2AGatewayService`) | Task reaper (`TaskExpirer`) |
| --- | --- | --- |
| Catches | in-flight tasks that miss the response window | terminal tasks nobody retired |
| Default | 120s, auto-FAILs the record | opt-in; scans every 60s, expires idle > 24h |
| Scope | always on | must be explicitly started (deployment choice) |

The application starts the reaper when it enables the gateway. Embedders can
start it separately. Retention uses `TaskStore.expireTerminal`; custom stores
must implement this method to participate. The default removes nothing rather
than deleting live work. The explicit `expireStale` operation still covers all
statuses and is not used for scheduled retention.

### Where the semantics are enforced (and tested)

| Guarantee | Enforcement | Test |
| --- | --- | --- |
| Accepted submit is queryable | create-before-publish ordering | `A2AEndToEndIntegrationTest` |
| Terminal states are final | terminal guard + epoch CAS | `A2AGatewaySyncSubmitNonBlockingTest`, `A2aMultiInstanceHaIntegrationTest` |
| Stale writer cannot flip a live record | `taskEpoch` CAS in `MetaBackedTaskStore` | `A2aMultiInstanceHaIntegrationTest#staleEpochWriterCannotFlipTaskStatus` |
| Meta outage surfaces (no silent drop) | submit failure mapping to 5xx | `A2aMultiInstanceHaIntegrationTest#metaOutageOnSubmittingInstanceSurfacesFailureAndRecovers` |
| Cards visible across instances | prefix-watch cache in `MetaAgentCardRegistry` | `A2aMultiInstanceHaIntegrationTest#agentCardRegisteredOnAIsVisibleOnB` |
| Cross-instance roundtrip completes | `EventMeshA2ATransport` exact-topic routing (#5482) | `A2aMultiInstanceHaIntegrationTest#crossInstanceTaskRoundtripCompletes` |
| Late response cannot un-fail a task | `A2AGatewayService` response guard | `A2AGatewayFailureModeTest` |
## Related capabilities

The A2A protocol is one half of EventMesh's agent story; the other half is the
**streaming agent runtime** ([`eventmesh-agent-runtime`](../feature/agent-tools.md)):

- **A2A (this page)** — agent-*to*-agent collaboration: MCP / JSON-RPC 2.0 method calls,
  task lifecycle, AgentCard discovery, SSE streaming between agents.
- **[Streaming agent + tools](agent-tools.md)** — agent-*to*-LLM: OpenAI-compatible
  streaming sessions with a function-calling tool loop. Any connector plugin doubles as an
  agent tool; custom tools ship as [`eventmesh-agent-plugin/`](../../eventmesh-agent-plugin/)
  jars; topics can trigger agents as events (`agent.subscribe.topics`) with decisions
  published back onto the mesh for sink delivery.

Typical composition: an A2A orchestrator agent delegates a specialist task; the specialist
(a streaming agent) answers using its tools (e.g. the shipped `http-fetch` plugin or a
connector-backed write tool); the result flows back over A2A to the requester.

---

## 7. Usage Guide (integrated from README.md)

## 使用指南

### 1. 作为 Client 发起 MCP 调用

将 JSON-RPC 载荷包装为带 `protocol=A2A` 扩展的 CloudEvent，然后通过 EventMesh SDK 发布：

```java
// 1. 构造 MCP Request JSON（JSON-RPC 2.0）
Map<String, Object> params = new HashMap<>();
params.put("name", "weather");
params.put("_agentId", "weather-agent"); // 路由提示

Map<String, Object> request = new HashMap<>();
request.put("jsonrpc", "2.0");
request.put("method", "tools/call");
request.put("params", params);
request.put("id", "req-001");

// 2. 包装为 CloudEvent：类型前缀 org.apache.eventmesh.a2a. 加上
//    protocol=A2A 扩展会触发 A2A 适配器
CloudEvent event = CloudEventBuilder.v1()
    .withId("req-001")
    .withSource(URI.create("mcp-client"))
    .withType("org.apache.eventmesh.a2a.tools.call.req")
    .withSubject("org.apache.eventmesh.a2a.tools.call.req") // 目标 topic，取服务端订阅的主题
    .withDataContentType("application/cloudevents+json")     // 必须显式设置，否则 HTTP SDK 解析格式时 NPE
    .withData(JsonUtils.toJSONString(request).getBytes(StandardCharsets.UTF_8))
    .withExtension("protocol", "A2A")
    .withExtension("mcptype", "request")                    // 服务端按此扩展分发，缺失会被忽略
    .withExtension("a2amethod", "tools/call")              // 适配器从 JSON-RPC 解析出的方法名，直发 CloudEvent 时需自己填
    .withExtension("targetagent", "weather-agent")          // 对应 params._agentId 的 P2P 路由
    .build();

// 3. 通过 EventMesh SDK 发送
eventMeshProducer.publish(event);
```

> 注意：`A2AProtocolTransportObject` 是适配器内部类型（`EnhancedA2AProtocolAdaptor`
> 的私有内部类），不属于公开 SDK API，无法直接 `new`。客户端请按上面的方式发布
> CloudEvent。可运行的完整示例见
> `eventmesh-examples/src/main/java/org/apache/eventmesh/a2a/demo/mcp/McpCaller.java`。

### 2. 作为 Server 处理请求

订阅相应的主题，处理业务逻辑，并发送回响应：

```java
// 1. 订阅 MCP Request 主题
eventMeshConsumer.subscribe("org.apache.eventmesh.a2a.tools.call.req");

// 2. 收到消息后处理...
public void handle(CloudEvent event) {
    // 解包 Request
    String reqJson = new String(event.getData().toBytes());
    // ... 执行业务逻辑 ...

    // 3. 构造 Response（JSON-RPC 2.0，回传相同的 id）
    Map<String, Object> response = new HashMap<>();
    response.put("jsonrpc", "2.0");
    response.put("result", Map.of("text", "Sunny"));
    response.put("id", event.getId());

    // 4. 以响应类型发布回 EventMesh
    CloudEvent respEvent = CloudEventBuilder.v1()
        .withId(UUID.randomUUID().toString())
        .withSource(URI.create("mcp-server"))
        .withType("org.apache.eventmesh.a2a.common.response")
        .withSubject("org.apache.eventmesh.a2a.common.response") // 调用方订阅的响应 topic
        .withDataContentType("application/cloudevents+json")
        .withData(JsonUtils.toJSONString(response).getBytes(StandardCharsets.UTF_8))
        .withExtension("protocol", "A2A")
        .withExtension("mcptype", "response")                    // 与请求对称，调用方按此识别响应
        .withExtension("collaborationid", event.getId())         // 回填请求 id，调用方据此配对
        .build();

    eventMeshProducer.publish(respEvent);
}
```

请求与响应两侧的 `mcptype`、`a2amethod`、`targetagent`、`collaborationid` 都是在
JSON-RPC 与 CloudEvent 之间转换时由适配器补上的（见
`EnhancedA2AProtocolAdaptor`）。直接构造 CloudEvent 的客户端和示例代码不经过那次转换，
这些扩展必须自己设置，否则对端的 `handleCallback` 取不到 `mcptype`，消息会被当作
未知类型丢弃。

### 3. 通过 Gateway REST API 交互

A2A Gateway 提供完整的 REST API，支持非 Java 客户端通过 HTTP 交互：

```bash
# 同步提交 task（body 中 "sync": true，最多等 10s）
curl -X POST 'http://localhost:10108/a2a/tasks' \
  -H 'Content-Type: application/json' \
  -d '{"targetAgent":"weather-agent","message":"Beijing","sync":true}'

# 异步提交 task（默认，返回 202 + taskId）
curl -X POST 'http://localhost:10108/a2a/tasks' \
  -H 'Content-Type: application/json' \
  -d '{"targetAgent":"weather-agent","message":"Shanghai"}'

# 查询状态
curl http://localhost:10108/a2a/tasks/{taskId}

# 列出 tasks（支持 state/limit/offset）
curl 'http://localhost:10108/a2a/tasks?state=COMPLETED&limit=20&offset=0'

# SSE 流式推送（含 heartbeat 保活）
curl -N http://localhost:10108/a2a/tasks/{taskId}/stream

# 健康检查
curl http://localhost:10108/a2a/health

# 列出 agents
curl http://localhost:10108/a2a/agents

# 注册 AgentCard（body 即卡 JSON，id 取 card.name；可选 {"card":{...},"ttlMs":n} 包装）
curl -X POST 'http://localhost:10108/a2a/agents' \
  -H 'Content-Type: application/json' \
  -d '{"name":"my-agent","description":"echo","version":"1.0.0"}'

# Agent 心跳（默认 TTL 90s；未知/过期返回 404，需重新注册）
curl -X POST 'http://localhost:10108/a2a/agents/my-agent/heartbeat'
```

#### REST API 端点列表

| 方法 | 路径 | 说明 |
|------|------|------|
| POST | `/a2a/tasks` | 提交 task；`"sync": true` 同步等待结果（≤10s），默认异步返回 `202` + `taskId` |
| GET | `/a2a/tasks?state=&limit=&offset=` | 分页列出 tasks，可按状态过滤 |
| GET | `/a2a/tasks/{taskId}` | 查询 task 状态 |
| DELETE | `/a2a/tasks/{taskId}` | 取消 task |
| GET | `/a2a/tasks/{taskId}/wait` | 长轮询等待 task 结果 |
| GET | `/a2a/tasks/{taskId}/stream` | SSE 流式推送 task 状态更新 |
| GET | `/a2a/agents` | 列出存活 agents（仅 TTL 内的卡） |
| POST | `/a2a/agents` | 注册 AgentCard（幂等；id = `card.name`） |
| GET | `/a2a/agents/{agentId}` | 查询单个 agent 卡 |
| DELETE | `/a2a/agents/{agentId}` | 注销 agent（也支持 `?agentId=x`） |
| POST | `/a2a/agents/{agentId}/heartbeat` | Agent 心跳（刷新存活窗口） |
| GET | `/a2a/health` | 健康检查 |

> 旧草稿中的 `POST /a2a/tasks?mode=sync|async`（query 方式）、`POST /a2a/heartbeat`、
> `GET /a2a/cards/list`、`POST /a2a/cards/card/{org}/{unit}/{agent}` 路由在交付的 handler 中并不存在。

新版 Java SDK 为每个实例生成独立 UUID，在注册、心跳、注销请求中携带 `X-EventMesh-Registration-Id`。无该头的旧客户端共用一个独立的旧版注册槽。请先升级网关，再滚动升级 SDK。发现列表按名称去重；同名实例应提供兼容的能力，详情展示按 UUID 字典序最大的存活副本。内存模式按副本续期，Meta 模式仍需显式注销，不支持自动过期。每个实例应使用独立的传输 clientId；请求在同名订阅间负载均衡，重投仍需业务幂等。

### 4. 使用 A2AClient Java SDK

```java
A2AClient client = A2AClient.builder()
    .gatewayUrl("http://localhost:10108")
    .namespace("global")
    .agentName("my-agent")
    .agentCard(card)
    .bearerToken(token)
    .heartbeatInterval(30_000)
    .build();

client.start();

// 同步 task（返回类型化 TaskResult）
TaskResult result = client.sendTaskSync("weather-agent", "Beijing", null);

// 异步 task（返回 taskId）
String taskId = client.sendTaskAsync("weather-agent", "Shanghai", null);

// 查询状态
TaskResult status = client.getTaskStatus(taskId);

// 取消
boolean cancelled = client.cancelTask(taskId);

// 列出 agents（返回 List<String>）
List<String> agents = client.listAgents();

client.shutdown();
```

### 异步重试

调用 `client.sendTaskAsyncWithId("order-42", "weather-agent", "Shanghai")` 或在异步 POST 请求体中传 `taskId`。调用方在共享存储范围内分配全局唯一 ID（1–64 位，首位为字母或数字，其余可含点、下划线和连字符，保留 `task-` 前缀给服务端）。此模式不支持父任务或上下文。先升级网关，再启用客户端重试。

任务记录存在期间，重试相同目标和消息返回 202 和同一任务 ID，内容冲突返回 409。通过 GET 确认最终状态；202 不表示代理已成功执行。清理记录后不再去重。消息重投及业务副作用仍需代理按任务 ID 幂等处理。

## 扩展开发

### 自定义 MCP 方法

A2A 协议不限制 method 的名称。您可以定义自己的业务方法，例如 `agents/negotiate` 或 `tasks/submit`。EventMesh 会自动将其映射为 CloudEvent 类型 `org.apache.eventmesh.a2a.agents.negotiate.req`。

### 集成 LangChain / AutoGen

由于 A2A 兼容标准的 JSON-RPC 2.0，您可以轻松编写适配器，将 LangChain 的 Tool 调用转换为 EventMesh 消息，从而让您的 LLM 应用具备分布式、异步的通信能力。

## 版本历史

- **v2.0.0**: 全面拥抱 MCP (Model Context Protocol)
  - 引入 `EnhancedA2AProtocolAdaptor`，支持 JSON-RPC 2.0。
  - 实现异步 RPC over CloudEvents 模式。
  - 支持 Request/Response 自动识别与语义映射。
  - 保留对 Legacy A2A 协议的完全兼容。

- **v2.1.0**: Gateway 运行时架构
  - 新增 `A2AGatewayServer` (Netty HTTP) 独立 Gateway 服务。
  - 任务状态机 + 终态 TTL 清理（`TaskExpirer`），状态由 `TaskStore` 持久化（RocksDB / Meta）。
  - 支持 SSE 流式响应 (`GET /a2a/tasks/{taskId}/stream`)。
  - `A2AClient` SDK 返回类型化对象 (`TaskResult`, `List<String>`)。
  - 修复 `pendingTasks` 竞态条件（put-before-publish）。
  - AgentCard 注册、发现、心跳管理（`POST /a2a/agents` + heartbeat，#5482）。
  - 按任务精确订阅回复路由（替代不可路由的 `+` 通配，#5482）。

## 贡献指南

欢迎贡献代码和文档！请参考以下步骤：

1. Fork项目仓库
2. 创建功能分支
3. 提交代码更改
4. 创建Pull Request

## 许可证

Apache License 2.0

## 联系方式

- 项目主页: https://eventmesh.apache.org
- 问题反馈: https://github.com/apache/eventmesh/issues
- 邮件列表: dev@eventmesh.apache.org
