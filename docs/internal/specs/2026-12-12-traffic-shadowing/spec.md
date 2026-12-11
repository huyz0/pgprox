# Selective traffic shadowing

Operators can exercise an isolated PostgreSQL deployment with an explicitly authorized sample of application traffic. The live backend determines every client response.

* Given an approved tenant and target, selected sessions or complete transactions exercise the shadow with the same inputs and PostgreSQL session state.
* Given a slow, revoked, or failed shadow, live service continues. Wait mode adds at most its configured delay. Durable replay stops at an uncertain write and reports its identity.
* Given an opt-in replication connection, only the live server receives the connection and stream.
