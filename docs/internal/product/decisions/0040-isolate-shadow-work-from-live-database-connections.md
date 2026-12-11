# 0040. Shadow work uses dedicated connections

Status: accepted

## Context

Migration tests need to send representative work to a second database while the live connection retains authority for replies. Some deployments need transaction state, write effects, or delivery after a restart.

## Decision

Shadow work uses an operator-approved target, dedicated credentials, and bounded capacity. The shadow consumes ordered protocol work from authenticated sessions and reports command outcomes. Disk-backed delivery records write intent before replay and stalls a stream if its outcome becomes uncertain.

## Consequences

Temporary tables and other backend-local state depend on the lifetime of the shadow connection. A shadow stream that cannot reconstruct the required state stops. The operator provisions isolated deployments and encrypted volumes when enabling writes or durable delivery.

## Alternatives rejected

Synchronous dual execution simplifies comparison timing but puts the shadow on the live availability path. Best effort is the default. Operators can choose bounded waiting for an individual profile.
