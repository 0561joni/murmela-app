import { useEffect, useState } from "react";
import { useLicense } from "../hooks/useLicense";
import { openProPage } from "../lib/api";
import { describeError, formatCalendarDay } from "../lib/formatting";
import type { LicenseStatus } from "../types/domain";
import { ProTag } from "./ProHint";

function formatDate(iso: string | null) {
  if (!iso) return "";
  const date = new Date(iso);
  return Number.isNaN(date.getTime())
    ? ""
    : date.toLocaleDateString(undefined, { year: "numeric", month: "long", day: "numeric" });
}

/** Today as YYYY-MM-DD in UTC, the format of `updatesUntil`. */
function today() {
  return new Date().toISOString().slice(0, 10);
}

/** Whole days from today (local) to `day` (YYYY-MM-DD), counting `day` itself: 1 on the last day. */
export function daysLeft(day: string, now = new Date()) {
  const end = new Date(`${day}T00:00:00`);
  const start = new Date(now.getFullYear(), now.getMonth(), now.getDate());
  return Math.round((end.getTime() - start.getTime()) / 86_400_000) + 1;
}

/** What the key on this Mac means for updates, as a title and an explanation. */
function describeUpdates(status: LicenseStatus): { title: string; detail: string } {
  if (status.tier === "trial") {
    const until = status.proUntil ? formatCalendarDay(status.proUntil) : "";
    if (!status.pro) {
      return {
        title: until ? `Your Pro trial ended on ${until}` : "Your Pro trial has ended",
        detail:
          "Everything you made stays. Speaker labels, document translation and word alternatives are Pro. To keep them, get Pro or Lifetime: your invite email has a 20% code.",
      };
    }
    const left = status.proUntil ? daysLeft(status.proUntil) : null;
    return {
      title: `Pro trial until ${until}`,
      detail: `${left === 1 ? "Last day" : `${left} days left`}. After that Murmela goes back to Free, and everything you made stays. To keep Pro, enter a Pro or Lifetime key below; your invite email has a 20% code.`,
    };
  }
  if (status.tier !== "pro" || !status.updatesUntil) {
    return {
      title: "Updates for life",
      detail: "Every future version of Murmela includes Pro. Pro works offline and never checks in again.",
    };
  }
  const until = formatCalendarDay(status.updatesUntil);
  if (!status.pro) {
    return {
      title: "This version is newer than your Pro updates",
      detail: `Your updates ended on ${until}, and this version came out on ${formatCalendarDay(status.releaseDate)}, so Pro features are off here. Renew Pro or upgrade to Lifetime and enter the new key below. Versions released until ${until} keep Pro.`,
    };
  }
  if (status.updatesUntil < today()) {
    return {
      title: `Updates ended on ${until}`,
      detail:
        "This version keeps Pro for good, offline. Newer versions run as Free until you renew Pro or upgrade to Lifetime.",
    };
  }
  return {
    title: `Updates until ${until}`,
    detail: `Every version released until then includes Pro and keeps it for good, offline. For later versions, renew Pro for another year or upgrade to Lifetime.`,
  };
}

