# 0041. Reuse repeated unnamed reads on the same backend

Status: accepted

## Context

An unnamed Parse can force PostgreSQL to repeat expensive planning at
each Bind. Naming every Parse previously let one-off SQL displace the
application's prepared statements.

## Decision

Start with three occurrences and eight adaptive slots per physical connection.
The configuration document accepts independent startup settings for the
threshold and the slot count. Zero in either field disables admission.
Keep a separate candidate LRU so that only promoted queries evict plans.
Match exact SQL and declared OIDs within one client and backend.
Limit each key to 4096 bytes. Restrict synthetic ParseComplete to a leading
read on an idle checkout. Insert the name directly in the outgoing prefix.

## Consequences

A different borrower, settings replay, failed exchange, or unrelated query
can invalidate the mappings. Reclaim backend names by closing a slot before
its next Parse. Physical plans can use substantial server memory even when
the result streams through bounded proxy buffers. PostgreSQL may choose a
generic plan after repeated executions and may reject a changed result shape.
Operators can disable promotion for workloads requiring fresh planning.
