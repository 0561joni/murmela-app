import { fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

const apiMocks = vi.hoisted(() => ({
  getReferralLink: vi.fn(),
  requestReferralLink: vi.fn(),
  copyTextToClipboard: vi.fn(),
}));

vi.mock("../lib/api", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/api")>()),
  ...apiMocks,
}));

import { InviteCard } from "./InviteCard";

const link = { code: "FRIENDK7QM", link: "https://murmela.com/r/FRIENDK7QM", email: "ana@example.com" };

beforeEach(() => {
  apiMocks.getReferralLink.mockReset().mockResolvedValue(null);
  apiMocks.requestReferralLink.mockReset().mockResolvedValue(link);
  apiMocks.copyTextToClipboard.mockReset().mockResolvedValue(undefined);
});

describe("InviteCard", () => {
  it("sends nothing until Get my link, then shows and copies the link", async () => {
    render(<InviteCard />);
    const email = await screen.findByLabelText("Where should rewards go?");
    expect(apiMocks.requestReferralLink).not.toHaveBeenCalled();
    fireEvent.change(email, { target: { value: "ana@example.com" } });
    fireEvent.change(screen.getByLabelText(/first name/), { target: { value: " Ana " } });
    fireEvent.click(screen.getByRole("button", { name: "Get my link" }));
    expect(await screen.findByText(link.link)).toBeTruthy();
    expect(apiMocks.requestReferralLink).toHaveBeenCalledWith("ana@example.com", "Ana");
    fireEvent.click(screen.getByRole("button", { name: "Copy link" }));
    expect(apiMocks.copyTextToClipboard).toHaveBeenCalledWith(link.link);
  });

  it("shows a saved link without asking again", async () => {
    apiMocks.getReferralLink.mockResolvedValue(link);
    render(<InviteCard />);
    expect(await screen.findByText(link.link)).toBeTruthy();
    expect(screen.getByText(/Rewards go to ana@example.com/)).toBeTruthy();
    expect(apiMocks.requestReferralLink).not.toHaveBeenCalled();
  });

  it("shows the server's reason when invites aren't open", async () => {
    apiMocks.requestReferralLink.mockRejectedValue(new Error("Invites aren’t open yet. Please try again soon."));
    render(<InviteCard />);
    fireEvent.change(await screen.findByLabelText("Where should rewards go?"), { target: { value: "ana@example.com" } });
    fireEvent.click(screen.getByRole("button", { name: "Get my link" }));
    expect((await screen.findByRole("alert")).textContent).toContain("aren’t open yet");
  });
});
