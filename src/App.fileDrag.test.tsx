import { act, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import { settingsFixture } from "./test/fixtures";

type Listener = (event: { payload: unknown }) => void;

const mocks = vi.hoisted(() => ({
  listeners: new Map<string, Listener>(),
  getSettings: vi.fn(),
}));

// Only App's drag-drop listener sees the Tauri runtime; the rest of the API stays on its browser mocks.
vi.mock("./lib/api", async (original) => ({
  ...(await original<typeof import("./lib/api")>()),
  isTauriRuntime: () => true,
  getSettings: mocks.getSettings,
  getStartupStatus: () => Promise.resolve({ phase: "workspace", step: 6, totalSteps: 6 }),
  listenStartupStatus: async () => () => undefined,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, callback: Listener) => {
    mocks.listeners.set(name, callback);
    return () => mocks.listeners.delete(name);
  }),
}));

const emit = async (name: string, payload: unknown) => {
  await act(async () => mocks.listeners.get(name)?.({ payload }));
};

const navCurrent = (label: string) =>
  screen.getByRole("button", { name: label }).getAttribute("aria-current");

async function renderOnDictate() {
  render(<App />);
  await waitFor(() => expect(mocks.listeners.has("app://file-drop")).toBe(true));
  expect(navCurrent("Dictate")).toBe("page");
}

describe("Dragging audio over the window", () => {
  beforeEach(() => {
    mocks.listeners.clear();
    mocks.getSettings.mockReset().mockResolvedValue(settingsFixture);
  });

  it("switches to Files while the drag is over the window and goes back when it leaves", async () => {
    await renderOnDictate();
    await emit("app://file-drag-enter", ["/Users/me/Desktop/Interview.M4A"]);
    expect(navCurrent("Transcribe files")).toBe("page");
    expect(screen.getByText("Drop to transcribe")).toBeTruthy();

    await emit("app://file-drag-leave", null);
    expect(navCurrent("Dictate")).toBe("page");
  });

  it("stays in Files and queues the file when it is dropped", async () => {
    await renderOnDictate();
    await emit("app://file-drag-enter", ["/Users/me/Desktop/Interview.m4a"]);
    await emit("app://file-drop", ["/Users/me/Desktop/Interview.m4a"]);
    expect(navCurrent("Transcribe files")).toBe("page");
    expect(await screen.findByText("Interview.m4a")).toBeTruthy();
  });

  it("leaves the screen alone for files that are not audio or video", async () => {
    await renderOnDictate();
    await emit("app://file-drag-enter", ["/Users/me/notes.txt", "/Users/me/folder.mp3/readme"]);
    expect(navCurrent("Dictate")).toBe("page");
  });
});
