---
description: "Coming from Docker: each docker, docker compose and docker build command with its place in the Sandbox tab and the tool an agent uses, what is different on purpose, what is left out"
metadata:
  order: 7
  label: "Sandbox: coming from Docker"
  default_enabled: false
  load_condition: "The person names a docker or docker compose command, a readme says docker run / docker compose up / docker build, or they ask how Ducky's sandbox differs from Docker or where a Docker feature is"
---

## Where each command went

Ducky brings its own engine (Podman in Ducky's Linux VM). Nobody installs Docker, and no agent
types `docker`: it uses the tool on the right. "Person only" means there is no tool for it.

| Docker | In the Sandbox tab | An agent uses |
|---|---|---|
| `docker run --rm IMAGE CMD` | Run | `sandbox_run(command, image)` |
| `docker run -d -p 8080:80 IMAGE` | Run, or Paste a command | `sandbox_project_preview(service, image)`, then `sandbox_container_create(revision)` |
| `docker ps`, `docker inspect` | the list, Details | `sandbox_inventory()`, `sandbox_inspect_service(name)` |
| `docker logs` | Logs | `sandbox_inspect_service(name)`, `sandbox_stack_logs(name)` |
| `docker events` | Details, Events | `sandbox_events(name)` |
| `docker stats` | Stats, Usage | `sandbox_stats()` |
| `docker start`, `stop`, `restart`, `pause`, `kill`, `rename` | the row's menu | `sandbox_service_action(name, action)` |
| `docker update --memory` | Limits | `sandbox_limits(name, memory_mb)` |
| `docker exec -it X sh` | Terminal | `sandbox_debug(name, command)` |
| `docker debug` | Terminal, Debug | `sandbox_debug(name, command)` |
| `docker cp FILE X:/path` | Files, drop the file | `sandbox_copy_in(name, path, target)` |
| `docker port`, a forgotten `-p` | Ports, no new container needed | `sandbox_publish(name, port)` |
| `docker commit` | Save as image | `sandbox_image_save(name, tag)` |
| `docker compose up`, `down` | the project's Start, Remove | `sandbox_stack_up(file, name)`, `sandbox_stack_down(name)` |
| `docker compose run --rm api npm test` | Run a job on the stack | `sandbox_stack_job(stack, service, command)` |
| `docker compose watch` | Watch | `sandbox_stack_watch(name)` |
| `docker build`, `docker buildx build` | Builds | `sandbox_image_build(context, tag)` |
| `docker search` | the image field's search | `sandbox_image_search(query)` |
| `docker scout cves`, `docker sbom` | Images, the image's page | `sandbox_image_report(image, kind)` |
| `docker model run` | Models | `sandbox_models(action, model)` |
| `docker login` | Registries | person only |
| `docker push`, `docker save`, `docker load` | Images | person only |
| `docker volume create`, `rm`, backup by hand, every day or every week | Volumes | person only; `sandbox_volume_attach(volume, target)` uses one |
| `docker network create`, `connect` | Networks | person only |
| `docker system prune` | Free disk, Cleanup | person only |
| Kubernetes in Docker Desktop | Kubernetes | `sandbox_k8s_start()`, `sandbox_k8s(command)` |

A readme with `docker compose up`: put the repo in the sandbox (`sandbox_clone(repo)`), then
`sandbox_stack_up(file, name)` with its compose file. The check names each line that won't work.

## Different on purpose

- **No `--privileged`, no added capabilities, no devices by themselves.** One such container could
  leave its walls. The person can allow a GPU or a named device per project.
- **No host network.** A container on the host's network reaches every program on this PC. Use
  `ports`, or open a port of a running service.
- **Ports are on this PC only.** `-p 8080:80` listens on `127.0.0.1`, where Docker listens on the
  whole network. The person can open one port to the home network for a while.
- **Folders come from the sandbox.** A container never sees the person's own folders; a repo is
  cloned into the sandbox first. The person can allow one more folder, read only.
- **One VM for everything, and it sleeps.** It stops when idle and starts with the next run; the
  first run of the day takes a little longer. The person can give a sandbox a Linux machine of its
  own (its Details, Own machine): off by default, at most 3, and the cluster stays shared.
- **No engine socket.** `/var/run/docker.sock` is not there: tools that start containers of their
  own need another way. The person can let their own tools on this PC use the engine; a container
  never can.
- **Agents see their own chat only,** and delete no data: `docker compose down -v` has no tool.

## Left out, and the nearest thing

| Not here | Nearest thing |
|---|---|
| Swarm, `docker service`, `docker stack` | copies of a service in the compose file (`scale`), or the cluster |
| `docker context`, an engine on a network port | none: the engine stays on this PC |
| Docker Extensions, engine plugins | Ducky's own plugins |
| Docker's accounts and cloud builds | builds run on this PC; a registry holds images and the build cache |
| `docker checkpoint` | save the container as an image, or a snapshot of the VM |
| Windows containers, WebAssembly | a walled native program: `sandbox_launch(program)` |
| `docker trust` | the signature check of an image |
| USB devices | none |
| A GPU on Linux | the processor; on Windows an NVIDIA card can be allowed |

On a Mac and on Windows on ARM a few things are off; the answer says why (`sandbox_limits`).
