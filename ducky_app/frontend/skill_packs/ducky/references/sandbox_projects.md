---
description: "Sandbox projects: one saved server, a compose stack, jobs, open ports, image checks, local AI models, Kubernetes files and a real cluster; then find, change, fix and roll back a chat's own services"
metadata:
  order: 5
  label: "Sandbox: stacks, networks, Kubernetes"
  default_enabled: false
  load_condition: "Running a server or several services together (web, API, database), a compose.yaml, a migration in a stack, opening a port, checking or searching an image, a local AI model, Kubernetes manifests, a Helm chart or an Ingress; a sandbox service that fails, is unhealthy or needs a change or a rollback"
---

## Pick the smallest thing that works

Use the chat's existing sandbox and services first (`sandbox_inventory()`); never start a
second copy of something already there. Each step up costs more memory and time:

| Task | Tool | Cost |
|---|---|---|
| One Linux command | `sandbox_run(command, image)` | gone when it ends |
| One saved server from an image | `sandbox_project_preview(service, image)` then `sandbox_container_create(revision)` | one container |
| Several services | `compose.yaml` + `sandbox_stack_up` (below) | one per service |
| Check Kubernetes manifests | `sandbox_kube_apply(file)` | one per pod, no cluster |
| Helm chart or Ingress | `sandbox_k8s_start()` | 1-2 GB, clusters budget |

Never run `docker`, `docker compose`, `kubectl` or `helm` in a terminal: walled code never talks
to a container engine. Someone who knows Docker's commands: `skill_read_subskill("ducky", "sandbox_from_docker")`.
An answer with `later: true` means the feature can't work on this system (Mac, Windows on
ARM): say its reason in one sentence and go on without it.

## What only the person can do

Changes show the person an Allow card first. These are never yours, card or not; name the place
and go on with other work:
- **GPU:** ask with `ducky_ask_user`, the question's `id` = `gpu_switch` and one option "Not now": the
  card has the project's GPU switch and only their click turns it on. Answered `on`: start the
  containers again, they get the GPU when they are made (`/dev/dxg`).
