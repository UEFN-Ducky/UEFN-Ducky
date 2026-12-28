import { expect, it } from "vitest";
import { plainCluster, plainImage, plainName, plainUsers } from "./plainName";

it("an image reads without the chat's part, and one without a name says so", () => {
  expect(plainImage("localhost/ducky-1a2b3c4d/shop-web:1")).toBe("shop-web:1");
  expect(plainImage("ducky-1a2b3c4d/webfixed:1")).toBe("webfixed:1");
  const id = "ab12cd34ef56".padEnd(64, "0");
  expect(plainImage(id)).toBe("image without a name (ab12cd34ef56)");
  expect(plainImage(`sha256:${id}`)).toBe("image without a name (ab12cd34ef56)");
  expect(plainImage(`docker.io/traefik/whoami@sha256:${id}`)).toBe("docker.io/traefik/whoami@ab12cd34ef56");
  // Ducky's own mark on a build says nothing to a person.
  expect(plainImage("localhost/ducky-image-1a2b3c4d-2c9f514c7ec806026b06b800a09c40b9:latest")).toBe("built image (2c9f514c7ec8)");
  // Any other name is the person's own and stays whole.
  for (const name of ["node:22", "docker.io/library/postgres:17", "localhost/api:dev", "ghcr.io/me/ducky-tools:1"]) expect(plainImage(name)).toBe(name);
});

it("a chat's cluster is 'cluster'; one with a name of its own keeps it", () => {
  expect(plainCluster("ducky-realcalls-00-3ad8b4ba")).toBe("cluster");
  expect(plainCluster("dev")).toBe("dev");
});

it("what holds an image is named as the person knows it", () => {
  expect(plainUsers("in use by ducky-1a2b3c4d-shop-web-1, ducky-box-port-ff213ebfa576")).toBe("in use by shop-web-1, an opened port");
  expect(plainUsers("in use by ducky-1a2b3c4d-0000-4000-8000-1a2b3c4d5e6f")).toBe("in use by a chat's sandbox");
  expect(plainUsers("not made by Ducky")).toBe("not made by Ducky");
});

it("a container's plain name drops the chat's part only", () => {
  expect(plainName("ducky-1a2b3c4d-shop-cache")).toBe("shop-cache");
  expect(plainName("redis-1")).toBe("redis-1");
});
