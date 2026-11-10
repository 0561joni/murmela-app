import { useEffect, useState } from "react";
import { copyTextToClipboard, getReferralLink, requestReferralLink, type ReferralLink } from "../lib/api";
import { describeError } from "../lib/formatting";

/**
 * Shows the card in Settings → License. Off until the program opens (website/marketing/referral-plan.md, Build
 * status): until then murmela.com would only answer "Invites aren't open yet".
 */
export const REFERRALS_OPEN = true;

/**
 * "Invite a friend" in Settings → License (website/marketing/referral-plan.md). Nothing is sent until the user
 * presses "Get my link"; then the address and optional first name go to murmela.com, once.
 */
export function InviteCard() {
  const [link, setLink] = useState<ReferralLink | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [email, setEmail] = useState("");
  const [firstName, setFirstName] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    let alive = true;
    getReferralLink()
      .then((saved) => alive && setLink(saved))
      .catch(() => {})
      .finally(() => alive && setLoaded(true));
    return () => {
      alive = false;
    };
  }, []);

  async function submit() {
    setBusy(true);
    setError(null);
    try {
      setLink(await requestReferralLink(email, firstName.trim() || null));
    } catch (reason) {
      setError(describeError(reason, "The invite link couldn't be made. Please try again."));
    } finally {
      setBusy(false);
    }
  }

  async function copy() {
    if (!link) return;
    await copyTextToClipboard(link.link);
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1600);
  }

  if (!loaded) return null;

  return (
    <article className="glass-subtle settings-card settings-card-wide" aria-label="Invite a friend">
      <h3>Invite a friend</h3>
      <p className="muted">
        Give 3 months, get a year. Your friend gets 3 months of Pro free and 20% off if they keep it. When they buy,
        you get a year: of Pro on Free, of updates on Pro, or to give away on Lifetime. A friend who starts the trial
        earns you a month (up to 6 a year).
      </p>
      {link ? (
        <div className="setting-row">
          <div className="setting-copy">
            <p className="setting-title">Your link</p>
            <p className="muted">
              <span className="invite-link">{link.link}</span>
              <br />
              Rewards go to {link.email} as keys you add here, like any license key.
            </p>
          </div>
          <div className="setting-control">
            <button type="button" className="button button-primary" onClick={() => void copy()}>
              {copied ? "Copied" : "Copy link"}
            </button>
          </div>
        </div>
      ) : (
        <form
          className="license-form"
          onSubmit={(event) => {
            event.preventDefault();
            void submit();
          }}
        >
          <label className="setting-title" htmlFor="invite-email">
            Where should rewards go?
          </label>
          <div className="license-input-row">
            <input
              id="invite-email"
              type="email"
              value={email}
              onChange={(event) => setEmail(event.target.value)}
              placeholder="you@example.com"
              autoComplete="email"
              spellCheck={false}
              disabled={busy}
            />
            <input
              id="invite-name"
              aria-label="Your first name, shown to friends (optional)"
              value={firstName}
              onChange={(event) => setFirstName(event.target.value)}
              placeholder="First name"
              title="Optional. Friends see it on your invite page."
              maxLength={40}
              disabled={busy}
            />
            <button
              type="submit"
              className="button button-primary"
              disabled={busy || email.trim() === ""}
              aria-busy={busy || undefined}
            >
              {busy ? "Getting your link…" : "Get my link"}
            </button>
          </div>
          {error ? (
            <p className="warning-text" role="alert">
              {error}
            </p>
          ) : null}
          <p className="muted license-fineprint">
            Pressing Get my link sends this address and the first name to murmela.com, once, and emails you the link.
            It's used only to send your rewards. Friends see your first name, never your address.
          </p>
        </form>
      )}
    </article>
  );
}
