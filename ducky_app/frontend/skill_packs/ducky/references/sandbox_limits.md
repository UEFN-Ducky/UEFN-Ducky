---
description: "Sandbox limits: check memory and CPU with sandbox_stats, change one cap with sandbox_limits, the fixed numbers (services, ports, stacks, file sizes) and what to do at each, what never works"
metadata:
  order: 6
  label: "Sandbox: memory, CPU and limits"
  default_enabled: false
  load_condition: "A sandbox run is slow, a service or app died (exit 137), sizing a test run, changing a memory or CPU cap, or an answer says too many, too big or at most"
---

## Memory and CPU

1. **Slow, or something died:** `sandbox_stats()` first, before blaming the code. Exit 137 with
   'stopped by its memory cap' is the cap, not a bug.
2. **One cap** for a service, an app or a cluster: `sandbox_limits(name, memory_mb, cpus)`, no need
   to ask. The budgets, one per project too, are the person's (Sandbox tab, Limits… in the bottom bar's … menu): ask before
   raising one with `ducky_settings_set`.
3. **Cheap habits:** `sandbox_kube_apply` before a real cluster; `sandbox_stack_down` and
   `sandbox_k8s_stop` when done; `-alpine` or `-slim` base images; `mem_limit` in the compose file
   for a known hungry service; `sandbox_stats(seconds=20)` to size a test run.
4. **Updating a running stack:** change the code or the compose file and call `sandbox_stack_up`
   again: only changed services restart. A new image for a cluster: `sandbox_image_build`, then `sandbox_k8s_load`.
5. The Linux VM stops by itself after the idle time and when Ducky closes, unless a container works
   in it. Podman updates with Ducky: never install or download an engine.

Example: test run slow? `sandbox_stats(seconds=20)` says `shop/api` is at 96% of its cap: `sandbox_limits("shop/api", memory_mb=1024)`.

## The numbers

| Limit | At most | What to do at it |
|---|---|---|
| Services in one stack | 50 | split it into two stacks on one shared network |
| Copies of one service | 5 | give the service more memory or CPU instead |
| Published ports in one stack | 50 | publish only what is opened from this PC; services reach each other by name |
| Stacks of one chat | 4 | `sandbox_stack_down` one you are done with |
| Shared networks of one chat | 4 | leave one on the Networks page |
| Clusters on this PC | 2 | `sandbox_k8s_stop` yours, or use `sandbox_kube_apply` |
| Nodes in one cluster | 3 | test with fewer; more nodes share the same budget |
| Documents in one Kubernetes file | 20 | split the file |
| Size of one Kubernetes file, MB | 1 | split the file |
| Programs started in one chat | 8 | `sandbox_stop` one |
| Log lines in one answer | 5000 | name the service, or ask for fewer lines |
| Seconds one stats call measures | 30 | use `range="1h"` for longer |
| Days the use history is kept | 7 | save the figures you need for longer |
| Hours one build may take | 6 | build in stages |
| File copied out of a container, MB | 64 | write it to a volume and ask the person to export it |
| File the person edits in a container, MB | 1 | change it with a command, or copy it in |
| Files in one copied or deleted folder | 50000 | copy a part of it, or use a volume |
| Size of one copied folder, GB | 1 | copy a part of it, or use a volume |
| Connections at once through one opened port | 64 | run the load test inside the sandbox |
| Network sockets of one program | 1500 | find the loop that reconnects without closing |
| Least memory cap, MB | 64 | give it more |

## What never works, and the way that does

- **Host networking, `--privileged`, added capabilities:** never, for anyone. Services reach each
  other by name on the stack's network; to open one on this PC use `ports` or `sandbox_publish`.
- **Ports:** a port you open is on this PC only, never on the network. The person can open one to
  the home network for a while (Ports card).
- **Network rules** know names, for HTTP and HTTPS only: with a rule set, UDP, ping and plain
  addresses don't pass. Native apps have all of the internet or none, no list of names. A cluster
  needs the project's rule to be open.
- **GPU:** on Windows with an NVIDIA card, once the person allows it for the project. Linux runs
  the containers in a VM without a GPU.
- **A Linux machine of its own:** off by default; the person can give a sandbox one (its Details, Own
  machine), at most 3 on this PC. The cluster stays shared, and shared networks and local models
  don't reach into it.
- **The slow VM:** a Linux PC without KVM can run containers without the processor's help, several
  times slower. Give steps more time, prefer small images, skip the cluster.
- **Mac and Windows on ARM:** nearly everything works there too. Off on a Mac: the graphics card in
  containers and linked WSL distros. Off on Windows on ARM: Kubernetes clusters, use
  `sandbox_kube_apply`. The answer has `later: true` and the reason: tell the person that sentence
  and take the way without the feature.
