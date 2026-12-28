/** @vitest-environment jsdom */
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import RunOptions, {
  PasteRunLine,
  buildOptions,
  emptyOptions,
  optionsToForm,
  shellWord,
  toRunLine,
  volumeName,
  type OptionsForm,
  type RunLineReading,
  type RunOptionsValue,
} from "./RunOptions";

afterEach(cleanup);

/** What sandbox/run_line.rs answers: every field is there. */
const reading = (over: Partial<RunLineReading> = {}): RunLineReading => ({
  image: "nginx",
  name: "",
  args: null,
  workdir: "",
  ports: [],
  publish_all: false,
  volumes: [],
  env: {},
  secret_names: [],
  memory_mb: null,
  cpus: null,
  restart: "",
  start_with_ducky: false,
  options: {},
  taken: [],
  refused: [],
  left_out: [],
  questions: [],
  open: [],
  notes: [],
  ...over,
});

const ALL: RunOptionsValue = {
  entrypoint: ["/bin/app", "--serve"],
  user: "1000:1000",
  group_add: ["video"],
  hostname: "db",
  init: true,
  read_only: true,
  tmpfs: [{ path: "/tmp", size: 64 }, { path: "/run", size: 0 }],
  shm_size: 256,
  ulimits: [{ name: "nofile", soft: 1024, hard: 65536 }],
  stop_signal: "SIGINT",
  stop_timeout: 30,
  labels: { team: "a=b" },
  dns: ["1.1.1.1"],
  dns_search: ["example.com"],
  dns_option: ["ndots:2"],
  add_host: ["db:10.0.0.5"],
  health: { command: "curl -f localhost || exit 1", interval: 30, timeout: 5, retries: 3, start_period: 10, start_interval: 2 },
  cap_drop: ["ALL"],
  memory_reservation: 128,
  tty: true,
  stdin_open: true,
  remove_after: true,
  expose: ["9000", "53/udp"],
  sysctls: { "net.core.somaxconn": "1024" },
};

describe("the option fields", () => {
  it("show and give back every option unchanged", () => {
    const { options, problems } = buildOptions(optionsToForm(ALL));
    expect(problems).toEqual([]);
    expect(options).toEqual(ALL);
    expect(buildOptions(optionsToForm({ entrypoint: [], no_healthcheck: true, stop_timeout: 0 })).options).toEqual({
      entrypoint: [],
      no_healthcheck: true,
      stop_timeout: 0,
    });
    expect(buildOptions(emptyOptions())).toEqual({ options: {}, problems: [] });
  });

  it("name what can't be read", () => {
    const form: OptionsForm = {
      ...emptyOptions(),
      tmpfs: "tmp",
      shm_size: "1g",
      ulimits: "nofile",
      labels: "team",
      health_interval: "30",
      remove_after: true,
      restart: "always",
      workdir: "app",
    };
    const { problems } = buildOptions(form);
    expect(problems).toHaveLength(7);
    expect(problems.join("\n")).toContain("Shared memory (MB): use a whole number.");
  });

  it("have one line of help each and count what is set", () => {
    function Page() {
      const [value, setValue] = useState(emptyOptions());
      return <RunOptions value={value} onChange={setValue} />;
    }
    render(<Page />);
    expect(screen.getByText("More options").closest("details")?.open).toBe(false);
    fireEvent.change(screen.getByLabelText("Run as user"), { target: { value: "1000" } });
    fireEvent.click(screen.getByLabelText("Read-only root"));
    expect(screen.getByText("More options (2 set)")).toBeTruthy();
    for (const el of document.querySelectorAll("input, textarea, select")) {
      expect(document.getElementById(el.getAttribute("aria-describedby") ?? "")?.textContent, el.outerHTML).toBeTruthy();
    }
  });
});

