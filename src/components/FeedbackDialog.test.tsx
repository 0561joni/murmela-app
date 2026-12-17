import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { FeedbackDialog, FeedbackPromptBanner } from "./FeedbackDialog";
import { resetFeedbackCache } from "../hooks/useFeedback";
import { readMelaLook } from "../lib/mela";

// Outside Tauri the hook uses its browser-preview copy of the backend, which starts with no feedback sent.
beforeEach(() => {
  resetFeedbackCache();
  localStorage.removeItem("murmela-mela-look");
});

describe("Feedback", () => {
  it("doesn't ask on the Dictate screen before Murmela has been used for a while", async () => {
    const { container } = render(<FeedbackPromptBanner />);
    await Promise.resolve();
    expect(container.textContent).toBe("");
  });

  it("asks a regular user how Murmela could be more useful, and says when it's the last time", async () => {
    for (const [query, wording] of [
      ["?feedback-prompt", /2,430 words on 6 days so far/],
      ["?feedback-prompt=2", /This is the last time Murmela asks/],
    ] as const) {
      window.history.replaceState(null, "", "/" + query);
      vi.resetModules();
      const { FeedbackPromptBanner: Banner } = await import("./FeedbackDialog");
      const { unmount } = render(<Banner />);
      expect(await screen.findByText(wording)).toBeTruthy();
      fireEvent.click(screen.getByRole("button", { name: "Not now" }));
      await waitFor(() => expect(screen.queryByRole("region", { name: "Feedback" })).toBeNull());
      unmount();
    }
    window.history.replaceState(null, "", "/");
    vi.resetModules();
  });

  it("sends, thanks the user and offers early access", async () => {
    const onClose = vi.fn();
    render(<FeedbackDialog onClose={onClose} />);
    expect(await screen.findByText("Everyone who sends feedback gets early access to new features and Mela's Aurora look.")).toBeTruthy();

    const send = screen.getByRole("button", { name: "Send" }) as HTMLButtonElement;
    expect(send.disabled).toBe(true);
    fireEvent.change(screen.getByPlaceholderText("I wish Murmela could…"), { target: { value: "Add Dutch, please" } });

    fireEvent.click(screen.getByLabelText("Thank me by name in Murmela's credits"));
    expect(send.disabled).toBe(true);
    fireEvent.change(screen.getByLabelText("First name, as it should appear"), { target: { value: "Ada" } });
    expect(send.disabled).toBe(false);

    fireEvent.click(send);
    expect(await screen.findByText("You're now a Murmela Insider")).toBeTruthy();
    expect(screen.getByText("Mela's Aurora look is yours")).toBeTruthy();
    expect(readMelaLook()).toBe("aurora");
    fireEvent.click(screen.getByRole("button", { name: "Turn on early access" }));
    expect(await screen.findByText("Early access is on. New features reach you first.")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("shows the diagnostics in full before they can be sent, and only when asked", async () => {
    render(<FeedbackDialog onClose={vi.fn()} />);
    fireEvent.change(screen.getByPlaceholderText("I wish Murmela could…"), { target: { value: "Paste fails in Word" } });
    expect(screen.queryByLabelText("Diagnostics that will be sent")).toBeNull();
    expect(screen.getByText(/plus Murmela's version and plan\./)).toBeTruthy();

    fireEvent.click(screen.getByLabelText(/^Include diagnostics/));
    const preview = await screen.findByLabelText("Diagnostics that will be sent");
    expect(await screen.findByText(/Device Control and Data Access: allowed/)).toBeTruthy();
    expect(preview.textContent).toContain("Engine errors since Murmela started");
    expect(screen.getByText(/and the diagnostics above/)).toBeTruthy();

    fireEvent.click(screen.getByLabelText(/^Include diagnostics/));
    expect(screen.queryByLabelText("Diagnostics that will be sent")).toBeNull();
  });
});
