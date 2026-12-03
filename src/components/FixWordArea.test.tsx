import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { FixWordArea, teachableSelection } from "./FixWordArea";

const learn = vi.fn();
vi.mock("../lib/api", () => ({
  learnVocabularySpelling: (heard: string, wanted: string) => learn(heard, wanted),
}));

function selectWord(node: Node, start: number, end: number) {
  const range = document.createRange();
  range.setStart(node, start);
  range.setEnd(node, end);
  range.getBoundingClientRect = () => ({ top: 0, left: 10, bottom: 20, right: 60, width: 50, height: 20, x: 10, y: 0, toJSON: () => ({}) });
  const selection = window.getSelection()!;
  selection.removeAllRanges();
  selection.addRange(range);
}

describe("FixWordArea", () => {
  afterEach(() => {
    learn.mockReset();
    window.getSelection()?.removeAllRanges();
  });

  it("accepts one to three words and nothing longer", () => {
    expect(teachableSelection(" Weisgerber, ")).toBe("Weisgerber");
    expect(teachableSelection("Sioban Galaguer")).toBe("Sioban Galaguer");
    expect(teachableSelection("one two three four")).toBeNull();
    expect(teachableSelection("  ...  ")).toBeNull();
    expect(teachableSelection("line\nbreak")).toBeNull();
  });

  it("teaches the Dictionary a spelling from a selected word", async () => {
    learn.mockResolvedValue({ canonical: "Weißgerber", aliases: [] });
    render(
      <FixWordArea>
        <p>Frau Weisgerber kommt morgen.</p>
      </FixWordArea>,
    );
    const text = screen.getByText("Frau Weisgerber kommt morgen.").firstChild!;
    selectWord(text, 5, 15);
    fireEvent.mouseUp(screen.getByText("Frau Weisgerber kommt morgen."));
    fireEvent.click(screen.getByRole("button", { name: "Always write it as…" }));
    const input = screen.getByRole("textbox", { name: "Always write Weisgerber as" });
    expect((input as HTMLInputElement).value).toBe("Weisgerber");
    fireEvent.change(input, { target: { value: "Weißgerber" } });
    fireEvent.click(screen.getByRole("button", { name: "Save to Dictionary" }));
    const announced = vi.fn();
    window.addEventListener("murmela:vocabulary-learned", announced);
    await waitFor(() => expect(learn).toHaveBeenCalledWith("Weisgerber", "Weißgerber"));
    await waitFor(() => expect(announced).toHaveBeenCalledTimes(1));
    window.removeEventListener("murmela:vocabulary-learned", announced);
    expect(await screen.findByRole("status")).toHaveProperty(
      "textContent",
      "Saved: “Weisgerber” will be written “Weißgerber” in new dictations.",
    );
  });

  it("explains a spelling that already belongs to another term", async () => {
    learn.mockRejectedValue(new Error("VOCABULARY_CONFLICT: 'nordlich' conflicts with existing alias 'Nordlich'"));
    render(
      <FixWordArea>
        <p>Projekt Nordlich startet</p>
      </FixWordArea>,
    );
    selectWord(screen.getByText("Projekt Nordlich startet").firstChild!, 8, 16);
    fireEvent.mouseUp(screen.getByText("Projekt Nordlich startet"));
    fireEvent.click(screen.getByRole("button", { name: "Always write it as…" }));
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "Nordland" } });
    fireEvent.click(screen.getByRole("button", { name: "Save to Dictionary" }));
    expect((await screen.findByRole("alert")).textContent).toContain("already belongs to another term");
  });
});