- **Off until they turn it on:** devices (the project's Details), a port on the home
  network (Ports), one more read-only folder, their own WSL distros, their own kubectl, their own
  tools on the engine (Settings).
- **Rules:** which addresses a project may reach (Networks), which images are allowed. Refused by
  a rule? Name the address or image, never look for a way around.
- **Data and sign-ins:** deleting, backing up (also every day or week by itself) or restoring a
  volume, freeing disk, signing in to a registry, saving a secret. Never ask for a password, key or token in chat: say
  "sign in to <registry> in the Sandbox tab", then retry the pull.

## Stacks and Kubernetes

**Several services:** write `compose.yaml` in the sandbox's `work` folder, then
`sandbox_stack_up(file, name)`. Services reach each other by service name (`db:5432`); ports
are published on `127.0.0.1` only. The check names the line to fix. Always refused: a mount from
outside the sandbox, `privileged`, `cap_add`, `network_mode: host`, an `env_file` outside the sandbox.

```yaml
services:
  web: {build: ./web, ports: ["8080:80"], depends_on: [api]}
  api: {build: ./api, environment: {DB_URL: "postgres://app:app@db:5432/app"}}
  db:  {image: postgres:16, environment: {POSTGRES_PASSWORD: app, POSTGRES_USER: app}, volumes: [dbdata:/var/lib/postgresql/data]}
volumes: {dbdata: {}}
```
`sandbox_stack_up(file="work/compose.yaml", name="shop")` checks the file and answers a `revision`;
`sandbox_stack_up(file="work/compose.yaml", name="shop", revision="<revision>")` starts it and answers
each service's state and `web -> http://127.0.0.1:8080`; open that in the Browser tab.

- **Logs and stopping:** `sandbox_stack_logs(name="shop", service="api")`. `sandbox_stack_down(name="shop")`
  removes the containers and keeps named volumes (data).
- **Migrate a database:** start the stack, then `sandbox_stack_job(stack="shop", service="api", command="npm run migrate")`.
  It runs on the stack's network and volumes and is gone afterwards; its exit code is the answer.
  Not 0: read its output before you run it again, half a migration may be in.
- **Edit and see it at once:** `develop.watch` in the file, then `sandbox_stack_watch(name="shop")`;
  `sandbox_stack_watch(name="shop", on=false)` when you are done.
- **Two chats' stacks on one network:** the person joins them on the Networks page; each chat can
  then reach the other's services.
- **A Linux machine of its own:** the person can give this sandbox one (its Details, Own machine), at
  most 3, off by default; `sandbox_open` then says `own_machine: true`. The cluster stays shared.

**Kubernetes files without a cluster:** `sandbox_kube_apply(file)` runs Deployments, Pods and
Services as containers: one copy of each pod, no load balancing, no Ingress or Helm.

**A real cluster:** only when a Helm chart or an Ingress needs it.
1. `sandbox_k8s_start()`; to test on another version or more nodes: `sandbox_k8s_start(version="1.36", nodes=2)`.
2. `sandbox_k8s('kubectl apply -f k8s/')` or `sandbox_k8s('helm install app ./chart')`
3. An image built with `sandbox_image_build`: `sandbox_k8s_load(tag)` before deploying it.
4. Open a service on this PC: `sandbox_k8s_port(service="web", port=80)`; `kubectl port-forward` is refused.
5. `sandbox_k8s_stop()` when you are done: it keeps the cluster and its work, and `sandbox_k8s_start()`
   brings it back. `sandbox_k8s_stop(remove=true)` deletes it.

## Images and builds

- **Find one:** `sandbox_image_search(query="postgres")`: take an official one, with a version tag.
- **Check before you run it:** `sandbox_image_report(image="shop/api:2", kind="vulnerabilities")`; kinds
  `vulnerabilities`, `sbom` (what is inside), `signature`, `base` (a newer base exists). Fix a
  finding by a newer base image or package, then build and report again.
- **Build with a private package:** the person saves the secret, you name it:
  `sandbox_image_build(context="work/api", tag="shop/api:2", secrets=["npm"])`, and the Dockerfile
  reads it with `RUN --mount=type=secret,id=npm`. Never in `ARG`, `ENV` or `COPY`: it stays in the
  image. `ssh=true` for private git, `platforms=["linux/amd64", "linux/arm64"]` for both processors.
- **Slow build:** the first step without `CACHED` after a small change is the one. Copy the lock
  file and install before you copy the code, and keep `node_modules` in `.dockerignore`. The
  person sees the time per step on the Builds page.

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
   `size_bytes` and the last 20 log lines; memory, CPU, network and disk: `sandbox_stats()`.
6. **Stop:** `sandbox_service_action(name="db", action="stop")` keeps the container and its
   volumes; `start` brings it back as it was. Nothing an agent calls deletes data.

**Actions:** `start`, `stop`, `restart`, `rebuild`, `recover`, `pause`, `resume`, `kill`, `rename`;
anything else is `bad_action`. A new name goes in `to`:
`sandbox_service_action(name="mail", action="rename", to="mail-old")`. A paused service keeps its memory and answers no command: resume it
first. No free engine flags (`--privileged`, `-v`, `down -v`): an image is `name:tag` or
`name@sha256:…`, files are paths inside the project.

**On a running service, without making it again:**
- **Open a port:** `sandbox_publish(name="web", port=8080)` answers the address on this PC. Refused
  when nothing listens there; the answer names the ports that do.
- **Copy a file in:** `sandbox_copy_in(name="web", path="work/app.conf", target="/etc/app.conf")`, only
  from your sandbox; `replace=true` writes over a file that is there. It is lost with the container: put a lasting change in the image or the file.
- **An image without a shell:** `sandbox_debug(name="api", command="ls /proc/1/root")` runs one command
  beside it with Ducky's tools; the service's own files are under `/proc/1/root`.
- **Keep what you changed by hand:** `sandbox_image_save(name="api", tag="shop/api:fixed")`; volumes are not in it.
- **What did it reach, what was blocked:** `sandbox_connections()`.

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

**Back to the previous version:** `sandbox_revisions(service="api")` lists what ran before.
Preview the old image, `sandbox_project_preview(service="api", image="shop/api:1")`, then rebuild
with that revision. Rollback brings back the image, not data: a volume the new version changed
stays changed, so ask the person to back the volume up in the Sandbox tab before a risky change.

## Templates, keys and models

- **Start from a template:** `sandbox_template()` lists them; `sandbox_template(name="web-tools")` starts
  this chat's sandbox with those tools in place. The person saves and deletes them.
- **Use a key safely:** the person binds a key to its addresses. Your program gets a placeholder
  such as `ducky-placeholder-1` and uses it as if it were the key; it works for those addresses
  over HTTPS only. Never print it, look for the real one or ask for it.
- **A local AI model:** `sandbox_models(action="list")`, then `sandbox_models(action="start", model="<name>")`
  answers an OpenAI-style address on this PC. A download is gigabytes and asks the person first.
