# A2A readiness decision

**Decision: keep A2A Experimental.** [Issue #5347](https://github.com/apache/eventmesh/issues/5347)
tracks the remaining release evidence. A single green run is not a Beta decision.

The in-process checks cover the application contract. The [D2b suite](a2a-protocol/README.md)
adds a live Nacos store, Kafka and three runtime instances. The container integration
workflow runs it on relevant pull requests, weekly and on manual selection of the
A2A suite. A failed or skipped scenario is not evidence of a successful drill.

Before proposing Beta, record the release boundaries and CI run links in #5347,
review any outages and reruns, and demonstrate all four scenarios passing for at
least one full release cycle. Then review this decision explicitly. Neither this
suite nor that observation period establishes a production latency guarantee,
exactly-once delivery or tolerance of total metadata loss.