export function LicenseCard() {
  const { status, linkActivation, activate, deactivate } = useLicense();
  const [key, setKey] = useState("");
  const [busy, setBusy] = useState<"activate" | "deactivate" | null>(null);
  const [confirming, setConfirming] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const linkBusy = linkActivation?.state === "activating";
  const shownError = error ?? (linkActivation?.state === "failed" ? linkActivation.message : null);

  // A link that failed (e.g. offline) leaves its key in the field, ready to try again.
  useEffect(() => {
    if (linkActivation?.state === "failed") setKey(linkActivation.key);
  }, [linkActivation]);

  async function run(action: "activate" | "deactivate") {
    setBusy(action);
    setError(null);
    try {
      if (action === "activate") {
        await activate(key);
        setKey("");
      } else {
        await deactivate();
        setConfirming(false);
      }
    } catch (reason) {
      setError(describeError(reason, "Something went wrong. Please try again."));
    } finally {
      setBusy(null);
    }
  }

  if (!status) {
    return <article className="glass-subtle settings-card settings-card-wide" aria-label="License" aria-busy />;
  }

  const keyForm = (label: string, fineprint: string, linkLabel: string) => (
    <form
      className="license-form"
      onSubmit={(event) => {
        event.preventDefault();
        void run("activate");
      }}
    >
      <label className="setting-title" htmlFor="license-key">
        {label}
      </label>
      <div className="license-input-row">
        <input
          id="license-key"
          value={key}
          onChange={(event) => setKey(event.target.value)}
          placeholder="XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX"
          autoComplete="off"
          autoCorrect="off"
          autoCapitalize="characters"
          spellCheck={false}
          disabled={busy !== null || linkBusy}
        />
        <button
          type="submit"
          className="button button-primary"
          disabled={busy !== null || linkBusy || key.trim() === ""}
          aria-busy={busy === "activate" || undefined}
        >
          {busy === "activate" ? "Activating…" : "Activate"}
        </button>
      </div>
      {shownError && !confirming ? (
        <p className="warning-text" role="alert">
          {shownError}
        </p>
      ) : null}
      <p className="muted license-fineprint">
        {fineprint}{" "}
        <button type="button" className="link-button" onClick={() => void openProPage()}>
          {linkLabel}
        </button>
      </p>
    </form>
  );

  const linkProgress = linkBusy ? (
    <p className="setting-title" role="status" aria-busy>
      Activating Murmela Pro from your link…
    </p>
  ) : null;

  if (status.tier) {
    const updates = describeUpdates(status);
    return (
      <article className="glass-subtle settings-card settings-card-wide" aria-label="License">
        <h3>
          {status.tier === "lifetime" ? "Murmela Lifetime" : status.tier === "trial" ? "Murmela Pro trial" : "Murmela Pro"}{" "}
          <ProTag />
        </h3>
        {linkProgress}
        <div className="setting-row">
          <div className="setting-copy">
            <p className="setting-title">
              {status.licensedTo ? `Licensed to ${status.licensedTo}` : "Your key is active on this Mac"}
              {status.seats ? ` · ${status.seats} Macs` : ""}
            </p>
            <p className="muted">
              Key {status.keyHint}
              {status.activatedAt ? ` · activated ${formatDate(status.activatedAt)}` : ""}.{" "}
              {status.tier === "trial" ? "Enjoy Pro." : "Thank you for supporting Murmela."}
            </p>
          </div>
        </div>
        <div className="setting-row">
          <div className="setting-copy">
            <p className="setting-title">{updates.title}</p>
            <p className="muted">{updates.detail}</p>
          </div>
        </div>
        {status.tier === "pro"
          ? keyForm(
              "New license key",
              "A new Pro key adds a year of updates; a Lifetime key unlocks them for good. It replaces this key, no need to deactivate first. A reward key from an invite adds its time to this key.",
              "Renew or upgrade",
            )
          : null}
        {status.tier === "trial"
          ? keyForm(
              "License key",
              "A Pro or Lifetime key replaces the trial. A reward key from an invite adds its time.",
              "Get Murmela Pro",
            )
          : null}
        <div className="setting-row">
          <div className="setting-copy">
            <p className="setting-title">
              {status.tier === "trial" ? "End the trial" : status.offline ? "Remove the key" : "Move to another Mac"}
            </p>
            <p className="muted">
              {status.tier === "trial"
                ? `This Mac goes back to the free version now. A trial can't be started again on this Mac.${status.offline ? "" : " This needs the internet."}`
                : status.offline
                  ? "Your key works on every Mac you use, so there's nothing to move. Removing it here returns this Mac to the free version; you can add it again any time."
                  : "Your key works on 3 Macs. Deactivating frees this Mac's slot, and this Mac goes back to the free version. This needs the internet."}
            </p>
            {error && confirming ? (
              <p className="warning-text" role="alert">
                {error}
              </p>
            ) : null}
          </div>
          <div className="setting-control">
            {confirming ? (
              <>
                <button
                  type="button"
                  className="button button-secondary"
                  onClick={() => setConfirming(false)}
                  disabled={busy !== null}
                >
                  Keep Pro
                </button>
                <button
                  type="button"
                  className="button button-danger"
                  onClick={() => void run("deactivate")}
                  disabled={busy !== null}
                  aria-busy={busy === "deactivate" || undefined}
                >
                  {busy === "deactivate" ? (status.offline ? "Removing…" : "Deactivating…") : status.offline ? "Remove" : "Deactivate"}
                </button>
              </>
            ) : (
              <button type="button" className="button button-secondary" onClick={() => setConfirming(true)}>
                {status.tier === "trial" ? "End trial" : status.offline ? "Remove from this Mac" : "Deactivate this Mac"}
              </button>
            )}
          </div>
        </div>
      </article>
    );
  }

  return (
    <article className="glass-subtle settings-card settings-card-wide" aria-label="License">
      <h3>Murmela Free</h3>
      {linkProgress}
      <p className="muted">
        Dictation, translation and file transcription are free, for good. Pro adds speaker labels, document
        translation and word alternatives, and supports the work on Murmela.
      </p>
      {keyForm(
        "License key",
        "The key is in your email from Murmela and starts with MURMELA-. It's checked right here on your Mac: adding it sends nothing anywhere.",
        "Get Murmela Pro",
      )}
    </article>
  );
}
