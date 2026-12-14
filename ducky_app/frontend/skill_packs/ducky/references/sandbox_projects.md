---
description: "Sandbox projects: one saved server, a compose stack, shared networks, Kubernetes files and a real cluster; then find, change, fix and roll back a chat's own services"
metadata:
  order: 5
  label: "Sandbox: stacks, networks, Kubernetes"
  default_enabled: false
  load_condition: "Running a server or several services together (web, API, database), a compose.yaml, joining another chat's stack, Kubernetes manifests, a Helm chart or an Ingress; a sandbox service that fails, is unhealthy or needs a change or a rollback"
---

## Not in this version of Ducky

Compose stacks (`sandbox_stack_up`, `sandbox_stack_down`, `sandbox_stack_logs`), Kubernetes files
(`sandbox_kube_apply`), the real cluster (`sandbox_k8s_start`, `sandbox_k8s`, `sandbox_k8s_load`,
`sandbox_k8s_stop`) and a Linux OS for the sandbox are left out of this version. Those tools are
not offered, and a call answers one sentence. Today: one saved server from an image (the first
row below), or one command in an image with `sandbox_run(command, image)`. For several services,
run each as its own saved server. The parts below about stacks, Kubernetes and clusters describe
the version that brings them back.

## Pick the smallest thing that works

Use the chat's existing sandbox and services first (`sandbox_inventory()`); never start a
second copy of something already there. Each step up costs more memory and time:

| Task | Tool | Cost |
|---|---|---|
| One saved server from an image | `sandbox_project_preview(service, image)` then `sandbox_container_create(revision)` | one container |
| Several services | `compose.yaml` + `sandbox_stack_up` (below) | one per service |
| Check Kubernetes manifests | `sandbox_kube_apply(file)` | one per pod, no cluster |
| Helm chart or Ingress | `sandbox_k8s_start()` | 1-2 GB, clusters budget |

Agents may call every tool here; changes show the person an Allow card first. Only the person,
in the Sandbox tab: signing in to a private registry, deleting a volume, backing a volume up or
restoring it, and freeing disk. Never ask for a registry password or token in chat: say
"sign in to <registry> in the Sandbox tab", then retry the pull.

## Stacks, networks and Kubernetes

Never run `docker`, `docker compose`, `kubectl` or `helm` in a terminal: walled code never talks
to a container engine. Use these tools; they check the file first.

**Several services:** write `compose.yaml` in the sandbox's `work` folder, then
`sandbox_stack_up(file, name)`. Services reach each other by service name (`db:5432`); ports
are published on `127.0.0.1` only. The check refuses, with the line to fix:
- a volume or bind mount from a folder outside the sandbox (it would reach the person's files);
- `privileged: true`, `cap_add`, devices (they break the wall);
- `network_mode: host` (it bypasses the stack's own network);
- an `env_file` outside the sandbox (secrets stay where the person put them).

**Logs and stopping:** `sandbox_stack_logs(name, service?)` for logs. Stopping keeps the
containers; `sandbox_stack_down(name)` removes the containers and keeps named volumes (data).

**Two chats' stacks:** `sandbox_network_join(name)` in both chats puts them on one network.
Only on purpose, and tell the person: each chat can then reach the other's services.

**Kubernetes files without a cluster:** `sandbox_kube_apply(file)` runs Deployments, Pods and
Services as containers: one copy of each pod (replicas ignored), no Service load balancing,
no Ingress or Helm. Enough to check manifests and talk to the app.

**A real cluster:** only when a Helm chart or an Ingress needs it (it costs 1-2 GB of memory
from the clusters budget).
1. `sandbox_k8s_start()`
2. `sandbox_k8s('kubectl apply -f k8s/')` or `sandbox_k8s('helm install app ./chart')`
3. An image built with `sandbox_image_build`: `sandbox_k8s_load(tag)` before deploying it.
4. Test inside: `sandbox_k8s('kubectl exec deploy/api -- curl -s localhost:8000/health')`.
5. `sandbox_k8s_stop()` only to tear down a disposable cluster the person asked to drop.

**Example:** API + frontend + database: one `compose.yaml`, one `sandbox_stack_up`.
```yaml
services:
  web: {build: ./web, ports: ["8080:80"], depends_on: [api]}
  api: {build: ./api, environment: {DB_URL: "postgres://app:app@db:5432/app"}}
  db:  {image: postgres:16, environment: {POSTGRES_PASSWORD: app, POSTGRES_USER: app}, volumes: [dbdata:/var/lib/postgresql/data]}
volumes: {dbdata: {}}
```
`sandbox_stack_up("compose.yaml", "shop")` answers each service's state and
`web -> http://127.0.0.1:8080`; open that in the Browser tab.

## Change, check and recover a service

Every tool sees only this chat's services: another chat's name or job answers `not_found`.
1. **Inventory:** `sandbox_inventory(kind="service")` lists names, `state` and `health`;
   `stale: true` means not read for a minute. Pages: pass `next_cursor` back as `cursor`.
2. **Preview:** `sandbox_project_preview(service="api", image="shop/api:2")` (or
   `files=["api/Dockerfile"]`, never both) answers `revision` and `changes`, valid 10 minutes.
3. **Apply:** new service `sandbox_container_create(revision="<revision>")`; existing one
   `sandbox_service_action(name="api", action="rebuild", revision="<revision>")`. Only `api`
   changes. A repeat gives back the same job; it never builds twice.
4. **Job:** `sandbox_job_status(id="<job_id>")` until `phase` is `succeeded` or a failure;
   `sandbox_job_cancel(id=<job_id>)` stops only your own job.
5. **Ready and stats:** `sandbox_inspect_service(name="api")` gives `health`, `ports`,
   `size_bytes` and the last 20 log lines; memory and CPU: `sandbox_stats()`.
6. **Stop:** `sandbox_service_action(name="db", action="stop")` keeps the container and its
   volumes; `start` brings it back as it was. Nothing an agent calls deletes data.

**Actions:** `start`, `stop`, `restart`, `rebuild`, `recover`; anything else is `bad_action`.
No free engine flags (`--privileged`, `-v`, `down -v`): an image is `name:tag` or
`name@sha256:…`, files are paths inside the project.

**Failure codes, what to do:** `not_ready` (services aren't running in this Ducky: say so,
don't retry in a loop) · `preview_stale` (the service or a neighbour changed: preview again) ·
`preview_expired` (preview again) · `needs_preview` (rebuild without a revision) ·
`failed` (read `outcome.stderr` and `progress`, fix the cause) · `interrupted` (call the same
action again; it runs once) · `uncertain` (check `sandbox_inventory` before anything else).

**Investigate, then one targeted fix.** Read before you act:
`sandbox_events(name="api")` and `sandbox_inspect_service(name="api")` first. Example: `api`
shows `unhealthy`; events say `readiness failed`; the log ends with `connection refused
db:5432`; `db` is `stopped`. The fix is `sandbox_service_action(name="db", action="start")`,
not a rebuild of `api`. Confirm with `sandbox_inspect_service(name="api")` again.

**Back to the previous version:** preview the old image,
`sandbox_project_preview(service="api", image="shop/api:1")`, then rebuild with that revision.
Rollback brings back the image, not data: a volume the new version changed stays changed, so
ask the person to back the volume up in the Sandbox tab before a risky change. Before a big
pull or build, check `size_bytes` with `sandbox_inspect_service` and tell the
person what it costs; freeing disk is theirs.
