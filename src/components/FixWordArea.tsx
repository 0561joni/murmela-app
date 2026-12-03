import { useRef, useState, type ReactNode } from "react";
import { learnVocabularySpelling } from "../lib/api";
import { describeError } from "../lib/formatting";
import { Button } from "./Feedback";
import type { VocabularyTerm } from "../types/domain";

/** Sent on `window` after a spelling was learned, so the Dictionary list updates. */
export const VOCABULARY_LEARNED_EVENT = "murmela:vocabulary-learned";

/** A selection worth teaching: one to three words, no line break. */
export function teachableSelection(text: string): string | null {
  const trimmed = text.trim().replace(/^[\s"'“„«(]+|[\s"'”»).,;:!?]+$/g, "");
  if (!trimmed || trimmed.length > 60 || /[\n\r]/.test(trimmed)) return null;
  if (trimmed.split(/\s+/).length > 3) return null;
  if (!/[\p{L}\p{N}]/u.test(trimmed)) return null;
  return trimmed;
}

function readableLearnError(error: unknown, heard: string): string {
  const message = describeError(error, "Could not save the spelling.");
  if (/conflict/i.test(message)) {
    return `“${heard}” already belongs to another term in your Dictionary. Change it there.`;
  }
  return message;
}

/**
 * Wraps transcript text. Selecting a word or a short phrase offers
 * "Always write it as …", which teaches the Dictionary that spelling in one
 * step (plan E5). Nothing is read from other apps.
 */
export function FixWordArea({ children, className }: { children: ReactNode; className?: string }) {
  const area = useRef<HTMLDivElement>(null);
  const [heard, setHeard] = useState<string | null>(null);
  const [anchor, setAnchor] = useState<{ top: number; left: number } | null>(null);
  const [editing, setEditing] = useState(false);
  const [wanted, setWanted] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [saved, setSaved] = useState("");

  function readSelection() {
    if (editing) return;
    const selection = window.getSelection();
    const root = area.current;
    if (!selection || selection.rangeCount === 0 || !root) return;
    const range = selection.getRangeAt(0);
    if (!root.contains(range.commonAncestorContainer)) return;
    const text = teachableSelection(selection.toString());
    if (!text) {
      setHeard(null);
      return;
    }
    const box = range.getBoundingClientRect();
    const frame = root.getBoundingClientRect();
    setHeard(text);
    setWanted(text);
    setError("");
    setSaved("");
    setAnchor({ top: box.bottom - frame.top + 4, left: Math.max(0, box.left - frame.left) });
  }

  function close() {
    setHeard(null);
    setEditing(false);
    setError("");
  }

  async function save() {
    if (!heard || !wanted.trim()) return;
    setBusy(true);
    setError("");
    try {
      const term: VocabularyTerm = await learnVocabularySpelling(heard, wanted);
      window.dispatchEvent(new CustomEvent<VocabularyTerm>(VOCABULARY_LEARNED_EVENT, { detail: term }));
      setSaved(
        heard.trim().toLowerCase() === term.canonical.trim().toLowerCase()
          ? `Saved: always written “${term.canonical}”.`
          : `Saved: “${heard}” will be written “${term.canonical}” in new dictations.`,
      );
      setHeard(null);
      setEditing(false);
      window.getSelection()?.removeAllRanges();
    } catch (failure) {
      setError(readableLearnError(failure, heard));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div
      ref={area}
      className={["fix-word-area", className].filter(Boolean).join(" ")}
      onMouseUp={readSelection}
      onKeyUp={(event) => {
        if (event.key === "Escape") close();
        else if (event.shiftKey) readSelection();
      }}
    >
      {children}
      {heard && anchor ? (
        <div className="fix-word-popover glass-subtle" style={{ top: anchor.top, left: anchor.left }}>
          {editing ? (
            <form
              onSubmit={(event) => {
                event.preventDefault();
                void save();
              }}
            >
              <label className="field-stack">
                <span>Always write “{heard}” as</span>
                <input
                  autoFocus
                  aria-label={`Always write ${heard} as`}
                  value={wanted}
                  maxLength={80}
                  onChange={(event) => setWanted(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Escape") close();
                  }}
                />
              </label>
              {error ? (
                <p className="error-text" role="alert">
                  {error}
                </p>
              ) : null}
              <div className="toolbar">
                <Button type="submit" variant="primary" busy={busy} disabled={!wanted.trim()}>
                  Save to Dictionary
                </Button>
                <Button variant="ghost" onClick={close}>
                  Cancel
                </Button>
              </div>
            </form>
          ) : (
            <Button
              icon="book"
              onMouseDown={(event) => event.preventDefault()}
              onClick={() => setEditing(true)}
            >
              Always write it as…
            </Button>
          )}
        </div>
      ) : null}
      {saved ? (
        <p className="fix-word-saved muted" role="status">
          {saved}
        </p>
      ) : null}
    </div>
  );
}
