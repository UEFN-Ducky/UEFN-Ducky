// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const fake = vi.hoisted(() => {
  const push = { listener: null as null | ((event: Record<string, unknown>) => void) };
  return {
    push,
    providers: [] as unknown[],
    status: vi.fn(),
    ensurePopularPlugins: vi.fn(),
    markStarterPluginToursCompleted: vi.fn(),
    markTourCompleted: vi.fn(),
    reportFirstRunSetup: vi.fn(),
    welcomeAfterSetup: vi.fn(),
    resumeFirstRunTour: vi.fn(),
    saveFirstRunProgress: vi.fn(),
    submitFeedback: vi.fn(() => Promise.resolve({ ok: true })),
    usageTrack: vi.fn(() => Promise.resolve({ ok: true })),
  };
});

vi.mock("../hooks/onApiReady", () => ({
  onApiReady: (cb: (api: unknown) => void) => {
    cb({ starter_setup_status: fake.status });
    return () => {};
  },
}));
vi.mock("../hooks/usePanelApi", () => ({
  getApi: () => ({
    duckyos_store_catalog: () => Promise.resolve({ ok: true, items: [] }),
    get_key_status: () => Promise.resolve({}),
    list_coding_agents: () => Promise.resolve({ agents: [] }),
    get_settings: () => Promise.resolve({}),
    get_ide_statuses: () => Promise.resolve({}),
    submit_feedback: fake.submitFeedback,
    usage_track: fake.usageTrack,
  }),
}));
vi.mock("../hooks/usePanelPushBus", () => ({
  installPanelPushBus: () => {},
  subscribePanelPush: (fn: (event: Record<string, unknown>) => void) => {
    fake.push.listener = fn;
    return () => {
      fake.push.listener = null;
    };
  },
}));
vi.mock("../hooks/storeInstallJobs", () => ({
  beginStoreInstall: () => {},
  clearStoreJobLater: () => {},
  endStoreInstall: () => {},
  patchStoreJob: () => {},
}));
vi.mock("../hooks/storeCatalogCache", () => ({
  peekStoreCatalogCache: () => null,
  rememberStoreCatalog: () => {},
  fetchStoreCatalog: (api: { duckyos_store_catalog?: () => Promise<unknown> }) =>
    Promise.resolve(api?.duckyos_store_catalog?.() ?? null),
}));
vi.mock("../hooks/modelsCatalogCache", () => ({
  refreshModelsCatalog: vi.fn(),
  getCachedModels: () => [],
  subscribeModelsCatalog: () => () => {},
}));
vi.mock("../hooks/usePluginContributions", () => ({
  usePluginContributions: () => ({ llm_providers: fake.providers, llm_coding_agents: [], ready: true }),
}));
vi.mock("../walkthrough/firstRunSetup", () => ({ reportFirstRunSetup: fake.reportFirstRunSetup }));
vi.mock("../walkthrough/starterLlmGateways", () => ({
  ensurePopularPlugins: fake.ensurePopularPlugins,
  markStarterPluginToursCompleted: fake.markStarterPluginToursCompleted,
}));
vi.mock("../walkthrough/welcomeDucky", () => ({
  welcomeAfterSetup: fake.welcomeAfterSetup,
  resumeFirstRunTour: fake.resumeFirstRunTour,
  saveFirstRunProgress: fake.saveFirstRunProgress,
}));
vi.mock("../walkthrough/WalkthroughService", () => ({ markTourCompleted: fake.markTourCompleted }));

const { GatewaySetupNotice, SetupReminder, mergeRows, rowForPhase } = await import("./GatewaySetupNotice");

const BUNDLE = [
  { slug: "openai", label: "OpenAI", group: "ai", installed: false },
  { slug: "uefn", label: "UEFN", group: "uefn", installed: false },
];

// The wizard's main button ignores a click right after it changes (a double click):
// pause() moves the clock past that.
const realNow = Date.now.bind(Date);
let skew = 0;
vi.spyOn(Date, "now").mockImplementation(() => realNow() + skew);
const pause = () => {
  skew += 1000;
};
// Setup asks how before any plugin installs: "Let me pick" shows the starter plugins.
const letMePick = async () => fireEvent.click(await screen.findByRole("button", { name: "Let me pick" }));

