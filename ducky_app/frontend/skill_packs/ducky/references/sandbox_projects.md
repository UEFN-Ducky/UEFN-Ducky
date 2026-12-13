---
description: "Sandbox projects: several services as a compose stack, shared networks between chats, Kubernetes files and a real cluster"
metadata:
  order: 5
  label: "Sandbox: stacks, networks, Kubernetes"
  default_enabled: false
  load_condition: "Running several services together (web, API, database), a compose.yaml, joining another chat's stack, Kubernetes manifests, a Helm chart or an Ingress"
---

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
