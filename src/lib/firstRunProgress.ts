/**
 * Where the welcome setup was, so it resumes there after Murmela quits midway
 * (to grant a permission, during a long download, or a restart). Kept in the
 * app's local storage, like the appearance cache; cleared when setup ends.
 */
import type { OutputMode } from "../types/domain";

const KEY = "murmela:first-run-progress";

export type SetupStep = 0 | 1 | 2 | 3;

export interface FirstRunProgress {
  step: SetupStep;
  /** The engine chosen to become the dictation engine. */
  committedId: string | null;
  /** The answer to "translate what you dictate?"; null until asked. */
  wantsTranslation: boolean | null;
  languages: Exclude<OutputMode, "original">[];
  translationModelId: string | null;
  /** Every model this setup started downloading. */
  downloadIds: string[];
}

function strings(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((entry): entry is string => typeof entry === "string") : [];
}

export function loadFirstRunProgress(): FirstRunProgress | null {
  try {
    const raw = window.localStorage.getItem(KEY);
    if (!raw) return null;
    const value = JSON.parse(raw) as Record<string, unknown>;
    const step = value.step;
    if (step !== 0 && step !== 1 && step !== 2 && step !== 3) return null;
    return {
      step,
      committedId: typeof value.committedId === "string" ? value.committedId : null,
      wantsTranslation: typeof value.wantsTranslation === "boolean" ? value.wantsTranslation : null,
      languages: strings(value.languages) as FirstRunProgress["languages"],
      translationModelId: typeof value.translationModelId === "string" ? value.translationModelId : null,
      downloadIds: strings(value.downloadIds),
    };
  } catch {
    return null;
  }
}

export function saveFirstRunProgress(progress: FirstRunProgress) {
  try {
    window.localStorage.setItem(KEY, JSON.stringify(progress));
  } catch {
    // Without storage the setup simply starts from the beginning next time.
  }
}

export function clearFirstRunProgress() {
  try {
    window.localStorage.removeItem(KEY);
  } catch {
    // Nothing to clear.
  }
}

/** Setup was left past its first step and not finished. */
export function firstRunInterrupted(): boolean {
  return (loadFirstRunProgress()?.step ?? 0) > 0;
}
