# Resolver verification

- Tier 1 validates configuration, grant translation, provider failures, and credential refresh isolated by grant scope and failover generation.
- Tier 1 tests the existing login and failover paths with their in-memory dependencies. Malformed or late replies must never replace usable state.
- Tier 2 loads a WASI component and a Linux `.so`, verifies incompatible artifacts, and checks independent WASI capabilities. Fixtures use synthetic credentials.
- End-to-end starts each plugin mode without a sidecar, moves a shared primary, and verifies two established sessions use separate refreshed credentials. The default chart and sidecar suite guard compatibility.