describe("Copy as command", () => {
  const parts = { image: "nginx:1.27", name: "web", command: null, args: null, ports: [], volumes: [], env: {}, limits: { memory_mb: 512, cpus: 1.5 } };

  it("writes the form as a docker run line", () => {
    expect(
      toRunLine({
        ...parts,
        ports: [{ host_port: 8080, guest_port: 80 }, { host_port: 0, guest_port: 443 }],
        volumes: [{ name: "data", guest: "/data" }],
        env: { GREETING: "it's me" },
        secrets: { API_KEY: "Demo.API_KEY" },
        args: ["sh", "-c", "echo $HOME", ""],
        workdir: "/app",
        restart: "always",
      }),
    ).toBe(
      "docker run -d --name web -p 127.0.0.1:8080:80 -p 127.0.0.1::443 -v data:/data -e 'GREETING=it'\\''s me' -e API_KEY -m 512m --cpus 1.5 " +
        "-w /app --restart always nginx:1.27 sh -c 'echo $HOME' ''",
    );
    const line = toRunLine({ ...parts, options: ALL });
    for (const flag of ["--entrypoint /bin/app", "--user 1000:1000", "--read-only", "--tmpfs /tmp:size=64m", "--shm-size 256m", "--ulimit nofile=1024:65536", "--health-cmd 'curl -f localhost || exit 1'", "--health-interval 30s", "--label team=a=b", "--rm", "--expose 53/udp"]) {
      expect(line).toContain(flag);
    }
    expect(line.endsWith("nginx:1.27 --serve")).toBe(true);
    expect(shellWord("a b")).toBe("'a b'");
  });

  it("copies it, and shows it where copying doesn't work", async () => {
    const copy = vi.fn(async (_text: string) => true);
    const view = render(<RunOptions value={emptyOptions()} onChange={() => {}} command={() => "docker run nginx"} copy={copy} />);
    fireEvent.click(screen.getByRole("button", { name: "Copy as command" }));
    expect(await screen.findByText("Copied.")).toBeTruthy();
    expect(copy).toHaveBeenCalledWith("docker run nginx");
    view.rerender(<RunOptions value={emptyOptions()} onChange={() => {}} command={() => "docker run nginx"} copy={async () => false} />);
    fireEvent.click(screen.getByRole("button", { name: "Copy as command" }));
    expect(((await screen.findByLabelText("The command")) as HTMLTextAreaElement).value).toBe("docker run nginx");
  });
});

describe("Paste a docker run command", () => {
  function mount(answer: unknown, props: { onEnvFile?: () => void } = {}) {
    const api = { sandbox_run_line: vi.fn(async (_line: string) => answer as { ok: true; reading: RunLineReading }) };
    const onReading = vi.fn((_r: RunLineReading): string[] => []);
    const onVolume = vi.fn();
    render(<PasteRunLine api={api} onReading={onReading} onVolume={onVolume} {...props} />);
    fireEvent.change(screen.getByLabelText("Docker run line"), { target: { value: "docker run --privileged nginx" } });
    fireEvent.click(screen.getByRole("button", { name: "Fill the form" }));
    return { api, onReading, onVolume };
  }

  it("lists a refused flag, what is open and what isn't needed", async () => {
    const { api, onReading } = mount({
      ok: true,
      reading: reading({
        taken: ["--publish"],
        refused: [{ flag: "--privileged", why: "never allowed in Ducky" }],
        left_out: [{ flag: "--detach", why: "Ducky always runs it in the background" }],
        open: [{ flag: "--env", name: "KEY", text: "$KEY" }],
      }),
    });
    const said = await screen.findByLabelText("What was read");
    expect(api.sandbox_run_line).toHaveBeenCalledWith("docker run --privileged nginx");
    expect(onReading).toHaveBeenCalledTimes(1);
    expect(within(said).getByText("Left out: --privileged (never allowed in Ducky)")).toBeTruthy();
    expect(said.textContent).toContain("Fill in KEY: the line leaves it open ($KEY)");
    expect(said.textContent).toContain("Not needed: --detach");
    expect((screen.getByLabelText("Docker run line") as HTMLTextAreaElement).value).toBe("");
  });

  it("asks what to do with a folder of the PC", async () => {
    const onEnvFile = vi.fn();
    const { onVolume } = mount(
      {
        ok: true,
        reading: reading({
          questions: [
            { flag: "--volume", kind: "folder", source: "C:\\My Data", guest: "/data", ask: "C:\\My Data is a folder of your PC." },
            { flag: "--env-file", kind: "env_file", source: ".env", guest: "", ask: "Pick that file." },
          ],
        }),
      },
      { onEnvFile },
    );
    fireEvent.click(await screen.findByRole("button", { name: "Keep a volume there" }));
    expect(onVolume).toHaveBeenCalledWith("my-data", "/data");
    expect(screen.getByText("The volume my-data is kept at /data.")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Pick the file" }));
    expect(onEnvFile).toHaveBeenCalled();
  });

  it("says why a line can't be read and keeps it", async () => {
    const { onReading } = mount({ ok: false, code: "invalid", error: "This isn't a docker run command." });
    expect((await screen.findByRole("alert")).textContent).toContain("isn't a docker run command");
    expect(onReading).not.toHaveBeenCalled();
    await waitFor(() => expect((screen.getByLabelText("Docker run line") as HTMLTextAreaElement).value).toContain("--privileged"));
  });

  it("names a volume after its folder", () => {
    expect(volumeName("$(pwd)", "/usr/src/My App")).toBe("my-app");
    expect(volumeName("./src", "/x")).toBe("src");
    expect(volumeName("/", "/")).toBe("data");
  });
});