beforeEach(() => {
  window.localStorage.clear();
  fake.providers = [];
  fake.status.mockResolvedValue({ pending_first_run: true, gateway_ids: [], plugins: BUNDLE });
  fake.ensurePopularPlugins.mockResolvedValue(undefined);
  fake.welcomeAfterSetup.mockResolvedValue(undefined);
  fake.resumeFirstRunTour.mockResolvedValue(undefined);
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe("GatewaySetupNotice", () => {
  it("opens the setup on a new install, holds the tours, and can't be closed", async () => {
    render(<GatewaySetupNotice />);
    expect(await screen.findByRole("dialog", { name: "Welcome to UEFN Ducky" })).toBeTruthy();
    expect(fake.reportFirstRunSetup).toHaveBeenCalledWith(true);
    expect(screen.queryByRole("button", { name: "Close setup" })).toBeNull();
  });

  it("opens again after a restart part way through, even with the gateways already in", async () => {
    fake.status.mockResolvedValue({
      pending_first_run: true,
      gateway_ids: ["openai"],
      plugins: BUNDLE.map((p) => ({ ...p, installed: true })),
    });
    render(<GatewaySetupNotice />);
    expect(await screen.findByRole("dialog", { name: "Welcome to UEFN Ducky" })).toBeTruthy();
  });

  it("reopens the step a new user closed Ducky on, with installed plugins kept", async () => {
    fake.status.mockResolvedValue({
      pending_first_run: true,
      setup_step: "ai",
      gateway_ids: ["openai"],
      plugins: [{ ...BUNDLE[0]!, installed: true }, BUNDLE[1]!],
    });
    render(<GatewaySetupNotice />);
    expect(await screen.findByRole("dialog", { name: "Connect your AI" })).toBeTruthy();
    expect(fake.reportFirstRunSetup).toHaveBeenCalledWith(true);
    pause();
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    fireEvent.click(await screen.findByRole("button", { name: "Let me pick" }));
    expect(screen.getByRole("dialog", { name: "Starter plugins" })).toBeTruthy();
    expect(document.querySelector(".setup-wizard-plugin.is-installed")?.textContent).toContain("OpenAI");
  });

  it("saves each step it shows so a restart can reopen it", async () => {
    render(<GatewaySetupNotice />);
    fireEvent.click(await screen.findByRole("button", { name: /Get started/ }));
    await waitFor(() => expect(fake.saveFirstRunProgress).toHaveBeenLastCalledWith("plugins"));
    expect(fake.saveFirstRunProgress).toHaveBeenCalledWith("welcome");
  });

  it("reopens the rating when Ducky closed on it", async () => {
    fake.status.mockResolvedValue({ pending_first_run: true, setup_step: "rating", gateway_ids: ["openai"], plugins: BUNDLE });
    render(<GatewaySetupNotice />);
    expect(await screen.findByRole("dialog", { name: "How was getting started?" })).toBeTruthy();
    expect(screen.queryByRole("dialog", { name: "Welcome to UEFN Ducky" })).toBeNull();
    fireEvent.click(screen.getByRole("radio", { name: "5 stars" }));
    fireEvent.click(screen.getByRole("button", { name: "Submit" }));
    expect(fake.welcomeAfterSetup).toHaveBeenCalledOnce();
  });

  it("asks what could be better under 5 stars and sends the pick with the rating", async () => {
    fake.status.mockResolvedValue({ pending_first_run: true, setup_step: "rating", gateway_ids: ["openai"], plugins: BUNDLE });
    render(<GatewaySetupNotice />);
    fireEvent.click(await screen.findByRole("radio", { name: "2 stars" }));
    expect(screen.getByText(/What could be better\?/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Slow" }));
    expect(screen.getByRole("button", { name: "Slow" }).getAttribute("aria-pressed")).toBe("true");
    // The text box stays next to the picks.
    expect(screen.getByLabelText(/Any suggestions/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Submit" }));
    expect(fake.usageTrack).toHaveBeenCalledWith("setup.rating", { stars: "2", why: "slow" });
    expect(fake.submitFeedback).toHaveBeenCalledWith({ message: "Setup rating: 2/5 (slow)" });
    expect(fake.welcomeAfterSetup).toHaveBeenCalledOnce();
  });

  it("a pick is optional: Submit under 5 stars without one sends just the stars", async () => {
    fake.status.mockResolvedValue({ pending_first_run: true, setup_step: "rating", gateway_ids: ["openai"], plugins: BUNDLE });
    render(<GatewaySetupNotice />);
    fireEvent.click(await screen.findByRole("radio", { name: "3 stars" }));
    fireEvent.click(screen.getByRole("button", { name: "Something broke" }));
    fireEvent.click(screen.getByRole("button", { name: "Something broke" }));
    fireEvent.click(screen.getByRole("button", { name: "Submit" }));
    expect(fake.usageTrack).toHaveBeenCalledWith("setup.rating", { stars: "3" });
    expect(fake.submitFeedback).not.toHaveBeenCalled();
    expect(fake.welcomeAfterSetup).toHaveBeenCalledOnce();
  });

  it("5 stars asks nothing more and sends no reason", async () => {
    fake.status.mockResolvedValue({ pending_first_run: true, setup_step: "rating", gateway_ids: ["openai"], plugins: BUNDLE });
    render(<GatewaySetupNotice />);
    fireEvent.click(await screen.findByRole("radio", { name: "2 stars" }));
    fireEvent.click(screen.getByRole("button", { name: "Too many steps" }));
    // Raised to full marks: the question and the earlier pick go away.
    fireEvent.click(screen.getByRole("radio", { name: "5 stars" }));
    expect(screen.queryByText(/What could be better\?/)).toBeNull();
    expect(screen.queryByRole("button", { name: "Slow" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Submit" }));
    expect(fake.usageTrack).toHaveBeenCalledWith("setup.rating", { stars: "5" });
    expect(fake.submitFeedback).not.toHaveBeenCalled();
  });

  it("resumes the first-run tour in the welcome ducky instead of any setup", async () => {
    let resumed: () => void = () => {};
    fake.resumeFirstRunTour.mockReturnValue(new Promise<void>((r) => (resumed = r)));
    fake.status.mockResolvedValue({
      pending_first_run: false,
      first_run_tour: { step: 3, chat_id: "welcome-1" },
      gateway_ids: ["openai"],
      plugins: BUNDLE,
    });
    render(<GatewaySetupNotice />);
    await waitFor(() => expect(fake.resumeFirstRunTour).toHaveBeenCalledWith("welcome-1", 3));
    expect(screen.queryByRole("dialog")).toBeNull();
    // The app's own tours (app.shell) wait: this session's first tour is the resumed one.
    expect(fake.reportFirstRunSetup).toHaveBeenLastCalledWith(true);
    await act(async () => resumed());
    await waitFor(() => expect(fake.reportFirstRunSetup).toHaveBeenLastCalledWith(false));
  });

  it("shows nothing when no status came back (another PC that isn't reached)", async () => {
    fake.status.mockResolvedValue(undefined);
    render(<GatewaySetupNotice />);
    await waitFor(() => expect(fake.reportFirstRunSetup).toHaveBeenCalledWith(false));
    expect(screen.queryByText("Finish setting up Ducky")).toBeNull();
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("keeps the corner card off the top bar, where the window's own buttons are", () => {
    const css = readFileSync(join(__dirname, "gateway-setup.css"), "utf-8");
    const corner = css.slice(css.indexOf(".gateway-setup--corner {")).split("}", 1)[0];
    expect(corner).toContain("top: calc(var(--app-header-height) + ");
  });

  it("lets an existing install through: corner card, no setup, no hold; reopened, it still can't close", async () => {
    fake.status.mockResolvedValue({ pending_first_run: false, gateway_ids: [], plugins: BUNDLE });
    render(<GatewaySetupNotice />);
    expect(await screen.findByText("Finish setting up Ducky")).toBeTruthy();
    expect(fake.reportFirstRunSetup).toHaveBeenCalledWith(false);
    fireEvent.click(screen.getByRole("button", { name: "Continue setup" }));
    await letMePick();
    expect(screen.getByRole("dialog", { name: "Starter plugins" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Close setup" })).toBeNull();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.getByRole("dialog", { name: "Starter plugins" })).toBeTruthy();
  });

  it("installs the bundle and shows each plugin's progress", async () => {
    render(<GatewaySetupNotice />);
    fireEvent.click(await screen.findByRole("button", { name: /Get started/ }));
    await letMePick();
    pause();
    fireEvent.click(screen.getByRole("button", { name: /Install 2 selected/ }));
    expect(fake.ensurePopularPlugins).toHaveBeenCalledWith(true, ["openai", "uefn"]);
    act(() => {
      fake.push.listener?.({ type: "starter_plugins_progress", slug: "openai", label: "OpenAI", setup_phase: "installing" });
    });
    expect(document.querySelector(".setup-wizard-plugin.is-installing")?.textContent).toContain("OpenAI");
    act(() => {
      fake.push.listener?.({ type: "starter_plugins_progress", slug: "openai", label: "OpenAI", setup_phase: "installed" });
      fake.push.listener?.({ type: "starter_plugins_progress", slug: "uefn", label: "UEFN", setup_phase: "error", detail: "Offline" });
    });
    expect(document.querySelector(".setup-wizard-plugin.is-installed")?.textContent).toContain("OpenAI");
    expect(screen.getByText("Offline")).toBeTruthy();
    // The Store no longer has it: its row goes, with no error and nothing left installing.
    act(() => {
      fake.push.listener?.({ type: "starter_plugins_progress", slug: "uefn", label: "UEFN", setup_phase: "installing" });
      fake.push.listener?.({ type: "starter_plugins_progress", slug: "uefn", label: "UEFN", setup_phase: "unlisted" });
    });
    expect(document.querySelectorAll(".setup-wizard-plugin")).toHaveLength(1);
    expect(document.querySelector(".setup-wizard-plugin.is-installing")).toBeNull();
    expect(screen.queryByText("Offline")).toBeNull();
  });

  it("a rejected install shows its error, frees the page, and one plugin still installs alone", async () => {
    fake.ensurePopularPlugins.mockRejectedValue(new Error("unknown method: 'ensure_starter_llm_gateways'"));
    render(<GatewaySetupNotice />);
    fireEvent.click(await screen.findByRole("button", { name: /Get started/ }));
    await letMePick();
    pause();
    fireEvent.click(screen.getByRole("button", { name: /Install 2 selected/ }));
    expect((await screen.findByRole("alert")).textContent).toContain("unknown method");
    // Not busy any more: the buttons work again.
    pause();
    fireEvent.click(screen.getByRole("button", { name: "Install OpenAI" }));
    expect(fake.ensurePopularPlugins).toHaveBeenLastCalledWith(true, ["openai"]);
    await waitFor(() => expect(screen.getByRole("button", { name: "Skip for now" })).toBeTruthy());
    pause();
    fireEvent.click(screen.getByRole("button", { name: "Skip for now" }));
    expect(await screen.findByRole("button", { name: /Next/ })).toBeTruthy();
  });

  it("marks a plugin failed from the job's result even when its progress event was missed", async () => {
    fake.ensurePopularPlugins.mockResolvedValue({ ok: false, errors: [{ slug: "uefn", error: "Store is offline" }] });
    render(<GatewaySetupNotice />);
    fireEvent.click(await screen.findByRole("button", { name: /Get started/ }));
    await letMePick();
    pause();
    fireEvent.click(screen.getByRole("button", { name: /Install 2 selected/ }));
    expect(await screen.findByText("Store is offline")).toBeTruthy();
    expect(document.querySelector(".setup-wizard-plugin.is-error")?.textContent).toContain("UEFN");
    expect(screen.getByRole("button", { name: /Try again/ })).toBeTruthy();
  });

  it("Finish asks for a 0–5 star rating, then hands over to the welcome ducky", async () => {
    let welcomed: () => void = () => {};
    fake.welcomeAfterSetup.mockReturnValue(new Promise<void>((r) => (welcomed = r)));
    render(<GatewaySetupNotice />);
    fireEvent.click(await screen.findByRole("button", { name: /Get started/ }));
    fake.status.mockResolvedValue({
      pending_first_run: true,
      gateway_ids: ["openai"],
      plugins: BUNDLE.map((p) => ({ ...p, installed: true })),
    });
    act(() => {
      fake.push.listener?.({ type: "uefn_plugins_changed" });
    });
    const next = await screen.findByRole("button", { name: /Next/ });
    pause();
    fireEvent.click(next);
    expect(screen.getByRole("dialog", { name: "Connect your AI" })).toBeTruthy();
    pause();
    fireEvent.click(screen.getByRole("button", { name: /Next/ }));
    expect(screen.getByRole("dialog", { name: "Your defaults" })).toBeTruthy();
    fireEvent.click(screen.getByRole("checkbox", { name: "Discord" }));
    pause();
    fireEvent.click(screen.getByRole("button", { name: /Finish/ }));
    expect(fake.markStarterPluginToursCompleted).toHaveBeenCalled();
    expect(fake.markTourCompleted).toHaveBeenCalledWith("settings.store");
    expect(fake.markTourCompleted).toHaveBeenCalledWith("llms.setup");
    // The rating comes first: no close, the welcome waits for Submit.
    expect(screen.getByRole("dialog", { name: "How was getting started?" })).toBeTruthy();
    expect(fake.welcomeAfterSetup).not.toHaveBeenCalled();
    expect(fake.reportFirstRunSetup).toHaveBeenLastCalledWith(true);
    fireEvent.click(screen.getByRole("radio", { name: "4 stars" }));
    expect(screen.getByText("4 of 5 · Great")).toBeTruthy();
    fireEvent.change(screen.getByLabelText(/Any suggestions/), { target: { value: "More examples" } });
    fireEvent.click(screen.getByRole("button", { name: "Submit" }));
    expect(fake.submitFeedback).toHaveBeenCalledWith({ message: "Setup rating: 4/5\n\nMore examples" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(fake.welcomeAfterSetup).toHaveBeenCalledOnce();
    // The app's own tours keep waiting until the welcome has run.
    expect(fake.reportFirstRunSetup).toHaveBeenLastCalledWith(true);
    expect(screen.queryByText("Finish setting up Ducky")).toBeNull();
    await act(async () => welcomed());
    await waitFor(() => expect(fake.reportFirstRunSetup).toHaveBeenLastCalledWith(false));
  });
});

describe("hiding the Set up Ducky pill", () => {
  it("the X hides the corner reminder for good, and Settings keeps it until setup is done", async () => {
    fake.status.mockResolvedValue({ pending_first_run: false, gateway_ids: [], plugins: BUNDLE });
    const { unmount } = render(
      <>
        <GatewaySetupNotice />
        <SetupReminder />
      </>,
    );
    fireEvent.click(await screen.findByRole("button", { name: "Minimize" }));
    fireEvent.click(screen.getByRole("button", { name: "Hide setup reminder" }));
    expect(screen.queryByRole("button", { name: "Set up Ducky" })).toBeNull();
    expect(screen.queryByText(/Setup installs it, then helps you connect it/)).toBeNull();
    // Settings' copy is still there and opens the setup.
    fireEvent.click(screen.getByRole("button", { name: "Continue setup" }));
    await letMePick();
    expect(screen.getByRole("dialog", { name: "Starter plugins" })).toBeTruthy();
    unmount();

    render(<GatewaySetupNotice />);
    await waitFor(() => expect(fake.status).toHaveBeenCalledTimes(2));
    expect(screen.queryByText("Finish setting up Ducky")).toBeNull(); // still hidden after a restart
  });

  it("Settings shows nothing once a gateway is installed", async () => {
    fake.status.mockResolvedValue({ pending_first_run: false, gateway_ids: ["openai"], plugins: BUNDLE });
    render(
      <>
        <GatewaySetupNotice />
        <SetupReminder />
      </>,
    );
    await waitFor(() => expect(fake.status).toHaveBeenCalled());
    await act(async () => {});
    expect(screen.queryByText("Finish setting up Ducky")).toBeNull();
  });
});

describe("rows", () => {
  it("maps progress phases", () => {
    expect(rowForPhase("installing")).toEqual({ phase: "installing" });
    expect(rowForPhase("skipped")).toEqual({ phase: "installed" });
    expect(rowForPhase("error", "x")).toEqual({ phase: "error", detail: "x" });
    expect(rowForPhase("weird")).toBeNull();
  });

  it("keeps a row that is installing or failed until it lands", () => {
    const plugins = [
      { slug: "a", label: "A", group: "ai" as const, installed: false },
      { slug: "b", label: "B", group: "uefn" as const, installed: false },
      { slug: "c", label: "C", group: "uefn" as const, installed: true },
    ];
    const next = mergeRows({ a: { phase: "installing" }, b: { phase: "error", detail: "x" } }, plugins);
    expect(next).toEqual({ a: { phase: "installing" }, b: { phase: "error", detail: "x" }, c: { phase: "installed" } });
  });
});
