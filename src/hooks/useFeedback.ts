import { useEffect, useSyncExternalStore } from "react";

/** What Murmela knows about the feedback this Mac has sent (see src-tauri/src/feedback.rs). */
export interface FeedbackStatus {
  sentCount: number;
  /** Show the "How could Murmela be even more useful?" card now. */
  promptDue: boolean;
  /** Which ask the card is: 1, or 2 for the last one. 0 when it isn't due. */
  promptRound: number;
  /** Words dictated so far and on how many days, for the card's wording. */
  dictatedWords: number;
  activeDays: number;
  /** Sent feedback at least once, so early-access updates may be turned on. */
  insider: boolean;
  /** Early-access (Insider) updates are on. */
  insiderUpdates: boolean;
}

export interface FeedbackDraft {
  message: string;
  email?: string | null;
  creditName?: string | null;
  /** The diagnostics report, only when the user chose to include it. */
  diagnostics?: string | null;
}

const OPEN_FEEDBACK_EVENT = "murmela:open-feedback";

function isTauriRuntime() {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

async function invoke<T>(command: string, payload?: Record<string, unknown>) {
  const { invoke: tauriInvoke } = await import("@tauri-apps/api/core");
  return tauriInvoke<T>(command, payload);
}

/**
 * Browser preview only: `?feedback-prompt` shows the first ask, `?feedback-prompt=2` the last one, `?insider` acts
 * as if feedback was sent.
 */
let mockStatus: FeedbackStatus = (() => {
  const query = typeof window !== "undefined" ? new URLSearchParams(window.location.search) : new URLSearchParams();
  const insider = query.has("insider");
  const promptRound = query.has("feedback-prompt") ? (query.get("feedback-prompt") === "2" ? 2 : 1) : 0;
  return {
    sentCount: insider ? 1 : 0,
    promptDue: promptRound > 0,
    promptRound,
    dictatedWords: 2_430,
    activeDays: 6,
    insider,
    insiderUpdates: false,
  };
})();

export async function getFeedbackStatus(): Promise<FeedbackStatus> {
  if (!isTauriRuntime()) return mockStatus;
  return invoke<FeedbackStatus>("get_feedback_status");
}

/** The diagnostics report for feedback (see src-tauri/src/diagnostics.rs), read before it is sent. */
export async function getFeedbackDiagnostics(): Promise<string> {
  if (!isTauriRuntime()) {
    return [
      "Murmela diagnostics",
      "",
      "Murmela 1.4.0 · macOS 27.2 (27C51)",
      "Mac: Mac15,6 · Apple M3 Pro · 18 GB",
      "",
      "Engines",
      "  Dictation shortcut: Live pair · Nemotron + Parakeet (live-pair)",
      "  Final text: Cohere installed, on",
      "",
      "Microphones",
      "  MacBook Pro Microphone (system default)",
      "  Used last: MacBook Pro Microphone",
      "",
      "Permissions",
      "  Microphone: Granted",
      "  Device Control and Data Access: allowed",
      "  Secure Input: off",
      "",
      "Engine errors since Murmela started: none",
    ].join("\n");
  }
  return invoke<string>("get_feedback_diagnostics");
}

export async function sendFeedback(draft: FeedbackDraft): Promise<FeedbackStatus> {
  if (!isTauriRuntime()) {
    if (!draft.message.trim()) throw new Error("Write a few words first.");
    await new Promise((resolve) => setTimeout(resolve, 400));
    mockStatus = { ...mockStatus, sentCount: mockStatus.sentCount + 1, promptDue: false, promptRound: 0, insider: true };
    return mockStatus;
  }
  return invoke<FeedbackStatus>("send_feedback", { draft });
}

export async function dismissFeedbackPrompt(): Promise<FeedbackStatus> {
  if (!isTauriRuntime()) {
    mockStatus = { ...mockStatus, promptDue: false, promptRound: 0 };
    return mockStatus;
  }
  return invoke<FeedbackStatus>("dismiss_feedback_prompt");
}

export async function setInsiderUpdates(enabled: boolean): Promise<FeedbackStatus> {
  if (!isTauriRuntime()) {
    if (enabled && !mockStatus.insider) throw new Error("Send feedback once to get early access.");
    mockStatus = { ...mockStatus, insiderUpdates: enabled };
    return mockStatus;
  }
  return invoke<FeedbackStatus>("set_insider_updates", { enabled });
}

/** Opens the Send feedback window from anywhere in the main window. */
export function openFeedback() {
  window.dispatchEvent(new Event(OPEN_FEEDBACK_EVENT));
}

export function onOpenFeedback(handler: () => void) {
  window.addEventListener(OPEN_FEEDBACK_EVENT, handler);
  return () => window.removeEventListener(OPEN_FEEDBACK_EVENT, handler);
}

// One shared copy, so the card, the Updates switch and the window agree the moment feedback is sent.
let current: FeedbackStatus | null = null;
let loading: Promise<void> | null = null;
const listeners = new Set<() => void>();

function publish(next: FeedbackStatus) {
  current = next;
  listeners.forEach((listener) => listener());
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

function load() {
  loading ??= getFeedbackStatus()
    .then(publish)
    .catch(() => {
      loading = null;
    });
  return loading;
}

/** Test helper: forget the cached status between tests. */
export function resetFeedbackCache() {
  current = null;
  loading = null;
  listeners.forEach((listener) => listener());
}

export function useFeedback() {
  const status = useSyncExternalStore(subscribe, () => current);
  useEffect(() => {
    void load();
  }, []);
  return {
    status,
    send: async (draft: FeedbackDraft) => {
      const next = await sendFeedback(draft);
      publish(next);
      return next;
    },
    dismissPrompt: async () => publish(await dismissFeedbackPrompt()),
    setInsiderUpdates: async (enabled: boolean) => publish(await setInsiderUpdates(enabled)),
  };
}
