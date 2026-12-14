---
description: "Sandbox limits: check memory and CPU with sandbox_stats, change one cap with sandbox_limits, habits that keep the PC fast"
metadata:
  order: 6
  label: "Sandbox: memory and CPU"
  default_enabled: false
  load_condition: "A sandbox run is slow, a service or app died (exit 137), sizing a test run, or changing a memory or CPU cap"
---

## Memory and CPU

Compose stacks, Kubernetes files and clusters are not in this version of Ducky: their tools are
not offered. Points 3 and 4 name them for the version that brings them back; today they apply to
saved servers and image runs.

1. **Slow, or something died:** `sandbox_stats()` first, before blaming the code. Exit 137 with
   'stopped by its memory cap' is the cap, not a bug.
2. **One cap** for a service, an app or a cluster: `sandbox_limits(name, memory_mb, cpus)`, no need
   to ask. The budgets are the person's (Sandbox tab, Limits…): ask before raising one with `ducky_settings_set`.
3. **Cheap habits:** `sandbox_kube_apply` before a real cluster; `sandbox_stack_down` and
   `sandbox_k8s_stop` when done; `-alpine` or `-slim` base images; `mem_limit` in the compose file
   for a known hungry service; `sandbox_stats(seconds=20)` to size a test run.
4. **Updating a running stack:** change the code or the compose file and call `sandbox_stack_up`
   again: only changed services restart. A new image for a cluster: `sandbox_image_build`, then `sandbox_k8s_load`.
5. The Linux VM stops by itself after the idle time, and Podman updates with Ducky: never install
   or download an engine.

Example: test run slow? `sandbox_stats(seconds=20)` says `shop/api` is at 96% of its cap: `sandbox_limits("shop/api", memory_mb=1024)`.
