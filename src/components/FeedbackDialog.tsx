import { useEffect, useId, useRef, useState, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { createPortal } from "react-dom";
import { getFeedbackDiagnostics, openFeedback, useFeedback } from "../hooks/useFeedback";
import { describeError } from "../lib/formatting";
import { setMelaLook, useMelaEnabled } from "../lib/mela";
import { Mela } from "./Mela";

/**
 * Send feedback: one text box, an optional reply address and an optional credit. Sent to murmela.com only when
 * the user presses Send. Sending once makes them a Murmela Insider (early-access updates).
 */
export function FeedbackDialog({ onClose }: { onClose: () => void }) {
  const titleId = useId();
  const messageRef = useRef<HTMLTextAreaElement>(null);
  const { status, send, setInsiderUpdates } = useFeedback();
  const [message, setMessage] = useState("");
  const [email, setEmail] = useState("");
  const [credit, setCredit] = useState(false);
  const [creditName, setCreditName] = useState("");
  // Diagnostics are off until asked for, and shown in full before sending.
  const [includeDiagnostics, setIncludeDiagnostics] = useState(false);
  const [diagnostics, setDiagnostics] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [sent, setSent] = useState(false);
  // Whether this send made them an Insider, rather than one they already were.
  const [firstTime, setFirstTime] = useState(false);
  const melaOn = useMelaEnabled();

  useEffect(() => {
    messageRef.current?.focus();
  }, []);

  useEffect(() => {
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !busy) onClose();
    };
    window.addEventListener("keydown", closeOnEscape);
    return () => window.removeEventListener("keydown", closeOnEscape);
  }, [busy, onClose]);

  function trapFocus(event: ReactKeyboardEvent<HTMLDivElement>) {
    if (event.key !== "Tab") return;
    const focusable = Array.from(
      event.currentTarget.querySelectorAll<HTMLElement>(
        "button:not([disabled]), [href], input:not([disabled]), textarea:not([disabled])",
      ),
    );
    if (focusable.length === 0) return;
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  }

  async function toggleDiagnostics(on: boolean) {
    setIncludeDiagnostics(on);
    if (!on || diagnostics !== null) return;
    try {
      setDiagnostics(await getFeedbackDiagnostics());
    } catch (reason) {
      setIncludeDiagnostics(false);
      setError(describeError(reason, "The diagnostics couldn't be collected."));
    }
  }

  async function submit() {
    if (!message.trim() || busy) return;
    setBusy(true);
    setError(null);
    try {
      const next = await send({
        message,
        email: email.trim() || null,
        creditName: credit ? creditName.trim() || null : null,
        diagnostics: includeDiagnostics ? diagnostics : null,
      });
      // The thank-you she wears: unlocked by the first message, shown right away when Mela is on.
      if (next.sentCount === 1) setMelaLook("aurora");
      setFirstTime(next.sentCount === 1);
      setSent(true);
    } catch (reason) {
      setError(describeError(reason, "The feedback couldn't be sent. Please try again."));
    } finally {
      setBusy(false);
    }
  }

  async function turnOnEarlyAccess() {
    setError(null);
    try {
      await setInsiderUpdates(true);
    } catch (reason) {
      setError(describeError(reason, "Early access couldn't be turned on."));
    }
  }

  const earlyAccessOn = status?.insiderUpdates ?? false;

  return createPortal(
    <div className="model-info-backdrop is-above-setup">
      <div
        className="model-info-dialog glass-panel feedback-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        onKeyDown={trapFocus}
      >
        {sent ? (
          <>
            <h2 id={titleId}>Thank you</h2>
            <p className="model-info-description">
              I read every message myself{email.trim() ? " and will reply by email" : ""}. When something you asked
              for ships, the release notes will say so.
            </p>
            {!earlyAccessOn ? (
              <div className="feedback-insider">
                <strong>{firstTime ? "You're now a Murmela Insider" : "Early access is waiting for you"}</strong>
                <p className="muted">
                  Get new features before everyone else. Early-access versions are tested, but may still have rough
                  edges. You can switch back any time in Settings → About.
                </p>
              </div>
            ) : null}
            {firstTime ? (
              <div className="feedback-insider feedback-aurora">
                <span className="feedback-aurora-mela">
                  <Mela place="window" mood="happy" look="aurora" />
                </span>
                <div>
                  <strong>Mela's Aurora look is yours</strong>
                  <p className="muted">
                    {melaOn
                      ? "She's wearing it now. Switch looks in Settings → Appearance & feedback."
                      : "Turn Mela on in Settings → Appearance & feedback to see her in it."}
                  </p>
                </div>
              </div>
            ) : null}
            {earlyAccessOn ? <p className="muted">Early access is on. New features reach you first.</p> : null}
            {error ? <p className="error-text" role="alert">{error}</p> : null}
            <div className="terms-dialog-actions">
              <button type="button" className="button button-ghost" onClick={onClose}>
                Close
              </button>
              {!earlyAccessOn ? (
                <button type="button" className="button button-primary" onClick={() => void turnOnEarlyAccess()}>
                  Turn on early access
                </button>
              ) : null}
            </div>
          </>
        ) : (
          <>
            <h2 id={titleId}>What would make Murmela better for you?</h2>
            <p className="model-info-description">
              A missing feature, something that annoys you, a word it keeps getting wrong. One sentence is plenty. You
              can dictate it with your shortcut.
            </p>
            <label className="feedback-field">
              <span className="sr-only">Your feedback</span>
              <textarea
                ref={messageRef}
                value={message}
                rows={5}
                maxLength={5000}
                placeholder="I wish Murmela could…"
                onChange={(event) => setMessage(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
                    event.preventDefault();
                    void submit();
                  }
                }}
              />
            </label>
            <label className="feedback-field">
              <span>Your email, if you'd like a reply <span className="muted">(optional)</span></span>
              <input
                type="email"
                value={email}
                autoComplete="email"
                placeholder="you@example.com"
                onChange={(event) => setEmail(event.target.value)}
              />
            </label>
            <label className="terms-dialog-agree">
              <input type="checkbox" checked={credit} onChange={(event) => setCredit(event.target.checked)} />
              <span>Thank me by name in Murmela's credits</span>
            </label>
            {credit ? (
              <label className="feedback-field">
                <span>First name, as it should appear</span>
                <input
                  type="text"
                  value={creditName}
                  maxLength={60}
                  autoComplete="given-name"
                  onChange={(event) => setCreditName(event.target.value)}
                />
              </label>
            ) : null}
            <label className="terms-dialog-agree">
              <input
                type="checkbox"
                checked={includeDiagnostics}
                onChange={(event) => void toggleDiagnostics(event.target.checked)}
              />
              <span>
                Include diagnostics{" "}
                <span className="muted">
                  (versions, your Mac, microphones, permissions and recent engine errors; no recordings or text)
                </span>
              </span>
            </label>
            {includeDiagnostics ? (
              <pre className="feedback-diagnostics" aria-label="Diagnostics that will be sent" tabIndex={0}>
                {diagnostics ?? "Collecting…"}
              </pre>
            ) : null}
            <p className="muted feedback-reward">
              {status?.insider
                ? "Thanks for helping again."
                : "Everyone who sends feedback gets early access to new features and Mela's Aurora look."}
            </p>
            <p className="muted feedback-privacy">
              Sent to murmela.com with what you type here plus Murmela's version and plan
              {includeDiagnostics ? ", and the diagnostics above" : ""}. Nothing else, and it's listed in Network
              activity.
            </p>
            {error ? <p className="error-text" role="alert">{error}</p> : null}
            <div className="terms-dialog-actions">
              <button type="button" className="button button-ghost" onClick={onClose} disabled={busy}>
                Cancel
              </button>
              <button
                type="button"
                className="button button-primary"
                onClick={() => void submit()}
                disabled={
                  !message.trim() || busy || (credit && !creditName.trim()) || (includeDiagnostics && diagnostics === null)
                }
                aria-busy={busy || undefined}
              >
                {busy ? "Sending…" : "Send"}
              </button>
            </div>
          </>
        )}
      </div>
    </div>,
    document.body,
  );
}

/**
 * The invitation on the Dictate screen, once Murmela has become part of someone's day (see feedback.rs for when).
 * It asks at most twice, and never again once they have sent feedback in any way.
 */
export function FeedbackPromptBanner() {
  const { status, dismissPrompt } = useFeedback();
  if (!status?.promptDue) return null;
  const last = status.promptRound >= 2;
  const words = status.dictatedWords.toLocaleString();
  return (
    <div className="pro-banner feedback-banner" role="region" aria-label="Feedback">
      <p>
        <strong>
          {last
            ? "You're still dictating with Murmela. Is there one thing that would make it better for you?"
            : "Murmela seems to help in your daily work. How could it be even more useful for you?"}
        </strong>{" "}
        <span className="muted">
          {last
            ? "This is the last time Murmela asks. A sentence is plenty, and it reaches me directly."
            : `${words} words on ${status.activeDays} days so far. A sentence is plenty, and it reaches me directly.`}{" "}
          As thanks: early access and Mela's Aurora look.
        </span>
      </p>
      <div className="pro-banner-actions">
        <button type="button" className="link-button" onClick={() => void dismissPrompt().catch(() => undefined)}>
          Not now
        </button>
        <button
          type="button"
          className="button button-primary pro-banner-cta"
          onClick={openFeedback}
        >
          Share a thought
        </button>
      </div>
    </div>
  );
}
